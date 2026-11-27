//! A spectrum's SRM/MRM product selections (`<spectrum><productList>`, the Q3 windows).
//!
//! mzdata's mzML reader parses a spectrum's `<productList>` and then drops it: its
//! `SpectrumDescription` has no products (a chromatogram's it keeps). [`read`] takes them from the
//! source's own text, one streamed pass that runs only when the file mentions `<productList` at
//! all, keyed by the spectrum's position in the spectrum list and checked against its id. The
//! archive lane hands each spectrum's to the writer's `spectra_metadata_products` facet
//! (`SpectrumBuilder::append_products`); the mzML exports put them back with [`Splice`], a byte
//! sink under mzdata's writer, which also has no field to write them from.
//!
//! What is kept: each `<product>` with one `<isolationWindow>` stating the target m/z (MS:1000827)
//! and either both offsets (MS:1000828, MS:1000829) or neither, in m/z (MS:1000040). The values
//! are stored as the archive's float32 columns, offsets as stated (no bounds arithmetic), and
//! written back as the shortest decimal of that float32. Anything else a product states — another
//! term, a `userParam`, a param group reference, one offset alone, no target, another unit — is
//! refused with an error naming the spectrum: nothing in the archive's window or the mzML export
//! would hold it. No product is tied to a precursor (`precursor_index` is null): mzML states no
//! such relation.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufReader, Write};
use std::path::Path;
use std::rc::Rc;

use anyhow::{anyhow, bail, Context, Result};
use mzdata::spectrum::{IsolationWindow, IsolationWindowState, Product};
use quick_xml::events::{BytesStart, Event};

use crate::mzml_isolation::find;
use crate::mzml_refs::value;

/// One product's isolation window, as stored: target and offsets in m/z.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub target: f64,
    pub offsets: Option<(f64, f64)>,
}

impl Window {
    /// The window as the writer's product builder takes it: offsets stated go in as offsets
    /// (`Offset` state, written as given), a target alone as a window of unknown width.
    pub fn product(&self) -> Product {
        let w = match self.offsets {
            Some((lo, hi)) => IsolationWindow::new(self.target as f32, lo as f32, hi as f32, IsolationWindowState::Offset),
            None => IsolationWindow::new(self.target as f32, 0.0, 0.0, IsolationWindowState::Complete),
        };
        Product::new(w)
    }
}

/// The products of one spectrum list, by the spectrum's 0-based position in it, with the id the
/// source states for it.
#[derive(Debug, Default)]
pub struct Captured {
    by_position: BTreeMap<usize, (String, Vec<Window>)>,
}

impl Captured {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.by_position.is_empty()
    }

    pub fn count(&self) -> usize {
        self.by_position.values().map(|(_, w)| w.len()).sum()
    }

    /// The products of the spectrum at `position`, which must be the one with `id`: a source
    /// whose spectra mzdata hands over in another order is refused, not mismatched.
    pub fn take(&mut self, position: usize, id: &str) -> Result<Option<Vec<Window>>> {
        match self.by_position.remove(&position) {
            Some((stated, w)) if stated == id => Ok(Some(w)),
            Some((stated, _)) => bail!(
                "spectrum {position} is {id:?} as read, but the source's productList at that position belongs to {stated:?}: \
                 products not matched, refused"
            ),
            None => Ok(None),
        }
    }

    /// The products of spectra never taken (spectra after a `MZPC_MAX_SPECTRA` cap, or one
    /// skipped): `(spectra, products)`.
    pub fn left(&self) -> (usize, usize) {
        (self.by_position.len(), self.count())
    }
}

/// Every spectrum's products in the mzML or imzML at `path`; none when the file never mentions
/// `<productList` (one byte scan, no XML parse).
pub fn read(path: &Path) -> Result<Captured> {
    let [mentioned] = crate::imaging::file_mentions(path, ["<productList"]).with_context(|| format!("reading {}", path.display()))?;
    if !mentioned {
        return Ok(Captured::default());
    }
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    parse(BufReader::new(file))
}

/// Where the pass stands inside a spectrum's product list.
#[derive(Default)]
struct Open {
    product: Option<Vec<(String, String, Option<String>)>>,
    in_window: bool,
    windows: usize,
}

fn parse(input: impl io::BufRead) -> Result<Captured> {
    let mut reader = quick_xml::Reader::from_reader(input);
    let mut buf = Vec::new();
    let mut out = Captured::default();
    // The current spectrum: its position and id; `products` while inside its `<productList>`.
    let mut spectrum: Option<(usize, String)> = None;
    let mut position = 0usize;
    let mut list: Option<(Vec<Window>, Open)> = None;
    loop {
        let event = reader.read_event_into(&mut buf).context("parsing the source's spectrum product lists")?;
        let (e, empty) = match &event {
            Event::Start(e) => (Some(e.clone()), false),
            Event::Empty(e) => (Some(e.clone()), true),
            Event::End(e) => {
                match e.name().as_ref() {
                    b"spectrum" => spectrum = None,
                    b"productList" if spectrum.is_some() => {
                        let (windows, _) = list.take().expect("a product list is open");
                        let (at, id) = spectrum.clone().expect("checked");
                        out.by_position.insert(at, (id, windows));
                    }
                    b"product" => {
                        if let Some((windows, open)) = list.as_mut() {
                            let id = &spectrum.as_ref().expect("in a spectrum").1;
                            windows.push(window(id, open)?);
                        }
                    }
                    b"isolationWindow" => {
                        if let Some((_, open)) = list.as_mut() {
                            open.in_window = false;
                        }
                    }
                    b"spectrumList" => return Ok(out),
                    _ => {}
                }
                buf.clear();
                continue;
            }
            Event::Eof => return Ok(out),
            _ => {
                buf.clear();
                continue;
            }
        };
        let e = e.expect("start or empty");
        let name = e.name().as_ref().to_vec();
        match name.as_slice() {
            b"spectrum" => {
                spectrum = Some((position, value(&e, b"id").unwrap_or_default()));
                position += 1;
                if empty {
                    spectrum = None;
                }
            }
            b"productList" if spectrum.is_some() => {
                if empty {
                    let (at, id) = spectrum.clone().expect("checked");
                    out.by_position.insert(at, (id, Vec::new()));
                } else {
                    list = Some((Vec::new(), Open::default()));
                }
            }
            _ if list.is_some() => {
                let id = &spectrum.as_ref().expect("in a spectrum").1;
                let (_, open) = list.as_mut().expect("checked");
                child(id, &name, &e, empty, open)?;
            }
            _ => {}
        }
        buf.clear();
    }
}

/// One element inside a spectrum's `<productList>`.
fn child(id: &str, name: &[u8], e: &BytesStart, empty: bool, open: &mut Open) -> Result<()> {
    let refuse = |what: String| anyhow!("spectrum {id:?}: its productList states {what}, which the archive's product window does not hold: refused");
    match name {
        b"product" => {
            open.product = Some(Vec::new());
            open.windows = 0;
            if empty {
                return Err(refuse("a product without an isolationWindow".into()));
            }
        }
        b"isolationWindow" if open.product.is_some() => {
            open.windows += 1;
            if open.windows > 1 {
                return Err(refuse("a product with two isolationWindows".into()));
            }
            open.in_window = !empty;
            if empty {
                return Err(refuse("an empty isolationWindow".into()));
            }
        }
        b"cvParam" if open.in_window => {
            let acc = value(e, b"accession").unwrap_or_default();
            let v = value(e, b"value").unwrap_or_default();
            let unit = value(e, b"unitAccession");
            open.product.as_mut().expect("in a product").push((acc, v, unit));
        }
        other => {
            let tag = String::from_utf8_lossy(other);
            let what = match value(e, b"accession").or_else(|| value(e, b"name")).or_else(|| value(e, b"ref")) {
                Some(n) => format!("<{tag}> {n:?}"),
                None => format!("<{tag}>"),
            };
            return Err(refuse(what));
        }
    }
    Ok(())
}

/// The window of the product that just closed.
fn window(id: &str, open: &mut Open) -> Result<Window> {
    let params = open.product.take().unwrap_or_default();
    let refuse = |what: String| anyhow!("spectrum {id:?}: a product states {what}, which the archive's product window does not hold: refused");
    if open.windows == 0 {
        return Err(refuse("no isolationWindow".into()));
    }
    let (mut target, mut lower, mut upper) = (None, None, None);
    for (acc, v, unit) in params {
        let slot = match acc.as_str() {
            "MS:1000827" => &mut target,
            "MS:1000828" => &mut lower,
            "MS:1000829" => &mut upper,
            _ => return Err(refuse(format!("the term {acc:?}"))),
        };
        if unit.as_deref().is_some_and(|u| u != "MS:1000040") {
            return Err(refuse(format!("{acc} in {}", unit.unwrap_or_default())));
        }
        let x: f32 = v.trim().parse().map_err(|_| refuse(format!("{acc} = {v:?}, not a number")))?;
        if !x.is_finite() || slot.replace(x as f64).is_some() {
            return Err(refuse(format!("{acc} twice or not finite")));
        }
    }
    let target = target.ok_or_else(|| refuse("no isolation window target m/z (MS:1000827)".into()))?;
    let offsets = match (lower, upper) {
        (Some(l), Some(u)) => Some((l, u)),
        (None, None) => None,
        _ => return Err(refuse("one isolation window offset without the other".into())),
    };
    Ok(Window { target, offsets })
}

/// A stored value as mzML text: the shortest decimal of the float32 the archive holds (or of the
/// float64 a third-party archive holds, when it is no float32).
fn number(x: f64) -> String {
    if (x as f32) as f64 == x {
        (x as f32).to_string()
    } else {
        x.to_string()
    }
}

fn param(acc: &str, name: &str, x: f64) -> String {
    format!(
        "<cvParam cvRef=\"MS\" accession=\"{acc}\" name=\"{name}\" value=\"{}\" unitCvRef=\"MS\" unitAccession=\"MS:1000040\" unitName=\"m/z\"/>",
        number(x)
    )
}

/// A spectrum's `<productList>` element.
pub fn xml(windows: &[Window]) -> String {
    let mut s = format!("<productList count=\"{}\">\n", windows.len());
    for w in windows {
        s.push_str("  <product>\n    <isolationWindow>\n      ");
        s.push_str(&param("MS:1000827", "isolation window target m/z", w.target));
        if let Some((lo, hi)) = w.offsets {
            s.push_str("\n      ");
            s.push_str(&param("MS:1000828", "isolation window lower offset", lo));
            s.push_str("\n      ");
            s.push_str(&param("MS:1000829", "isolation window upper offset", hi));
        }
        s.push_str("\n    </isolationWindow>\n  </product>\n");
    }
    s.push_str("</productList>\n");
    s
}

/// The product lists still to be written: `(position of the spectrum in the written list, its
/// <productList>)`, queued by the lane before it hands the spectrum to mzdata's writer.
pub type Queue = Rc<RefCell<VecDeque<(usize, String)>>>;

const SPECTRUM: &[u8] = b"<spectrum ";
const ARRAYS: &[u8] = b"<binaryDataArrayList";
const END: &[u8] = b"</spectrum>";

/// A byte sink under mzdata's mzML writer that puts each queued `<productList>` into its
/// spectrum, where mzML places it: after the precursor list, before the arrays (or before
/// `</spectrum>` when there are none). It counts `<spectrum ` start tags to know which spectrum it
/// is in, and holds nothing but a tag's worth of bytes while it looks. mzdata records each
/// element's offset as it writes, before these bytes are added, so the index at the end of the
/// document (held from `<indexList `) has every offset moved on by the bytes inserted before it:
/// [`crate::mzml_index::IndexFixes`], under this sink, then finds each element where mzdata's own
/// offsets would have put it, and hashes the bytes as stored for `<fileChecksum>`.
pub struct Splice<W: Write> {
    inner: W,
    queue: Queue,
    held: Vec<u8>,
    /// mzdata's position of `held[0]`.
    base: u64,
    /// `(mzdata's position, bytes inserted there)`, ascending.
    inserted: Vec<(u64, u64)>,
    /// From `<indexList ` on, everything is held, to be shifted at `flush`.
    in_index: bool,
    seen: usize,
    armed: Option<String>,
}

const INDEX_LIST: &[u8] = b"<indexList ";

impl<W: Write> Splice<W> {
    pub fn new(inner: W, queue: Queue) -> Self {
        Self { inner, queue, held: Vec::new(), base: 0, inserted: Vec::new(), in_index: false, seen: 0, armed: None }
    }

    /// mzdata's offset `at` in the document as stored here.
    fn shifted(&self, at: u64) -> u64 {
        at + self.inserted.iter().take_while(|(p, _)| *p <= at).map(|(_, n)| n).sum::<u64>()
    }

    /// The held index with every `<offset …>N</offset>` and `<indexListOffset>N` shifted.
    fn shift_index(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len() + 64);
        let mut rest = text;
        loop {
            let next = [rest.find("<offset "), rest.find("<indexListOffset>")].into_iter().flatten().min();
            let Some(i) = next else { break };
            let Some(gt) = rest[i..].find('>').map(|g| i + g + 1) else { break };
            let end = rest[gt..].find('<').map_or(rest.len(), |e| gt + e);
            out.push_str(&rest[..gt]);
            match rest[gt..end].trim().parse::<u64>() {
                Ok(n) => out.push_str(&self.shifted(n).to_string()),
                Err(_) => out.push_str(&rest[gt..end]),
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }
}

impl<W: Write> Write for Splice<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.held.extend_from_slice(buf);
        if self.in_index {
            return Ok(buf.len());
        }
        let mut at = 0;
        loop {
            if let Some(list) = self.armed.as_ref() {
                let rest = &self.held[at..];
                let hit = [find(rest, ARRAYS), find(rest, END)].into_iter().flatten().min();
                match hit {
                    Some(i) => {
                        self.inner.write_all(&self.held[at..at + i])?;
                        self.inner.write_all(list.as_bytes())?;
                        self.inserted.push((self.base + (at + i) as u64, list.len() as u64));
                        self.armed = None;
                        at += i;
                    }
                    None => break,
                }
            } else {
                let rest = &self.held[at..];
                match (find(rest, SPECTRUM), find(rest, INDEX_LIST)) {
                    (_, Some(x)) if find(rest, SPECTRUM).is_none_or(|i| x < i) => {
                        self.inner.write_all(&self.held[at..at + x])?;
                        at += x;
                        self.held.drain(..at);
                        self.base += at as u64;
                        self.in_index = true;
                        return Ok(buf.len());
                    }
                    (Some(i), _) => {
                        let end = at + i + SPECTRUM.len();
                        self.inner.write_all(&self.held[at..end])?;
                        at = end;
                        let mut q = self.queue.borrow_mut();
                        if q.front().is_some_and(|(p, _)| *p == self.seen) {
                            self.armed = q.pop_front().map(|(_, s)| s);
                        }
                        self.seen += 1;
                    }
                    _ => break,
                }
            }
        }
        // Keep back what could be the start of a needle cut by the buffer's end.
        let keep = ARRAYS.len().max(END.len()).max(SPECTRUM.len()).max(INDEX_LIST.len()) - 1;
        let done = self.held.len().saturating_sub(keep).max(at);
        self.inner.write_all(&self.held[at..done])?;
        self.held.drain(..done);
        self.base += done as u64;
        Ok(buf.len())
    }

    /// mzdata flushes once, after the document is closed.
    fn flush(&mut self) -> io::Result<()> {
        if self.in_index && !self.inserted.is_empty() {
            let text = String::from_utf8_lossy(&self.held).into_owned();
            self.held = self.shift_index(&text).into_bytes();
        }
        self.inner.write_all(&self.held)?;
        self.held.clear();
        if self.armed.is_some() || !self.queue.borrow().is_empty() {
            return Err(io::Error::other("a spectrum productList was queued for a spectrum the mzML writer never wrote"));
        }
        self.inner.flush()
    }
}

impl<W: Write> Drop for Splice<W> {
    fn drop(&mut self) {
        if !self.held.is_empty() {
            let _ = self.inner.write_all(&self.held);
            self.held.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = r#"<mzML><run><spectrumList count="3">
<spectrum index="0" id="a&amp;1" defaultArrayLength="0"><productList count="2">
<product><isolationWindow>
<cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="300.25" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>
<cvParam cvRef="MS" accession="MS:1000828" name="isolation window lower offset" value="0.35" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>
<cvParam cvRef="MS" accession="MS:1000829" name="isolation window upper offset" value="0.5" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>
</isolationWindow></product>
<product><isolationWindow><cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="412.7"/></isolationWindow></product>
</productList></spectrum>
<spectrum index="1" id="b" defaultArrayLength="0"/>
<spectrum index="2" id="c" defaultArrayLength="0"><productList count="1"><product><isolationWindow><cvParam cvRef="MS" accession="MS:1000827" name="t" value="1e3"/><cvParam cvRef="MS" accession="MS:1000828" name="l" value="1"/><cvParam cvRef="MS" accession="MS:1000829" name="u" value="2"/></isolationWindow></product></productList></spectrum>
</spectrumList></run></mzML>"#;

    #[test]
    fn reads_each_spectrums_windows_by_position() {
        let mut c = parse(DOC.as_bytes()).unwrap();
        assert_eq!(c.count(), 3);
        let a = c.take(0, "a&1").unwrap().unwrap();
        assert_eq!(a, vec![
            Window { target: 300.25f32 as f64, offsets: Some((0.35f32 as f64, 0.5)) },
            Window { target: 412.7f32 as f64, offsets: None },
        ]);
        assert!(c.take(1, "b").unwrap().is_none());
        assert!(c.take(2, "x").is_err(), "an id mismatch is refused");
        let x = xml(&a);
        assert!(x.contains(r#"value="300.25""#) && x.contains(r#"value="0.35""#) && x.contains(r#"value="412.7""#), "{x}");
        assert_eq!(x.matches("<product>").count(), 2);
        assert_eq!(x.matches("MS:1000828").count(), 1, "a target-only window stays target-only");
    }

    #[test]
    fn refuses_what_the_window_cannot_hold() {
        for bad in [
            r#"<cvParam accession="MS:1000827" value="1"/><userParam name="q3 note" value="x"/>"#,
            r#"<cvParam accession="MS:1000827" value="1"/><cvParam accession="MS:1000828" value="1"/>"#,
            r#"<cvParam accession="MS:1000828" value="1"/><cvParam accession="MS:1000829" value="1"/>"#,
            r#"<cvParam accession="MS:1000827" value="1"/><cvParam accession="MS:1000500" value="1"/>"#,
            r#"<cvParam accession="MS:1000827" value="1" unitAccession="UO:0000221"/>"#,
            r#"<referenceableParamGroupRef ref="g"/><cvParam accession="MS:1000827" value="1"/>"#,
        ] {
            let doc = format!(r#"<spectrumList><spectrum id="s"><productList count="1"><product><isolationWindow>{bad}</isolationWindow></product></productList></spectrum></spectrumList>"#);
            let e = parse(doc.as_bytes()).unwrap_err().to_string();
            assert!(e.contains("\"s\"") && e.contains("refused"), "{bad}: {e}");
        }
        let doc = r#"<spectrumList><spectrum id="s"><productList count="1"><product/></productList></spectrum></spectrumList>"#;
        assert!(parse(doc.as_bytes()).is_err());
    }

    #[test]
    fn chromatogram_products_are_not_taken() {
        let doc = r#"<spectrumList count="0"/><chromatogramList><chromatogram id="c"><productList count="1"><product><isolationWindow><userParam name="x"/></isolationWindow></product></productList></chromatogram></chromatogramList>"#;
        assert!(parse(doc.as_bytes()).unwrap().is_empty());
    }

    /// The splice finds its places across any cut of the writer's buffers.
    #[test]
    fn splices_before_the_arrays_whatever_the_cuts() {
        let doc = "<spectrumList count=\"3\">\n<spectrum index=\"0\" id=\"a\"><cvParam/><binaryDataArrayList count=\"0\"/></spectrum>\n\
                   <spectrum index=\"1\" id=\"b\"><cvParam/><binaryDataArrayList count=\"0\"/></spectrum>\n\
                   <spectrum index=\"2\" id=\"c\"><cvParam/></spectrum>\n</spectrumList>";
        let want = doc;
        for cut in 1..40 {
            let q: Queue = Default::default();
            q.borrow_mut().extend([(0usize, "<P0/>".to_string()), (2, "<P2/>".to_string())]);
            let mut out = Vec::new();
            {
                let mut s = Splice::new(&mut out, q.clone());
                for chunk in doc.as_bytes().chunks(cut) {
                    s.write_all(chunk).unwrap();
                }
                s.flush().unwrap();
            }
            let got = String::from_utf8(out).unwrap();
            let expect = want
                .replacen("<cvParam/><binaryDataArrayList", "<cvParam/><P0/><binaryDataArrayList", 1)
                .replace("id=\"c\"><cvParam/></spectrum>", "id=\"c\"><cvParam/><P2/></spectrum>");
            assert_eq!(got, expect, "cut {cut}");
        }
    }

    /// The index's offsets move on by the bytes inserted before them, whatever the cuts.
    #[test]
    fn shifts_the_index_by_what_it_inserted() {
        let doc = "<spectrum id=\"a\"><binaryDataArrayList/></spectrum><spectrum id=\"b\"></spectrum>\
                   <indexList count=\"1\"><index name=\"spectrum\"><offset idRef=\"a\">0</offset><offset idRef=\"b\">51</offset></index></indexList>\
                   <indexListOffset>60</indexListOffset>";
        for cut in 1..30 {
            let q: Queue = Default::default();
            q.borrow_mut().push_back((0, "<P/>".into()));
            let mut out = Vec::new();
            {
                let mut s = Splice::new(&mut out, q);
                for chunk in doc.as_bytes().chunks(cut) {
                    s.write_all(chunk).unwrap();
                }
                s.flush().unwrap();
            }
            let got = String::from_utf8(out).unwrap();
            assert!(got.starts_with("<spectrum id=\"a\"><P/><binaryDataArrayList/>"), "{got}");
            assert!(got.contains(">0</offset>") && got.contains(">55</offset>") && got.contains("<indexListOffset>64<"), "cut {cut}: {got}");
        }
    }

    #[test]
    fn a_list_for_no_written_spectrum_is_an_error() {
        let q: Queue = Default::default();
        q.borrow_mut().push_back((5, "<P/>".into()));
        let mut out = Vec::new();
        let mut s = Splice::new(&mut out, q);
        s.write_all(b"<spectrum id=\"a\"></spectrum>").unwrap();
        assert!(s.flush().is_err());
    }
}
