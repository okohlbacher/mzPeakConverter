//! mzML input: the `<indexList>` and the `<fileChecksum>` of an `<indexedmzML>`, checked against
//! the bytes of the file before anything is read through them.
//!
//! Every mzML lane reads its spectra through mzdata's offset index (`SpectrumIterator` calls
//! `get_spectrum_by_index`, which seeks to the stored `<offset>` and parses from there), and mzdata
//! takes the `<indexList>` it finds at `<indexListOffset>` as stated: it checks one spectrum, and
//! rebuilds only when that one fails on a CRLF file. Writers get these numbers wrong in practice
//! (file-level tests on 695 mzML, 2026-12-05): ThermoRawFileParser writes every `<offset>` and the
//! `<indexListOffset>` 3 bytes early (into the indentation), OpenMS 3.7.0-pre its
//! `<indexListOffset>` 1 byte early (the newline before `<indexList>`). Those land in whitespace,
//! which mzdata's parser skips, so they read the right spectra. An offset that lands anywhere else
//! did not: inside the start tag, mzdata read no spectrum and the lane refused the file for the
//! spectra it could not read; on another spectrum's element (a stale index), it read that spectrum
//! in that position, and the output held the run's spectra in the wrong order, with no warning.
//!
//! [`check_offsets`] verifies each offset: the bytes there start the element the index names (a
//! `<spectrum` or `<chromatogram` start tag whose `id` is the index's key), or such a tag starts
//! within [`WINDOW`] bytes after it — a small early shift, corrected in place. An offset that names
//! neither is counted as not found; the caller then indexes the spectra by a scan of the file.
//! [`index_list_offset`] does the same for `<indexListOffset>` and `<indexList`.
//!
//! [`check_file_checksum`] hashes the file as the mzML specification defines its `<fileChecksum>`
//! (SHA-1 of the file up to and including the `<fileChecksum>` start tag) and reports a value that
//! disagrees: OpenMS writes `0`, Shimadzu LabSolutions hashes one byte too many. The converter never
//! takes a source file's checksum from this element — `MS:1000569` of the input is the SHA-1 of its
//! bytes ([`crate::embed_aux::sha1_hex`]) — so a wrong value only warrants a warning. The same pass
//! hashes the whole file, which `sha1_hex` then takes instead of reading the file again.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use sha1::{Digest, Sha1};

/// How far after a stated offset its element may start and still be taken for it: whitespace and a
/// few closing bytes, never a whole element (the id must match as well).
pub const WINDOW: u64 = 1024;
/// The longest start tag looked at for its `id`.
const TAG_MAX: usize = 8 * 1024;

/// What [`check_offsets`] found for one index.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    /// Offsets at their element.
    pub exact: usize,
    /// Offsets before their element by at most [`WINDOW`] bytes: corrected to the element.
    pub shifted: usize,
    /// Offsets that name no element of theirs: another element, the inside of a tag, past the end.
    pub missing: usize,
    /// The largest correction made.
    pub max_shift: u64,
}

impl Tally {
    /// Offsets that did not point at their element.
    pub fn bad(&self) -> usize {
        self.shifted + self.missing
    }
}

/// Check every offset of `index` against the file at `path`: each must name a start tag `<element`
/// whose `id` is the entry's key. An offset up to [`WINDOW`] bytes before its element is moved to it;
/// one that names nothing is left as it is and counted. A key carrying `\0` (the converter's key for
/// a repeated chromatogram id) is compared up to it.
pub fn check_offsets(path: &Path, index: &mut mzdata::io::OffsetIndex, element: &str) -> io::Result<Tally> {
    let mut file = BufReader::with_capacity(16 * 1024, File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let mut tally = Tally::default();
    let mut moved: Vec<(usize, u64)> = Vec::new();
    let mut buf = Vec::with_capacity(WINDOW as usize + TAG_MAX);
    for (i, (key, &offset)) in index.offsets.iter().enumerate() {
        let id = key.split('\0').next().unwrap_or(key);
        match locate(&mut file, len, offset, element, id, &mut buf)? {
            Some(at) if at == offset => tally.exact += 1,
            Some(at) => {
                tally.shifted += 1;
                tally.max_shift = tally.max_shift.max(at - offset);
                moved.push((i, at));
            }
            None => tally.missing += 1,
        }
    }
    for (i, at) in moved {
        if let Some((_, offset)) = index.offsets.get_index_mut(i) {
            *offset = at;
        }
    }
    Ok(tally)
}

/// Where the `<element` start tag with `id` starts, at `offset` or within [`WINDOW`] bytes after it.
fn locate(
    file: &mut BufReader<File>,
    len: u64,
    offset: u64,
    element: &str,
    id: &str,
    buf: &mut Vec<u8>,
) -> io::Result<Option<u64>> {
    if offset >= len {
        return Ok(None);
    }
    buf.clear();
    file.seek(SeekFrom::Start(offset))?;
    file.by_ref().take(WINDOW + TAG_MAX as u64).read_to_end(buf)?;
    let open = format!("<{element}");
    let mut from = 0usize;
    while let Some(i) = buf[from..].iter().position(|&b| b == b'<').map(|i| from + i) {
        if i as u64 > WINDOW {
            break;
        }
        let rest = &buf[i..];
        if rest.starts_with(open.as_bytes()) && rest.get(open.len()).is_some_and(|b| b.is_ascii_whitespace()) {
            // The first start tag of this element in the window decides: the element's own, or
            // another one — the next element, when the offset pointed into this one's tag.
            return Ok((start_tag_id(rest).as_deref() == Some(id)).then_some(offset + i as u64));
        }
        from = i + 1;
    }
    Ok(None)
}

/// The `id` of the start tag `tag` begins with, decoded as mzdata decodes it.
fn start_tag_id(tag: &[u8]) -> Option<String> {
    use quick_xml::events::Event;
    let end = tag.iter().position(|&b| b == b'>')?;
    let mut xml = quick_xml::Reader::from_reader(&tag[..=end]);
    match xml.read_event().ok()? {
        Event::Start(e) | Event::Empty(e) => e.attributes().flatten().find(|a| a.key.as_ref() == b"id").map(|a| {
            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(&a.value).into_owned())
        }),
        _ => None,
    }
}

/// An `<indexedmzML>`'s `<indexListOffset>` and where `<indexList` actually starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexListOffset {
    /// The value the document states.
    pub stated: u64,
    /// The `<indexList` start tag at it or within [`WINDOW`] bytes after it; `None` when there is none.
    pub found: Option<u64>,
}

/// The `<indexListOffset>` of the document at `path`, checked: `None` when the document states none
/// (a plain mzML, an imzML).
pub fn index_list_offset(path: &Path) -> Option<IndexListOffset> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut end = Vec::new();
    f.read_to_end(&mut end).ok()?;
    let end = String::from_utf8_lossy(&end);
    let value = &end[end.rfind("<indexListOffset>")? + "<indexListOffset>".len()..];
    let stated: u64 = value[..value.find('<')?].trim().parse().ok()?;
    let mut found = None;
    if stated < len {
        let mut window = Vec::new();
        f.seek(SeekFrom::Start(stated)).ok()?;
        f.take(WINDOW + 11).read_to_end(&mut window).ok()?;
        found = window
            .windows(11)
            .position(|w| w.starts_with(b"<indexList") && (w[10] == b'>' || w[10].is_ascii_whitespace()))
            .filter(|&i| i as u64 <= WINDOW)
            .map(|i| stated + i as u64);
    }
    Some(IndexListOffset { stated, found })
}

/// A `<fileChecksum>` that disagrees with the file ([`check_file_checksum`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecksumMismatch {
    /// The value the document states, trimmed.
    pub stated: String,
    /// The SHA-1 of the file up to and including the `<fileChecksum>` start tag.
    pub computed: String,
}

/// Check the `<fileChecksum>` of the `<indexedmzML>` at `path` against the file. `Ok(None)` when the
/// document states none, or the value it states is the SHA-1 the mzML specification defines (hex,
/// either case). The whole-file SHA-1 the same pass computes is handed to
/// [`crate::embed_aux::remember_sha1`].
pub fn check_file_checksum(path: &Path) -> io::Result<Option<ChecksumMismatch>> {
    const OPEN: &[u8] = b"<fileChecksum>";
    const CLOSE: &[u8] = b"</fileChecksum>";
    let mut f = File::open(path)?;
    let meta = f.metadata()?;
    let len = meta.len();
    let tail_at = len.saturating_sub(4096);
    f.seek(SeekFrom::Start(tail_at))?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail)?;
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).rposition(|w| w == needle);
    let (Some(open), Some(close)) = (find(&tail, OPEN), find(&tail, CLOSE)) else { return Ok(None) };
    if close < open + OPEN.len() || find(&tail, b"</indexedmzML>").is_none() {
        return Ok(None);
    }
    let stated = String::from_utf8_lossy(&tail[open + OPEN.len()..close]).trim().to_string();
    // Hash up to and including the start tag, keep that state, and go on to the end of the file.
    let prefix_end = tail_at + (open + OPEN.len()) as u64;
    f.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(1 << 20, f);
    let mut sha = Sha1::new();
    io::copy(&mut reader.by_ref().take(prefix_end), &mut HashWriter(&mut sha))?;
    let computed = crate::embed_aux::hex_lower(&sha.clone().finalize());
    io::copy(&mut reader, &mut HashWriter(&mut sha))?;
    crate::embed_aux::remember_sha1(path, &meta, crate::embed_aux::hex_lower(&sha.finalize()));
    Ok((!stated.eq_ignore_ascii_case(&computed)).then_some(ChecksumMismatch { stated, computed }))
}

struct HashWriter<'a>(&'a mut Sha1);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An indexed document with two spectra and a chromatogram, its offsets moved by `shift` and
    /// its `<indexListOffset>` by `list_shift`, and `checksum` (`None`: the true SHA-1).
    pub(crate) fn indexed(shift: i64, list_shift: i64, checksum: Option<&str>) -> Vec<u8> {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<indexedmzML>\n  <mzML>\n    <run>\n      <spectrumList count=\"2\">\n        \
                    <spectrum id=\"scan=1\" index=\"0\"></spectrum>\n        <spectrum id=\"a&amp;b\" index=\"1\"></spectrum>\n      </spectrumList>\n      \
                    <chromatogramList count=\"1\">\n        <chromatogram id=\"tic\" index=\"0\"></chromatogram>\n      </chromatogramList>\n    </run>\n  </mzML>\n";
        let at = |needle: &str| body.find(needle).unwrap() as i64;
        let off = |needle: &str| (at(needle) + shift).to_string();
        let mut doc = format!(
            "{body}  <indexList count=\"2\">\n    <index name=\"spectrum\">\n      <offset idRef=\"scan=1\">{}</offset>\n      \
             <offset idRef=\"a&amp;b\">{}</offset>\n    </index>\n    <index name=\"chromatogram\">\n      <offset idRef=\"tic\">{}</offset>\n    \
             </index>\n  </indexList>\n  <indexListOffset>{}</indexListOffset>\n  <fileChecksum>",
            off("<spectrum id=\"scan=1\""),
            off("<spectrum id=\"a&amp;b\""),
            off("<chromatogram "),
            body.len() as i64 + 2 + list_shift
        );
        let sha = hex::encode(Sha1::digest(doc.as_bytes()));
        doc.push_str(checksum.unwrap_or(&sha));
        doc.push_str("</fileChecksum>\n</indexedmzML>\n");
        doc.into_bytes()
    }

    fn written(doc: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.mzML");
        std::fs::write(&path, doc).unwrap();
        (dir, path)
    }

    fn index_of(doc: &[u8], name: &str) -> mzdata::io::OffsetIndex {
        let text = String::from_utf8_lossy(doc);
        let list = &text[text.find(&format!("<index name=\"{name}\">")).unwrap()..];
        let list = &list[..list.find("</index>").unwrap()];
        let mut index = mzdata::io::OffsetIndex::new(name.to_string());
        for part in list.split("<offset idRef=\"").skip(1) {
            let (id, rest) = part.split_once('"').unwrap();
            let value = rest[rest.find('>').unwrap() + 1..rest.find('<').unwrap()].parse().unwrap();
            index.insert(id.replace("&amp;", "&"), value);
        }
        index
    }

    #[test]
    fn exact_offsets_are_left_alone() {
        let doc = indexed(0, 0, None);
        let (_d, path) = written(&doc);
        let mut index = index_of(&doc, "spectrum");
        let before = index.offsets.clone();
        let tally = check_offsets(&path, &mut index, "spectrum").unwrap();
        assert_eq!(tally, Tally { exact: 2, ..Default::default() });
        assert_eq!(index.offsets, before);
        let list = index_list_offset(&path).unwrap();
        assert_eq!(list.found, Some(list.stated));
        assert_eq!(check_file_checksum(&path).unwrap(), None);
    }

    /// ThermoRawFileParser: every offset and the `<indexListOffset>` 3 bytes early, in the indentation.
    #[test]
    fn early_offsets_are_moved_to_their_element() {
        let doc = indexed(-3, -3, None);
        let (_d, path) = written(&doc);
        for name in ["spectrum", "chromatogram"] {
            let mut index = index_of(&doc, name);
            let tally = check_offsets(&path, &mut index, name).unwrap();
            assert_eq!((tally.exact, tally.shifted, tally.missing, tally.max_shift), (0, index.len(), 0, 3));
            for (id, &at) in index.offsets.iter() {
                let rest = &doc[at as usize..];
                assert!(rest.starts_with(format!("<{name} id=\"{}\"", id.replace('&', "&amp;")).as_bytes()), "{id}");
            }
        }
        let list = index_list_offset(&path).unwrap();
        assert_eq!(list.found, Some(list.stated + 3));
    }

    /// An offset inside its start tag, or on another element, names nothing of its own.
    #[test]
    fn late_and_stale_offsets_are_not_found() {
        let doc = indexed(3, 3, None);
        let (_d, path) = written(&doc);
        let mut index = index_of(&doc, "spectrum");
        assert_eq!(check_offsets(&path, &mut index, "spectrum").unwrap().missing, 2);
        assert_eq!(index_list_offset(&path).unwrap().found, None);

        let doc = indexed(0, 0, None);
        let (_d, path) = written(&doc);
        let mut index = index_of(&doc, "spectrum");
        let (a, b) = (index.get("scan=1").unwrap(), index.get("a&b").unwrap());
        index.insert("scan=1", b);
        index.insert("a&b", a);
        let tally = check_offsets(&path, &mut index, "spectrum").unwrap();
        assert_eq!(tally.missing, 2, "{tally:?}");
        index.insert("scan=1", doc.len() as u64 + 10);
        assert_eq!(check_offsets(&path, &mut index, "spectrum").unwrap().missing, 2, "past the end");
    }

    /// OpenMS writes `0`; Shimadzu LabSolutions hashes one byte too many.
    #[test]
    fn a_file_checksum_that_disagrees_is_reported() {
        let doc = indexed(0, -1, Some("0"));
        let (_d, path) = written(&doc);
        let found = check_file_checksum(&path).unwrap().expect("a mismatch");
        assert_eq!(found.stated, "0");
        let prefix = &doc[..doc.windows(14).position(|w| w == b"<fileChecksum>").unwrap() + 14];
        assert_eq!(found.computed, hex::encode(Sha1::digest(prefix)));
        // The whole-file digest computed on the way is the one `sha1_hex` gives.
        assert_eq!(crate::embed_aux::sha1_hex(&path).unwrap(), hex::encode(Sha1::digest(&doc)));

        let one_more = hex::encode(Sha1::digest(&doc[..prefix.len() + 1]));
        let doc = indexed(0, 0, Some(&one_more.to_uppercase()));
        let (_d, path) = written(&doc);
        assert_eq!(check_file_checksum(&path).unwrap().map(|m| m.stated), Some(one_more.to_uppercase()));

        let (_d, path) = written(b"<mzML></mzML>\n");
        assert_eq!(check_file_checksum(&path).unwrap(), None, "no checksum stated");
    }
}
