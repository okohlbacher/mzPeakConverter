//! A spectrum's SRM/MRM product selections (`<spectrum><productList>`, the Q3 windows).
//!
//! mzdata's mzML reader parses a spectrum's `<productList>` and then drops it: its
//! `SpectrumDescription` has no products (a chromatogram's it keeps). [`read`] takes them from the
//! source's own text, keyed by the spectrum's position in the spectrum list and checked against
//! its id. The same streamed pass captures precursor mobility terms and selected-ion lists that
//! need to distinguish multiple ions or a stated zero intensity. The
//! archive lane hands each spectrum's to the writer's `spectra_metadata_products` facet
//! (`SpectrumBuilder::append_products`); the mzML exports put them back with [`Splice`], a byte
//! sink under mzdata's writer, which also has no field to write them from.
//!
//! Target and offsets are independent, optional m/z fields. Parameters and explicit precursor
//! relationships travel with the products. mzML has no native product-to-precursor link or
//! product-level parameter list, so an isolation-window user parameter carries those fields.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufReader, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;

use anyhow::{anyhow, bail, Context, Result};
use mzpeak_prototyping::{
    param::{LiteralCvParam, MOBILITY_WINDOW_DERIVATION, carry_precursor_window_param, precursor_mobility_accession},
    reader::{ProductParameter, SpectrumProduct},
};
use mzdata::{prelude::*, spectrum::SelectedIon};
use quick_xml::events::{BytesStart, Event};

use crate::mzml_isolation::find;
use crate::mzml_refs::value;

const LITERAL_PARAMETER: &str = "mzPeak product parameter";
const PRODUCT_METADATA: &str = "mzPeak product metadata";
const UNRESOLVED_PRECURSOR: &str = "mzPeak product precursor spectrum ID";

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct ProductMetadata {
    precursor_id: Option<String>,
    absent_window: bool,
    parameters: Vec<ProductParameter>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Window {
    pub present: bool,
    pub target: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    pub parameters: Vec<ProductParameter>,
    metadata: ProductMetadata,
}

impl Window {
    pub fn from_archive(mut product: SpectrumProduct, mut precursor_id: Option<String>) -> Self {
        if precursor_id.is_none() {
            if let Some(i) = product.parameters.iter().position(|p| {
                p.name == UNRESOLVED_PRECURSOR && p.accession.is_none() && p.unit.is_none() && p.value.is_string()
            }) {
                precursor_id = product.parameters.remove(i).value.as_str().map(str::to_owned);
            }
        }
        Self {
            present: product.window_present,
            target: product.target,
            lower: product.lower_offset,
            upper: product.upper_offset,
            parameters: product.window_parameters,
            metadata: ProductMetadata { precursor_id, parameters: product.parameters, ..Default::default() },
        }
    }

    pub fn append_to(
        mut self,
        writer: &mut mzpeak_prototyping::writer::SpectrumBuilder,
        parent_indices: &std::collections::HashMap<String, u64>,
    ) {
        let parent = self.metadata.precursor_id.as_ref().and_then(|id| parent_indices.get(id)).copied();
        if parent.is_none() {
            if let Some(id) = self.metadata.precursor_id.take() {
                self.metadata.parameters.push(ProductParameter {
                    name: UNRESOLVED_PRECURSOR.into(),
                    accession: None,
                    unit: None,
                    value: id.into(),
                });
            }
        }
        let row = SpectrumProduct {
            source_index: 0,
            precursor_index: parent,
            product_index: None,
            window_present: self.present,
            target: self.target,
            lower_offset: self.lower,
            upper_offset: self.upper,
            parameters: self.metadata.parameters,
            window_parameters: self.parameters,
        };
        writer.append_product(&row);
    }
}

/// The products of one spectrum list, by the spectrum's 0-based position in it, with the id the
/// source states for it.
#[derive(Debug, Default)]
pub struct Captured {
    by_position: BTreeMap<usize, (String, Vec<Window>)>,
    selected_ions: BTreeMap<usize, (String, Vec<(usize, Vec<SelectedIon>)>)>,
    precursor_windows: BTreeMap<usize, (String, Vec<(usize, mzdata::Param)>)>,
    damaged_chromatograms: bool,
    /// Whether a `<scan>` names a spectrum (`spectrumRef`, in any attribute order; ProteoWizard
    /// names the frames of a combined timsTOF spectrum so): the archive lane then tells local ids
    /// from external ones.
    pub scan_references: bool,
    /// The scans that name an external spectrum the schema's way, `sourceFileRef` with
    /// `externalSpectrumID` (which mzdata's reader does not read), by spectrum position:
    /// (scan ordinal, source file id, native id).
    external_scans: BTreeMap<usize, (String, Vec<(usize, String, String)>)>,
    chromatogram_ions: BTreeMap<String, Vec<SelectedIon>>,
    chromatogram_windows: BTreeMap<String, Vec<mzdata::Param>>,
}

impl Captured {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.by_position.is_empty()
    }

    pub fn count(&self) -> usize {
        self.by_position.values().map(|(_, w)| w.len()).sum()
    }

    /// Resolve explicit product links only to spectra selected for this import.
    pub fn parent_indices(
        &self, index: &mzdata::io::OffsetIndex, cap: Option<usize>,
    ) -> std::collections::HashMap<String, u64> {
        self.by_position.values().flat_map(|(_, windows)| windows).filter_map(|w| {
            let id = w.metadata.precursor_id.as_ref()?;
            let pos = index.index_of(id).filter(|&i| cap.is_none_or(|cap| i < cap))?;
            Some((id.clone(), pos as u64))
        }).collect()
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

    pub fn attach_precursor_metadata(
        &mut self,
        position: usize,
        spectrum: &mut mzdata::spectrum::SpectrumDescription,
    ) -> Result<()> {
        if let Some((id, selections)) = self.selected_ions.remove(&position) {
            if id != spectrum.id {
                bail!("spectrum {position} from the selected-ion metadata has id {id:?}, got {:?}", spectrum.id);
            }
            for (index, ions) in selections {
                let Some(precursor) = spectrum.precursor.get_mut(index) else {
                    bail!("spectrum {id:?} has no precursor {index} for its selected ions");
                };
                precursor.ions = ions;
            }
        }
        let Some((id, terms)) = self.precursor_windows.remove(&position) else {
            return Ok(());
        };
        if id != spectrum.id {
            bail!("spectrum {position} from the mobility window metadata has id {id:?}, got {:?}", spectrum.id);
        }
        for (index, param) in terms {
            let Some(precursor) = spectrum.precursor.iter_mut().nth(index) else {
                bail!("spectrum {id:?} has no precursor {index} for its ion mobility isolation window");
            };
            if !precursor.activation.params.contains(&param) {
                precursor.activation.params.push(param);
            }
        }
        Ok(())
    }

    pub fn has_external_scans(&self) -> bool {
        !self.external_scans.is_empty()
    }

    /// The external spectra the scans of the spectrum at `position` name by `sourceFileRef` and
    /// `externalSpectrumID`: (scan ordinal, source file id, native id).
    pub fn take_external_scans(&mut self, position: usize, id: &str) -> Vec<(usize, String, String)> {
        match self.external_scans.remove(&position) {
            Some((stated, scans)) if stated == id => scans,
            _ => Vec::new(),
        }
    }

    pub fn remaining_precursor_windows(&self) -> usize {
        self.precursor_windows.len()
    }

    pub fn remaining_selected_ions(&self) -> usize {
        self.selected_ions.len()
    }

    pub fn attach_chromatogram_metadata(
        &mut self,
        key: Option<&str>,
        chromatogram: &mut mzdata::spectrum::ChromatogramDescription,
    ) {
        let key = key.unwrap_or(&chromatogram.id);
        if let Some(precursor) = chromatogram.precursor.first_mut() {
            if let Some(ions) = self.chromatogram_ions.remove(key) {
                precursor.ions = ions;
            }
            if let Some(params) = self.chromatogram_windows.remove(key) {
                for param in params {
                    if !precursor.activation.params.contains(&param) {
                        precursor.activation.params.push(param);
                    }
                }
            }
        }
    }

    pub fn finish_chromatogram_metadata(&self, unreadable_chromatograms: impl FnOnce() -> bool) -> Result<()> {
        let unmatched = self.chromatogram_windows.keys().next().map(|key| ("ion mobility isolation window", key))
            .or_else(|| self.chromatogram_ions.keys().next().map(|key| ("selected ions", key)));
        if let Some((kind, key)) = unmatched {
            let id = key.split('\0').next().unwrap_or(key);
            if !self.damaged_chromatograms && !unreadable_chromatograms() {
                bail!("unmatched {kind} in chromatogram {id:?}");
            }
            log::warn!("unmatched {kind} in unreadable chromatogram {id:?}");
        }
        Ok(())
    }

    /// The products of spectra never taken (spectra after a `MZPC_MAX_SPECTRA` cap, or one
    /// skipped): `(spectra, products)`.
    pub fn left(&self) -> (usize, usize) {
        (self.by_position.len(), self.count())
    }
}

/// Capture product windows, precursor mobility terms and selected ions in one streamed XML pass.
pub fn read(path: &Path, chromatograms: Option<&mzdata::io::OffsetIndex>) -> Result<Captured> {
    // `spectrumRef` and `externalSpectrumID`: a scan's reference to another spectrum, which the
    // pass reads in whatever attribute order the source writes it.
    let mentioned = crate::imaging::file_mentions(path, [
        "productList", "selectedIonList", "MS:1004014", "MS:1004015", "MS:1004016", "spectrumRef", "externalSpectrumID",
    ]).with_context(|| format!("reading {}", path.display()))?;
    if !mentioned.into_iter().any(|present| present) {
        return Ok(Captured::default());
    }
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut input = BufReader::new(file);
    let mut groups = BTreeMap::new();
    let (mut captured, damaged_chromatogram_list) = parse_xml(&mut input, &mut groups, false)?;
    captured.damaged_chromatograms = damaged_chromatogram_list;
    if let Some(index) = chromatograms.filter(|i| !i.is_empty())
        && (damaged_chromatogram_list || index.iter().any(|(key, _)| key.contains('\0')))
    {
        // Independently parse each indexed trace after XML damage. Repeated
        // native IDs also need separate parsing so their offset aliases can
        // keep distinct metadata for each occurrence.
        captured.chromatogram_ions.clear();
        captured.chromatogram_windows.clear();
        for (key, &offset) in index.iter() {
            input.seek(SeekFrom::Start(offset))?;
            match parse_xml(&mut input, &mut groups, true) {
                Ok((mut metadata, false)) => {
                    if let Some((_, ions)) = metadata.chromatogram_ions.pop_first() {
                        captured.chromatogram_ions.insert(key.to_string(), ions);
                    }
                    if let Some((_, windows)) = metadata.chromatogram_windows.pop_first() {
                        captured.chromatogram_windows.insert(key.to_string(), windows);
                    }
                }
                _ => captured.damaged_chromatograms = true,
            }
        }
    }
    Ok(captured)
}

/// Where the pass stands inside a spectrum's product list.
#[derive(Default)]
struct Open {
    product: Option<Window>,
    in_window: bool,
}

#[cfg(test)]
fn parse(input: impl io::BufRead) -> Result<Captured> {
    parse_xml(input, &mut BTreeMap::new(), false).map(|(captured, _)| captured)
}

fn parse_xml(
    input: impl io::BufRead,
    groups: &mut BTreeMap<String, Vec<ProductParameter>>,
    one_chromatogram: bool,
) -> Result<(Captured, bool)> {
    let mut reader = quick_xml::Reader::from_reader(input);
    let mut buf = Vec::new();
    let mut out = Captured::default();
    // The current spectrum: its position and id; `products` while inside its `<productList>`.
    let mut spectrum: Option<(usize, String)> = None;
    let mut position = 0usize;
    let mut list: Option<(Vec<Window>, Open)> = None;
    let mut group: Option<String> = None;
    let mut next_precursor = 0;
    let mut next_scan = 0;
    let mut precursor = None;
    let mut chromatogram: Option<String> = None;
    let mut chromatogram_open = false;
    let mut in_chromatograms = false;
    let mut precursor_window = false;
    let mut ions = Vec::new();
    let mut ion = None;
    loop {
        let event = match reader.read_event_into(&mut buf) {
            Ok(event) => event,
            Err(_) if in_chromatograms && !one_chromatogram => return Ok((out, true)),
            Err(err) => return Err(err).context("parsing the source's precursor and product metadata"),
        };
        let (e, empty) = match &event {
            Event::Start(e) => (Some(e.clone()), false),
            Event::Empty(e) => (Some(e.clone()), true),
            Event::End(e) => {
                match e.local_name().as_ref() {
                    b"referenceableParamGroup" => group = None,
                    b"spectrum" => {
                        spectrum = None;
                        next_precursor = 0;
                        next_scan = 0;
                    }
                    b"precursor" => precursor = None,
                    b"selectedIon" => ions.extend(ion.take()),
                    b"selectedIonList" => {
                        let needs_capture = ions.len() > 1 || ions.first().is_some_and(|ion: &SelectedIon| {
                            ion.intensity.to_bits() == (-0.0_f32).to_bits()
                        });
                        if needs_capture && let Some(precursor) = precursor {
                            if let Some((position, id)) = &spectrum {
                                out.selected_ions.entry(*position).or_insert_with(|| (id.clone(), Vec::new()))
                                    .1.push((precursor, std::mem::take(&mut ions)));
                            } else if let Some(id) = &chromatogram {
                                out.chromatogram_ions.insert(id.clone(), std::mem::take(&mut ions));
                            }
                        }
                        ions.clear();
                    }
                    b"chromatogram" => {
                        if one_chromatogram {
                            return Ok((out, false));
                        }
                        chromatogram = None;
                        chromatogram_open = false;
                        next_precursor = 0;
                    }
                    b"productList" if spectrum.is_some() => {
                        let (windows, _) = list.take().expect("a product list is open");
                        let (at, id) = spectrum.clone().expect("checked");
                        out.by_position.insert(at, (id, windows));
                    }
                    b"product" => {
                        if let Some((windows, open)) = list.as_mut() {
                            windows.extend(open.product.take());
                        }
                    }
                    b"isolationWindow" => {
                        precursor_window = false;
                        if let Some((_, open)) = list.as_mut() {
                            open.in_window = false;
                        }
                    }
                    b"run" => return Ok((out, one_chromatogram)),
                    _ => {}
                }
                buf.clear();
                continue;
            }
            Event::Eof => return Ok((out, one_chromatogram || in_chromatograms)),
            _ => {
                buf.clear();
                continue;
            }
        };
        let e = e.expect("start or empty");
        let local = e.local_name();
        let name = local.as_ref();
        match name {
            b"referenceableParamGroup" if !empty && spectrum.is_none() => {
                group = value(&e, b"id");
                if let Some(id) = &group {
                    groups.entry(id.clone()).or_default();
                }
            }
            b"cvParam" | b"userParam" if group.is_some() => {
                groups.get_mut(group.as_ref().unwrap()).unwrap().push(read_parameter(&e, name == b"cvParam"));
            }
            b"spectrum" => {
                spectrum = Some((position, value(&e, b"id").unwrap_or_default()));
                position += 1;
                if empty {
                    spectrum = None;
                }
            }
            b"scan" if spectrum.is_some() => {
                out.scan_references |= value(&e, b"spectrumRef").is_some();
                if let (Some(file), Some(native)) = (value(&e, b"sourceFileRef"), value(&e, b"externalSpectrumID")) {
                    let (at, id) = spectrum.clone().expect("checked");
                    out.external_scans.entry(at).or_insert_with(|| (id, Vec::new())).1.push((next_scan, file, native));
                }
                next_scan += 1;
            }
            b"chromatogramList" if !empty => in_chromatograms = true,
            b"chromatogram" if chromatogram_open => return Ok((out, true)),
            b"chromatogram" if !empty => {
                chromatogram_open = true;
                chromatogram = value(&e, b"id");
            }
            // mzdata makes no precursor of an empty `<precursor/>` (its empty-element handler has
            // no case for it), so neither does the count: the next precursor's metadata would land
            // on the one after it.
            b"precursor" if spectrum.is_some() || chromatogram.is_some() => {
                precursor = (!empty).then_some(next_precursor);
                next_precursor += usize::from(!empty);
            }
            b"selectedIon" if precursor.is_some() => {
                if empty {
                    ions.push(SelectedIon::default());
                } else {
                    ion = Some(SelectedIon::default());
                }
            }
            b"cvParam" | b"userParam" | b"referenceableParamGroupRef" if ion.is_some() => {
                let params = if name == b"referenceableParamGroupRef" {
                    value(&e, b"ref").and_then(|id| groups.get(&id).cloned()).unwrap_or_default()
                } else {
                    vec![read_parameter(&e, name == b"cvParam")]
                };
                for p in params {
                    fill_selected_ion(ion.as_mut().unwrap(), p)?;
                }
            }
            b"isolationWindow" if precursor.is_some() => precursor_window = !empty,
            b"cvParam" | b"userParam" | b"referenceableParamGroupRef" if precursor_window => {
                let id = spectrum.as_ref().map(|(_, id)| id)
                    .or(chromatogram.as_ref()).expect("precursor window belongs to an entity");
                let params = if name == b"referenceableParamGroupRef" {
                    value(&e, b"ref").and_then(|id| groups.get(&id).cloned()).unwrap_or_default()
                } else {
                    vec![read_parameter(&e, name == b"cvParam")]
                };
                for p in params {
                    if let Some(param) = precursor_window_param(p, id)? {
                        if let Some((at, _)) = &spectrum {
                            out.precursor_windows.entry(*at).or_insert_with(|| (id.clone(), Vec::new()))
                                .1.push((precursor.expect("a precursor window is active"), param));
                        } else {
                            out.chromatogram_windows.entry(id.clone()).or_default().push(param);
                        }
                    }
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
                let (windows, open) = list.as_mut().expect("checked");
                if name == b"product" && empty {
                    windows.push(Window::default());
                } else {
                    child(id, name, &e, empty, open, groups)?;
                }
            }
            _ => {}
        }
        buf.clear();
    }
}

// mzdata projects several selectedIon children onto a single ion. Preserve the original
// per-ion m/z, intensity, charge and parameters for such lists and explicitly stated zeroes.
fn fill_selected_ion(ion: &mut SelectedIon, p: ProductParameter) -> Result<()> {
    let number = || p.value.as_f64()
        .or_else(|| p.value.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
    match p.accession.as_deref() {
        Some("MS:1000744") if number().is_some() => ion.mz = number().unwrap(),
        Some("MS:1000042") if number().is_some() => {
            let intensity = number().unwrap() as f32;
            // SelectedIon carries a bare f32. Preserve stated zero separately
            // from the default positive zero used for an unstated intensity.
            ion.intensity = if intensity == 0.0 { -0.0 } else { intensity };
        }
        Some("MS:1000041") => {
            let charge = p.value.as_i64().or_else(|| p.value.as_str().and_then(|s| s.trim().parse().ok()));
            ion.charge = charge.and_then(|z| i32::try_from(z).ok());
        }
        _ => {
            let metadata: mzpeak_prototyping::param::MetaParam = serde_json::from_value(
                serde_json::json!({ "name": p.name, "accession": p.accession, "value": p.value, "unit": p.unit }),
            )?;
            ion.add_param(metadata.into());
        }
    }
    Ok(())
}

fn precursor_window_param(p: ProductParameter, id: &str) -> Result<Option<mzdata::Param>> {
    let value = if p.accession.as_deref().is_some_and(precursor_mobility_accession) {
        let value = p.value.as_f64().or_else(|| p.value.as_str().and_then(|s| s.trim().parse().ok()));
        let Some(value) = value.filter(|n| n.is_finite()) else {
            bail!("spectrum {id:?} has an invalid precursor mobility isolation term {:?}: {}", p.accession, p.value);
        };
        mzdata::params::Value::Float(value)
    } else if p.accession.is_none() && p.name == MOBILITY_WINDOW_DERIVATION {
        mzdata::params::Value::String(p.value.as_str().unwrap_or_default().to_owned())
    } else {
        return Ok(None);
    };
    let literal = LiteralCvParam { name: p.name, accession: p.accession, unit: p.unit };
    Ok(Some(carry_precursor_window_param(literal, value)))
}

pub(crate) fn read_parameter(e: &BytesStart, controlled: bool) -> ProductParameter {
    let text = value(e, b"value");
    let value = match (value(e, b"type").as_deref(), text) {
        (_, None) => serde_json::Value::Null,
        (Some("xsd:boolean" | "xs:boolean"), Some(v)) => match v.as_str() {
            "true" | "1" => true.into(),
            "false" | "0" => false.into(),
            _ => v.into(),
        },
        (Some("xsd:long" | "xsd:int" | "xsd:integer" | "xs:long" | "xs:int" | "xs:integer"), Some(v)) => {
            v.parse::<i64>().map_or_else(|_| v.into(), Into::into)
        }
        (Some("xsd:double" | "xsd:float" | "xs:double" | "xs:float"), Some(v)) => {
            v.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map_or_else(|| v.into(), Into::into)
        }
        (_, Some(v)) => v.into(),
    };
    let name = crate::mzml_refs::value(e, b"name").unwrap_or_default();
    let unit = crate::mzml_refs::value(e, b"unitAccession");
    // The general mzML compatibility pass may already have stashed a foreign CV binding.
    if !controlled && unit.is_none() {
        if let Some(binding) = name.strip_prefix("mzPeak literal CV ") {
            if let Ok(mut p) = serde_json::from_str::<ProductParameter>(binding) {
                p.value = value;
                return p;
            }
        }
    }
    ProductParameter {
        name,
        accession: controlled.then(|| crate::mzml_refs::value(e, b"accession")).flatten(),
        unit,
        value,
    }
}

/// One element inside a spectrum's product list.
fn child(
    id: &str,
    name: &[u8],
    e: &BytesStart,
    empty: bool,
    open: &mut Open,
    groups: &BTreeMap<String, Vec<ProductParameter>>,
) -> Result<()> {
    match name {
        b"product" => open.product = Some(Window::default()),
        b"isolationWindow" if open.product.is_some() => {
            let window = open.product.as_mut().unwrap();
            if window.present {
                bail!("spectrum {id:?} has a product with two isolation windows");
            }
            window.present = true;
            open.in_window = !empty;
        }
        b"cvParam" | b"userParam" if open.in_window => {
            let p = read_parameter(e, name == b"cvParam");
            let window = open.product.as_mut().unwrap();
            if p.accession.is_none() && p.unit.is_none() {
                if let Some(text) = p.value.as_str() {
                    if p.name == PRODUCT_METADATA {
                        if let Ok(meta) = serde_json::from_str::<ProductMetadata>(text) {
                            window.present = !meta.absent_window;
                            window.metadata = meta;
                            return Ok(());
                        }
                    }
                    if p.name == LITERAL_PARAMETER {
                        if let Ok(literal) = serde_json::from_str::<ProductParameter>(text) {
                            window.parameters.push(literal);
                            return Ok(());
                        }
                    }
                }
            }
            capture_parameter(window, p);
        }
        b"referenceableParamGroupRef" if open.in_window => {
            let group = value(e, b"ref").unwrap_or_default();
            let params = groups.get(&group).ok_or_else(|| anyhow!("spectrum {id:?} references unknown product parameter group {group:?}"))?;
            let window = open.product.as_mut().unwrap();
            for p in params {
                capture_parameter(window, p.clone());
            }
        }
        _ => bail!("spectrum {id:?} has an unexpected element <{}> in its product list", String::from_utf8_lossy(name)),
    }
    Ok(())
}

fn capture_parameter(window: &mut Window, p: ProductParameter) {
    let slot = match p.accession.as_deref() {
        Some("MS:1000827") => Some(&mut window.target),
        Some("MS:1000828") => Some(&mut window.lower),
        Some("MS:1000829") => Some(&mut window.upper),
        _ => None,
    };
    if let Some(slot) = slot.filter(|_| matches!(p.unit.as_deref(), None | Some("MS:1000040"))) {
        if slot.is_none() {
            let parsed = p.value.as_str().and_then(|v| v.trim().parse::<f64>().ok()).or_else(|| p.value.as_f64());
            if let Some(v) = parsed.filter(|x| x.is_finite() && (*x as f32).is_finite()) {
                *slot = Some(v as f32 as f64);
                return;
            }
        }
    }
    window.parameters.push(p);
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

fn escaped(value: &str) -> String {
    quick_xml::escape::escape(value).replace('\n', "&#10;").replace('\r', "&#13;").replace('\t', "&#9;")
}

fn user_param(name: &str, value: &str) -> String {
    format!("<userParam name=\"{}\" value=\"{}\"/>", escaped(name), escaped(value))
}

fn parameter(p: &ProductParameter) -> String {
    if p.unit.is_none() && !matches!(p.name.as_str(), PRODUCT_METADATA | LITERAL_PARAMETER) {
        if let Some(v) = p.value.as_str() {
            if let Some(acc) = p.accession.as_deref().filter(|a| a.starts_with("MS:") || a.starts_with("UO:")) {
                let cv = acc.split_once(':').unwrap().0;
                return format!("<cvParam cvRef=\"{cv}\" accession=\"{}\" name=\"{}\" value=\"{}\"/>",
                    escaped(acc), escaped(&p.name), escaped(v));
            }
            if p.accession.is_none() {
                return user_param(&p.name, v);
            }
        }
    }
    // Other namespaces and types may lack a usable declaration or textual mzML equivalent.
    user_param(LITERAL_PARAMETER, &serde_json::to_string(p).expect("serializing product parameter"))
}

/// A spectrum's `<productList>` element.
pub fn xml(windows: &[Window]) -> String {
    let mut s = format!("<productList count=\"{}\">\n", windows.len());
    for w in windows {
        let carrier = w.metadata.precursor_id.is_some() || !w.metadata.parameters.is_empty();
        if !w.present && !carrier {
            s.push_str("<product/>\n");
            continue;
        }
        s.push_str("<product><isolationWindow>\n");
        for (acc, name, value) in [
            ("MS:1000827", "isolation window target m/z", w.target),
            ("MS:1000828", "isolation window lower offset", w.lower),
            ("MS:1000829", "isolation window upper offset", w.upper),
        ] {
            if let Some(value) = value {
                s.push_str(&param(acc, name, value));
            }
        }
        let (cv, user): (Vec<_>, Vec<_>) = w.parameters.iter().map(parameter)
            .partition(|xml| xml.starts_with("<cvParam "));
        for p in cv.into_iter().chain(user) {
            s.push_str(&p);
        }
        if carrier {
            let mut metadata = w.metadata.clone();
            metadata.absent_window = !w.present;
            s.push_str(&user_param(PRODUCT_METADATA, &serde_json::to_string(&metadata).expect("serializing product metadata")));
        }
        s.push_str("</isolationWindow></product>\n");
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

    #[test]
    fn offset_retry_will_not_consume_a_nested_chromatogram() {
        let broken = br#"<chromatogram id="first"><chromatogram id="second"></chromatogram>"#;
        let (_, incomplete) = parse_xml(&broken[..], &mut BTreeMap::new(), true).unwrap();
        assert!(incomplete);
    }

    #[test]
    fn unmatched_metadata_is_fatal_when_every_trace_was_read() {
        let mut source = Captured::default();
        source.chromatogram_ions.insert("missing".into(), vec![SelectedIon::default()]);
        assert!(source.finish_chromatogram_metadata(|| false).is_err());
        assert!(source.finish_chromatogram_metadata(|| true).is_ok());
        source.damaged_chromatograms = true;
        assert!(source.finish_chromatogram_metadata(|| false).is_ok());
    }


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
            Window { present: true, target: Some(300.25), lower: Some(0.35f32 as f64), upper: Some(0.5), ..Default::default() },
            Window { present: true, target: Some(412.7f32 as f64), ..Default::default() },
        ]);
        assert!(c.take(1, "b").unwrap().is_none());
        assert!(c.take(2, "x").is_err(), "an id mismatch is refused");
        let x = xml(&a);
        assert!(x.contains(r#"value="300.25""#) && x.contains(r#"value="0.35""#) && x.contains(r#"value="412.7""#), "{x}");
        assert_eq!(x.matches("<product>").count(), 2);
        assert_eq!(x.matches("MS:1000828").count(), 1, "a target-only window stays target-only");
    }

    #[test]
    fn reads_sparse_windows_and_group_parameters() {
        let doc = r#"<referenceableParamGroup id="g"><userParam name="act" value="013"/></referenceableParamGroup>
<spectrumList><spectrum id="s"><productList count="3"><product/><product><isolationWindow/></product>
<product><isolationWindow><referenceableParamGroupRef ref="g"/>
<cvParam accession="MS:1000828" value="1"/>
<cvParam accession="CHMO:0000470" name="mass spectrometry" value="&amp;"/>
</isolationWindow></product></productList></spectrum></spectrumList>"#;
        let mut captured = parse(doc.as_bytes()).unwrap();
        let w = captured.take(0, "s").unwrap().unwrap();
        assert!(!w[0].present);
        assert!(w[1].present && w[1].target.is_none());
        assert_eq!(w[2].lower, Some(1.0));
        assert_eq!(w[2].upper, None);
        assert_eq!(w[2].parameters[0].value, "013");
        assert_eq!(w[2].parameters[1].accession.as_deref(), Some("CHMO:0000470"));
        assert_eq!(w[2].parameters[1].value, "&");
    }

    /// mzdata makes no precursor of an empty `<precursor/>`, so the selections of the next one
    /// belong to its first precursor (review 2026-12-03, Vibe); and a `<scan>`'s `spectrumRef` and
    /// `sourceFileRef` + `externalSpectrumID` are read in any attribute order.
    #[test]
    fn an_empty_precursor_takes_no_ordinal_and_scan_references_are_read() {
        let doc = r#"<spectrumList><spectrum id="s"><scanList><scan instrumentConfigurationRef="IC1"
  spectrumRef="frame=1 scan=2"/><scan externalSpectrumID="scan=9" sourceFileRef="sf1"/></scanList>
<precursorList count="2"><precursor/><precursor><selectedIonList count="2">
<selectedIon><cvParam accession="MS:1000744" name="selected ion m/z" value="400"/></selectedIon>
<selectedIon><cvParam accession="MS:1000744" name="selected ion m/z" value="500"/></selectedIon>
</selectedIonList></precursor></precursorList></spectrum></spectrumList>"#;
        let mut captured = parse(doc.as_bytes()).unwrap();
        assert!(captured.scan_references);
        assert_eq!(captured.take_external_scans(0, "s"), [(1, "sf1".to_string(), "scan=9".to_string())]);
        let (_, selections) = captured.selected_ions.remove(&0).unwrap();
        assert_eq!(selections.iter().map(|(at, ions)| (*at, ions.len())).collect::<Vec<_>>(), [(0, 2)]);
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
