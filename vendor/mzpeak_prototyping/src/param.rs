use std::{
    borrow::Borrow,
    collections::{HashMap, VecDeque},
    ops::Deref,
    vec,
};

use arrow::array::{
    ArrayBuilder, ArrayRef, BinaryBuilder, BooleanBuilder, Float32Builder, Float64Builder,
    Int32Builder, Int64Builder,
};
use chrono::{DateTime, FixedOffset};
use mzdata::params::{ParamDescribed, ParamLike, Unit};
use parquet::{
    arrow::{arrow_reader::ArrowReaderBuilder, ProjectionMask},
    file::metadata::ParquetMetaData,
};
use serde::{ser::SerializeSeq, Deserialize, Serialize};

/// Interpret Arrow's lossless Parquet string representations as processing identifiers.
pub(crate) fn processing_id_strings(column: &ArrayRef) -> Result<Option<ArrayRef>, arrow::error::ArrowError> {
    use arrow::datatypes::DataType;
    let wire = match column.data_type() {
        DataType::Dictionary(_, values) => values.as_ref(),
        wire => wire,
    };
    if matches!(wire, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View) {
        arrow::compute::cast(column, &DataType::LargeUtf8).map(Some)
    } else {
        Ok(None)
    }
}

/// A list of ion mobility point measures for scans
pub const ION_MOBILITY_SCAN_TERMS: [mzdata::params::CURIE; 4] = [
    // ion mobility drift time
    mzdata::curie!(MS:1002476),
    // inverse reduced ion mobility drift time
    mzdata::curie!(MS:1002815),
    // FAIMS compensation voltage
    mzdata::curie!(MS:1001581),
    // SELEXION compensation voltage
    mzdata::curie!(MS:1003371),
];

pub type CURIE = mzdata::params::CURIE;

/// Decode a typed unit without depending on the accession's zero padding.
pub fn known_unit_from_accession(accession: &str) -> mzdata::params::Unit {
    accession.parse::<CURIE>().map(|curie| mzdata::params::Unit::from_curie(&curie)).unwrap_or_default()
}

/// MS:1000044 `dissociation method`, the root Draft 6's `precursor_activation_must` allows.
pub const DISSOCIATION_METHOD: CURIE = mzdata::curie!(MS:1000044);

/// VENDORED PATCH (mzPeakConverter): MS:1000044 or any PSI-MS child of it, by accession, from the
/// vocabulary mzdata bundles, so a term newer than mzdata's `DissociationMethodTerm` enum counts.
pub fn is_dissociation_method(curie: &CURIE) -> bool {
    use mzdata::params::CVTraversal;
    static TERMS: std::sync::OnceLock<std::collections::HashSet<CURIE>> = std::sync::OnceLock::new();
    TERMS
        .get_or_init(|| {
            let cv = mzdata::params::MSVocabulary::init();
            let mut terms: std::collections::HashSet<CURIE> = cv
                .get_by_index(&DISSOCIATION_METHOD)
                .map(|t| cv.children_of_recursive(t.curie()).into_iter().map(|v| v.0).collect())
                .unwrap_or_default();
            terms.insert(DISSOCIATION_METHOD);
            terms
        })
        .contains(curie)
}

/// mzdata 0.67.1 attaches the SpectrumMill accession to Thermo's FAIMS voltage.
pub const FAIMS_COMPENSATION_VOLTAGE: CURIE = mzdata::curie!(MS:1001581);
pub const FAIMS_COMPENSATION_VOLTAGE_TEXT: &str = "MS:1001581";
pub const LEGACY_FAIMS_ACCESSION: &str = "MS:1001580";
pub const FAIMS_COMPENSATION_VOLTAGE_NAME: &str = "FAIMS compensation voltage";

pub fn is_legacy_faims_param(param: &mzdata::Param) -> bool {
    param.curie() == Some(mzdata::curie!(MS:1001580)) && param.name == FAIMS_COMPENSATION_VOLTAGE_NAME
}

pub fn normalize_faims_scan(scan: &mut mzdata::spectrum::ScanEvent) {
    if let Some(params) = scan.params.as_mut() {
        for param in params.iter_mut().filter(|param| is_legacy_faims_param(param)) {
            param.accession = Some(FAIMS_COMPENSATION_VOLTAGE.accession);
        }
    }
}


pub use mzdata::curie;

/// Converter-owned CV prefix for the provisional mzPeak grid/calibration terms (see `cv/mzpeak.obo`).
/// mzdata's [`CURIE`] cannot carry a non-standard prefix, so MZP terms are represented as
/// `ControlledVocabulary::Unknown` CURIEs (the accession is the MZP term number) and the prefix is
/// supplied here at the (de)serialisation boundary. Every CURIE string crosses through
/// [`curie_to_string`] / [`parse_curie`], so MZP is the only place a non-mzdata prefix appears.
pub const MZP_CV_PREFIX: &str = "MZP";

/// True for a converter-owned MZP term (an `Unknown`-CV CURIE). mzdata maps every unrecognised CV
/// prefix to `Unknown` and discards the prefix string, so within this converter — which only ever
/// constructs `Unknown` CURIEs for MZP terms — `Unknown` is synonymous with MZP.
#[inline]
pub fn is_mzp(c: &CURIE) -> bool {
    matches!(
        c.controlled_vocabulary,
        mzdata::params::ControlledVocabulary::Unknown
    )
}

/// The MZP vocabulary's version: `data-version` of `cv/mzpeak.obo`. DELIBERATE DEVIATION (not
/// upstream; converter-owned): bump it, and [`MZP_CV_URI`]'s tag, whenever the file changes — a test
/// in the converter pins the file's digest to this version — and tag the commit `mzp-cv-<version>`.
pub const MZP_CV_VERSION: &str = "0.2.0";
/// A fixed snapshot of the MZP vocabulary (conformance.md: a `uri` that identifies a fixed release or
/// snapshot), the tag `mzp-cv-<MZP_CV_VERSION>`; it pointed at `main` through 0.15.0.
pub const MZP_CV_URI: &str = "https://raw.githubusercontent.com/okohlbacher/mzPeakConverter/mzp-cv-0.2.0/cv/mzpeak.obo";

/// Compatibility fields retaining the exact Bruker interval endpoints.
pub const MZP_IM_WINDOW_LOWER: CURIE =
    CURIE::new(mzdata::params::ControlledVocabulary::Unknown, 1_000_006);
/// Upper endpoint of the same Bruker interval.
pub const MZP_IM_WINDOW_UPPER: CURIE =
    CURIE::new(mzdata::params::ControlledVocabulary::Unknown, 1_000_007);

/// The `cv_list` entry for the converter-owned MZP vocabulary (`cv/mzpeak.obo`). An archive that
/// carries any `MZP:` accession MUST list it, exactly as it lists MS and UO, so a reader can resolve
/// the prefix; the writer seeds only MS+UO, so lanes that emit MZP terms push this themselves
/// (see [`ensure_mzp_cv_entry`]).
pub fn mzp_cv_entry() -> ControlledVocabularyEntry {
    ControlledVocabularyEntry::new(
        MZP_CV_PREFIX,
        "mzPeak converter provisional controlled vocabulary",
        MZP_CV_URI,
        Some(MZP_CV_VERSION),
    )
}

/// Push [`mzp_cv_entry`] onto a `cv_list` unless an `MZP` entry is already there.
pub fn ensure_mzp_cv_entry(cvs: &mut Vec<ControlledVocabularyEntry>) {
    if !cvs.iter().any(|c| c.id == MZP_CV_PREFIX) {
        cvs.push(mzp_cv_entry());
    }
}

/// Render a CURIE to its wire string. MZP terms get the converter-owned `MZP:` prefix; everything
/// else uses mzdata's standard rendering. (mzdata's own `Display` *panics* on `Unknown`, so all
/// CURIE stringification in this crate MUST go through here.)
pub fn curie_to_string(c: &CURIE) -> String {
    if is_mzp(c) {
        format!("{}:{:07}", MZP_CV_PREFIX, c.accession)
    } else {
        mzdata::params::CURIE::from(*c).to_string()
    }
}

/// Parse a wire CURIE string, recognising the converter-owned `MZP:` prefix (which mzdata cannot
/// parse to a usable CV) and falling back to mzdata for standard prefixes.
pub fn parse_curie(v: &str) -> Result<CURIE, String> {
    if let Some(rest) = v.strip_prefix("MZP:").or_else(|| v.strip_prefix("MZP_")) {
        return rest.trim()
            .parse::<u32>()
            .map(|acc| CURIE::new(mzdata::params::ControlledVocabulary::Unknown, acc))
            .map_err(|e| format!("invalid MZP accession '{rest}': {e}"));
    }
    if let Some((prefix, accession)) = v.split_once(':') {
        use mzdata::params::ControlledVocabulary as CV;
        // mzdata's CURIE parser does not recognize these supported variants.
        let cv = match prefix {
            "BTO" => Some(CV::BTO),
            "NCIT" => Some(CV::NCIT),
            "PRIDE" => Some(CV::PRIDE),
            _ => None,
        };
        if let Some(cv) = cv {
            return accession.parse::<u32>().map(|accession| cv.curie(accession)).map_err(|e| e.to_string());
        }
    }
    let term = v.parse::<CURIE>().map_err(|e| e.to_string())?;
    if is_mzp(&term) {
        return Err(format!("unsupported CV prefix in {v:?}"));
    }
    Ok(term)
}

// Provide a way to JSON-serialize CURIEs as nullable string
pub(crate) fn opt_curie_serialize<S>(
    curie: &Option<CURIE>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match curie {
        Some(curie) => serializer.serialize_str(&curie_to_string(curie)),
        None => serializer.serialize_none(),
    }
}

pub(crate) fn path_or_curie_serialize<S>(
    value: &PathOrCURIE,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        PathOrCURIE::Path(items) => {
            let mut s = serializer.serialize_seq(Some(items.len()))?;
            for i in items.iter() {
                s.serialize_element(i)?;
            }
            s.end()
        }
        PathOrCURIE::CURIE(curie) => serializer.serialize_str(&curie_to_string(curie)),
        PathOrCURIE::None => serializer.serialize_none(),
    }
}

pub(crate) fn path_or_curie_deserialize<'de, D>(deserializer: D) -> Result<PathOrCURIE, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor {}
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = PathOrCURIE;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("CURIE string, list of strings, or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(PathOrCURIE::None)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            match parse_curie(v) {
                Ok(v) => Ok(PathOrCURIE::CURIE(v)),
                Err(_) => Ok(PathOrCURIE::None),
            }
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut path = Vec::new();
            while let Some(v) = seq.next_element::<String>()? {
                path.push(v);
            }
            Ok(PathOrCURIE::Path(path))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(PathOrCURIE::None)
        }
    }

    deserializer.deserialize_any(Visitor {})
}

// Provide a way to JSON-serialize CURIEs as string
pub(crate) fn curie_serialize<S>(curie: &CURIE, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&curie_to_string(curie))
}

// Provide a way to JSON-deserialize CURIEs from a nullable string
pub(crate) fn opt_curie_deserialize<'de, D>(deserializer: D) -> Result<Option<CURIE>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct CURIEVisit {}
    impl<'de> serde::de::Visitor<'de> for CURIEVisit {
        type Value = Option<CURIE>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("CURIE string or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            match parse_curie(v) {
                Ok(v) => Ok(Some(v)),
                Err(_) => Ok(None),
            }
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }
    }

    deserializer.deserialize_any(CURIEVisit {})
}

// Provide a way to JSON-deserialize CURIEs from a string
pub(crate) fn curie_deserialize<'de, D>(deserializer: D) -> Result<CURIE, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct CURIEVisit {}
    impl<'de> serde::de::Visitor<'de> for CURIEVisit {
        type Value = CURIE;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("CURIE string")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            match parse_curie(v) {
                Ok(v) => Ok(v),
                Err(e) => Err(E::custom(e)),
            }
        }
    }

    deserializer.deserialize_str(CURIEVisit {})
}

/// A [`serde_json`]-friendly version of [`Param`] that uses
/// [`serde_json::Value`] instead of [`ParamValueSplit`].
///
/// This type is used to represent parameters stored
/// in the metadata structures that are JSON-serialized in the
/// Parquet metadata footer.
/// mzdata carries these literal bindings in a reversible user-parameter name because
/// its CV enum cannot represent an arbitrary namespace. JSON and Parquet restore the
/// standard accession and unit string fields when writing an mzPeak.
#[derive(Serialize, Deserialize)]
pub struct LiteralCvParam {
    pub name: String,
    pub accession: Option<String>,
    pub unit: Option<String>,
}

impl LiteralCvParam {
    const PREFIX: &str = "mzPeak literal CV ";

    pub fn encode_name(&self) -> String {
        Self::PREFIX.to_owned() + &serde_json::to_string(self).expect("serializing literal CV parameter name")
    }

    pub fn decode_name(name: &str) -> Option<Self> {
        serde_json::from_str(name.strip_prefix(Self::PREFIX)?).ok()
    }

    pub fn unsupported(accession: Option<&str>, unit: Option<&str>) -> bool {
        accession.is_some_and(|text| parse_curie(text).is_err())
            || unit.is_some_and(|text| parse_curie(text).map_or(true, |term| Unit::from_curie(&term) == Unit::Unknown))
    }
}

/// What the writer states for an obsolete PSI-MS term (census 2026-12-03, `cv_terms_exist`):
/// `Some(Some((term, name)))` for one the vocabulary replaced, written as its replacement;
/// `Some(None)` for one with no replacement, written as a user parameter (the name, value and unit
/// kept, no accession); `None` for a term that is not obsolete.
// ponytail: mzdata's embedded vocabulary has no obsolete flag, so the obsolete terms seen in
// inputs are listed here (PSI-MS 4.2.18: none of the three has a replaced_by); replace with a
// lookup once the embedded vocabulary carries `is_obsolete` and `replaced_by`.
pub fn obsolete_term(curie: &CURIE) -> Option<Option<(CURIE, &'static str)>> {
    use mzdata::params::ControlledVocabulary;
    let rewrite = match (curie.controlled_vocabulary, curie.accession) {
        // linear (scan law; imzML), full scan (imzML), wavelength (laser; imzML)
        (ControlledVocabulary::MS, 1000095 | 1000498 | 1000843) => Some(None),
        _ => None,
    };
    if rewrite.is_some() {
        OBSOLETE_REWRITTEN.with(|seen| seen.borrow_mut().insert(curie_to_string(curie)));
    }
    rewrite
}

/// [`obsolete_term`] for a CURIE in text (a literal parameter's, a JSON block's).
pub fn obsolete_accession(accession: &str) -> Option<Option<(CURIE, &'static str)>> {
    parse_curie(accession).ok().as_ref().and_then(obsolete_term)
}

thread_local! {
    /// The obsolete accessions [`obsolete_term`] rewrote since [`take_obsolete_rewrites`] last
    /// emptied it: the writer empties it when it is built, the converter declares what it holds.
    static OBSOLETE_REWRITTEN: std::cell::RefCell<std::collections::BTreeSet<String>> = const { std::cell::RefCell::new(std::collections::BTreeSet::new()) };
}

/// The obsolete accessions rewritten on this thread since the last call, in order.
pub fn take_obsolete_rewrites() -> Vec<String> {
    OBSOLETE_REWRITTEN.with(|seen| std::mem::take(&mut *seen.borrow_mut()).into_iter().collect())
}

/// An obsolete term in a JSON parameter object (`{"accession": …, "name": …}`), anywhere in
/// `value`, as [`obsolete_term`] rules: its replacement, or no accession. For index blocks the
/// writer's own parameter types do not serialize (run parameters, contacts).
pub fn demote_obsolete_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(rule) = map.get("accession").and_then(serde_json::Value::as_str).and_then(obsolete_accession) {
                match rule {
                    Some((term, name)) => {
                        map.insert("accession".into(), curie_to_string(&term).into());
                        map.insert("name".into(), name.into());
                    }
                    None => {
                        map.insert("accession".into(), serde_json::Value::Null);
                    }
                }
            }
            map.values_mut().for_each(demote_obsolete_json);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(demote_obsolete_json),
        _ => {}
    }
}

/// DELIBERATE DEVIATION (Draft 6 param.md:14, mzPeakConverter #4): the name the vocabulary gives
/// `curie`, when `name` is another one. Inputs copy names from older releases ("Thermo RAW file",
/// "pixel size x"); the accession is what a term means, so the writer states its current name.
/// PSI-MS names are those of the release `cv_list` declares ([`MIN_PSI_MS_RELEASE`]): the
/// vocabulary mzdata embeds, and for the terms that release names otherwise or adds, the generated
/// [`crate::psi_ms_names`] table. `None` when the names agree (ASCII case aside), or the term is not
/// known.
pub fn current_cv_name(curie: &CURIE, name: &str) -> Option<std::borrow::Cow<'static, str>> {
    use mzdata::params::{ControlledVocabulary, MSVocabulary};
    let current: std::borrow::Cow<'static, str> = match curie.controlled_vocabulary {
        ControlledVocabulary::MS => {
            // The release `cv_list` declares names some terms otherwise than (or beyond) the one
            // mzdata embeds: its name, from the generated table. Instrument models are not listed.
            let renamed = crate::psi_ms_names::NAMES;
            if let Ok(i) = renamed.binary_search_by_key(&curie.accession, |&(accession, _)| accession) {
                let current = renamed[i].1;
                return (!current.eq_ignore_ascii_case(name)).then_some(current.into());
            }
            let term = MSVocabulary::init_static().get_by_index(curie)?;
            if term.name.eq_ignore_ascii_case(name) {
                return None;
            }
            // An instrument model (MS:1000031) keeps the input's name: a disagreeing name there
            // more often means a wrong accession (MS:1000639 written 'Thermo Exactive Orbitrap'),
            // and renaming would state the wrong instrument. The warning stays.
            let vocab = MSVocabulary::init_static();
            let mut stack: Vec<CURIE> = term.parents().cloned().collect();
            let mut seen = 0;
            while let Some(p) = stack.pop() {
                if p.accession == 1000031 {
                    return None;
                }
                seen += 1;
                if seen > 64 { break; }
                if let Some(t) = vocab.get_by_index(&p) {
                    stack.extend(t.parents().cloned());
                }
            }
            term.name.to_string().into()
        }
        // ponytail: mzdata ships no imagingMS vocabulary, so the IMS 1.1.0 renames seen in
        // imzML inputs are listed here; replace with a lookup once an embedded IMS table exists.
        ControlledVocabulary::IMS => match curie.accession {
            1000042 => "max count of pixels x",
            1000043 => "max count of pixels y",
            1000046 => "pixel size (x)",
            1000047 => "pixel size y",
            _ => return None,
        }
        .into(),
        _ => return None,
    };
    (!current.eq_ignore_ascii_case(name)).then_some(current)
}

/// DELIBERATE DEVIATION (Draft 6 spectra.md:96-99, mzPeakConverter #4): the nativeID format
/// (a child of MS:1000767) every one of `ids` follows, by its `key=value` keys, when there is one
/// such format. `None` for no id, for any id that does not parse, or for mixed formats.
pub fn native_id_format<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<(u32, &'static str)> {
    const FORMATS: &[(&[&str], u32, &str)] = &[
        (&["controllerType", "controllerNumber", "scan"], 1000768, "Thermo nativeID format"),
        (&["function", "process", "scan"], 1000769, "Waters nativeID format"),
        (&["sample", "period", "cycle", "experiment"], 1000770, "WIFF nativeID format"),
        (&["index"], 1000774, "multiple peak list nativeID format"),
        (&["scan"], 1000776, "scan number only nativeID format"),
        (&["spectrum"], 1000777, "spectrum identifier nativeID format"),
        (&["scanId"], 1001508, "Agilent MassHunter nativeID format"),
        (&["frame", "scan"], 1002818, "Bruker TDF nativeID format"),
        (&["frame"], 1003283, "Bruker TSF nativeID format"),
    ];
    let format_of = |id: &str| {
        let mut keys = Vec::new();
        for pair in id.split_ascii_whitespace() {
            let (key, value) = pair.split_once('=')?;
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            keys.push(key);
        }
        FORMATS.iter().position(|(k, _, _)| *k == keys.as_slice())
    };
    let mut found = None;
    for id in ids {
        let f = format_of(id)?;
        if found.is_some_and(|g| g != f) {
            return None;
        }
        found = Some(f);
    }
    found.map(|f| (FORMATS[f].1, FORMATS[f].2))
}

/// A mzML user parameter on the enclosing activation carries an isolation-window term through
/// mzdata, whose IsolationWindow type has no parameter list.
pub const MOBILITY_WINDOW_DERIVATION: &str = "ion mobility isolation window target derivation";
const PRECURSOR_WINDOW_PARAM: &str = "mzPeak precursor isolation window ";

pub fn precursor_mobility_accession(accession: &str) -> bool {
    matches!(accession, "MS:1004014" | "MS:1004015" | "MS:1004016")
}

/// The MS level an mzML source states for a precursor's spectrum: ProteoWizard writes it as a
/// `ms level` userParam in the precursor's isolation window (an integer, or a float without a
/// fraction), which mzdata keeps among the window's parameters. The archive writer stores it in
/// the precursor table's `ms_level` column (spectra.md:287-289), and the archive reader puts it
/// back there, so an mzML export writes it as ProteoWizard did.
pub fn stated_precursor_ms_level(window: &mzdata::spectrum::IsolationWindow) -> Option<u8> {
    window.params().iter().filter(|p| p.curie().is_none() && p.name == PRECURSOR_MS_LEVEL).find_map(|p| {
        let v = p.value.to_string().trim().parse::<f64>().ok()?;
        (v.fract() == 0.0 && (1.0..=255.0).contains(&v)).then_some(v as u8)
    })
}

/// The userParam name of [`stated_precursor_ms_level`].
pub const PRECURSOR_MS_LEVEL: &str = "ms level";

pub fn carry_precursor_window_param(literal: LiteralCvParam, value: mzdata::params::Value) -> mzdata::Param {
    mzdata::Param::builder()
        .name(format!("{PRECURSOR_WINDOW_PARAM}{}", literal.encode_name()))
        .value(value)
        .build()
}

pub(crate) fn restore_precursor_window_param(param: &mzdata::Param) -> Option<mzdata::Param> {
    let encoded = param.name.strip_prefix(PRECURSOR_WINDOW_PARAM)?;
    let literal = LiteralCvParam::decode_name(encoded)?;
    if param.curie().is_some() {
        return None;
    }
    if literal.accession.as_deref().is_some_and(precursor_mobility_accession) {
        let value = param.value.to_f64().ok()?;
        return value.is_finite().then(|| {
            mzdata::Param::builder().name(encoded).value(value).build()
        });
    }
    if literal.accession.is_none() && literal.name == MOBILITY_WINDOW_DERIVATION {
        return Some(mzdata::Param::builder().name(encoded).value(param.value.clone()).build());
    }
    None
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(from = "WireMetaParam", into = "WireMetaParam")]
pub struct MetaParam {
    pub name: Option<String>,
    pub accession: Option<CURIE>,
    pub value: serde_json::Value,
    pub unit: Option<CURIE>,
}

#[derive(Serialize, Deserialize)]
struct WireMetaParam {
    name: Option<String>,
    accession: Option<String>,
    #[serde(default)]
    value: serde_json::Value,
    unit: Option<String>,
}

impl From<WireMetaParam> for MetaParam {
    fn from(wire: WireMetaParam) -> Self {
        if LiteralCvParam::unsupported(wire.accession.as_deref(), wire.unit.as_deref()) {
            let literal = LiteralCvParam { name: wire.name.unwrap_or_default(), accession: wire.accession, unit: wire.unit };
            return Self { name: Some(literal.encode_name()), value: wire.value, ..Default::default() };
        }
        Self {
            name: wire.name,
            accession: wire.accession.and_then(|text| parse_curie(&text).ok()),
            value: wire.value,
            unit: wire.unit.and_then(|text| parse_curie(&text).ok()),
        }
    }
}

impl From<MetaParam> for WireMetaParam {
    fn from(param: MetaParam) -> Self {
        if let Some(literal) = param.name.as_deref().and_then(LiteralCvParam::decode_name) {
            let (name, accession) = match literal.accession.as_deref().and_then(obsolete_accession) {
                Some(Some((term, current))) => (current.to_string(), Some(curie_to_string(&term))),
                Some(None) => (literal.name, None),
                None => (literal.name, literal.accession),
            };
            return Self { name: Some(name), accession, value: param.value, unit: literal.unit };
        }
        // The current vocabulary name (param.md:14) at this one choke point of every metadata param;
        // an obsolete term as its replacement, or as a user parameter.
        let (accession, name) = match (param.accession, param.name) {
            (Some(curie), name) => match obsolete_term(&curie) {
                Some(Some((term, current))) => (Some(term), Some(current.to_string())),
                Some(None) => (None, name),
                None => (Some(curie), name.map(|name| current_cv_name(&curie, &name).map_or(name, |n| n.into_owned()))),
            },
            (None, name) => (None, name),
        };
        Self {
            name,
            accession: accession.as_ref().map(curie_to_string),
            value: param.value,
            unit: param.unit.as_ref().map(curie_to_string),
        }
    }
}

impl Eq for MetaParam {}

impl From<MetaParam> for mzdata::Param {
    fn from(value: MetaParam) -> Self {
        let mut this = Self::default();
        this.name = value.name.unwrap_or_default();
        this.unit = value
            .unit
            .map(|acc| Unit::from_curie(&(acc.into())))
            .unwrap_or_default();
        if let Some(curie) = value.accession {
            this.controlled_vocabulary = Some(curie.controlled_vocabulary);
            this.accession = Some(curie.accession);
        }
        this.value = match value.value {
            serde_json::Value::Null => mzdata::params::Value::Empty,
            serde_json::Value::Bool(v) => mzdata::params::Value::Boolean(v),
            serde_json::Value::Number(number) => {
                if number.is_f64() {
                    mzdata::params::Value::Float(number.as_f64().unwrap())
                } else if number.is_i64() {
                    mzdata::params::Value::Int(number.as_i64().unwrap())
                } else {
                    mzdata::params::Value::Int(number.as_u64().unwrap() as i64)
                }
            }
            serde_json::Value::String(v) => mzdata::params::Value::String(v),
            serde_json::Value::Array(_) => mzdata::params::Value::String(value.value.to_string()),
            serde_json::Value::Object(_) => mzdata::params::Value::String(value.value.to_string()),
        };
        this
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlledVocabularyEntry {
    pub id: String,
    pub full_name: String,
    pub uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl ControlledVocabularyEntry {
    pub fn new(
        id: impl ToString,
        full_name: impl ToString,
        uri: impl ToString,
        version: Option<impl ToString>,
    ) -> Self {
        Self {
            id: id.to_string(),
            full_name: full_name.to_string(),
            uri: uri.to_string(),
            version: version.map(|v| v.to_string()),
        }
    }
}

/// The `cv_list` entry for PSI-MS. DELIBERATE DEVIATION (not upstream, which pins a release by
/// hand): the version is the `data-version` of the vocabulary CURIEs resolve against — the copy
/// mzdata embeds, or the one a caller filled mzdata's singleton with first, the vocabulary in use
/// either way — read from it rather than typed here, so it cannot go stale on an mzdata bump:
/// archives declared 4.1.249 through 0.16.0 while mzdata 0.67.1 embeds 4.1.258 (review
/// 2026-09-30). The URI is that release's tagged GitHub raw file, which resolves for every release
/// (the versioned purl form, `obo/ms/<v>/ms.obo`, 404s). A vocabulary stating no `data-version` is
/// named by its `date` behind the unversioned purl, since `cv_list` requires a version.
///
/// The declared release is never older than [`MIN_PSI_MS_RELEASE`]: the Bruker grid terms
/// `MS:1004030/31` the writer emits are first in PSI-MS 4.2.10, past the 4.1.258 mzdata 0.67.1
/// embeds. PSI-MS obsoletes terms and never removes them (284 obsolete in 4.1.258 and in 4.2.18
/// alike), so every CURIE the embedded copy resolves also resolves in the newer release.
pub fn ms_cv_entry() -> ControlledVocabularyEntry {
    let v = mzdata::params::MSVocabulary::init_static().version();
    let version = v.version.as_deref().map(|e| newer_release(e, MIN_PSI_MS_RELEASE).to_string());
    let uri = match &version {
        Some(data_version) => format!("https://raw.githubusercontent.com/HUPO-PSI/psi-ms-CV/v{data_version}/psi-ms.obo"),
        None => "http://purl.obolibrary.org/obo/ms.obo".to_string(),
    };
    ControlledVocabularyEntry::new(
        "MS",
        "Proteomics Standards Initiative Mass Spectrometry Ontology",
        uri,
        version.or_else(|| v.last_updated()),
    )
}

/// The PSI-MS release `cv_list` declares at least: the one the grid term definitions
/// (`MS:1004030/31`, coefficient order included) were checked against.
pub const MIN_PSI_MS_RELEASE: &str = "4.2.18";

/// The later of two dotted numeric releases (`4.1.258` < `4.2.18`); a non-numeric part sorts low.
pub fn newer_release<'a>(a: &'a str, b: &'a str) -> &'a str {
    let key = |s: &str| s.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    if key(a) >= key(b) { a } else { b }
}

impl From<mzdata::params::ControlledVocabulary> for ControlledVocabularyEntry {
    fn from(value: mzdata::params::ControlledVocabulary) -> Self {
        match value {
            mzdata::params::ControlledVocabulary::MS => ms_cv_entry(),
            mzdata::params::ControlledVocabulary::UO => ControlledVocabularyEntry::new(
                "UO",
                "Units of measurement ontology",
                "http://purl.obolibrary.org/obo/uo/releases/2026-01-16/uo.obo",
                Some("2026-01-16"),
            ),
            mzdata::params::ControlledVocabulary::EFO => ControlledVocabularyEntry::new(
                "EFO",
                "Experimental Factor Ontology",
                "http://www.ebi.ac.uk/efo/releases/v3.90.0/efo.obo",
                Some("v3.90.0"),
            ),
            mzdata::params::ControlledVocabulary::OBI => ControlledVocabularyEntry::new(
                "OBI",
                "Ontology for Biomedical Investigations",
                "http://purl.obolibrary.org/obo/obi/2026-05-08/obi.obo",
                Some("2026-05-08"),
            ),
            mzdata::params::ControlledVocabulary::HANCESTRO => ControlledVocabularyEntry::new(
                "HANCESTRO",
                "Human Ancestry Ontology",
                "http://purl.obolibrary.org/obo/hancestro/releases/2025-10-14/hancestro.obo",
                Some("2025-10-14"),
            ),
            mzdata::params::ControlledVocabulary::BFO => ControlledVocabularyEntry::new(
                "BFO",
                "Basic Formal Ontology",
                "http://purl.obolibrary.org/obo/bfo/2019-08-26/bfo.obo",
                Some("2019-08-26"),
            ),
            mzdata::params::ControlledVocabulary::NCIT => ControlledVocabularyEntry::new(
                "NCIT",
                "NCI Thesaurus OBO Edition",
                "http://purl.obolibrary.org/obo/ncit/releases/2026-03-19/ncit.obo",
                Some("26.02d"),
            ),
            mzdata::params::ControlledVocabulary::BTO => ControlledVocabularyEntry::new(
                "BTO",
                "The BRENDA Tissue Ontology (BTO)",
                "http://purl.obolibrary.org/obo/bto/releases/2021-10-26/bto.owl",
                Some("2021-10-26"),
            ),
            mzdata::params::ControlledVocabulary::PRIDE => ControlledVocabularyEntry::new(
                "PRIDE",
                "Proteomics Identification Database Ontology",
                "http://purl.obolibrary.org/obo/pride/releases/2026-06-01/pride.obo",
                Some("2026-06-01"),
            ),
            // Pinned to the commit, not `master`: the file changed in 2022 while still calling
            // itself 1.1.0, so the branch URL names no fixed vocabulary (MS and UO are pinned to
            // releases). DELIBERATE DEVIATION, to be proposed upstream. Commit 2c28b05, 2022-04-12.
            mzdata::params::ControlledVocabulary::IMS => ControlledVocabularyEntry::new(
                "IMS",
                "Imaging Mass Spectrometry Ontology",
                "https://raw.githubusercontent.com/imzML/imzML/2c28b05ca297430303627d8c7d192cac1a2b1374/imagingMS.obo",
                Some("1.1.0"),
            ),
            // The converter represents its provisional MZP terms as `Unknown`-CV CURIEs (see
            // `is_mzp` / `cv/mzpeak.obo`), so an `Unknown` CV here means the converter-owned MZP CV.
            mzdata::params::ControlledVocabulary::Unknown => ControlledVocabularyEntry::new(
                MZP_CV_PREFIX,
                "mzPeak converter provisional controlled vocabulary",
                MZP_CV_URI,
                Some(MZP_CV_VERSION),
            ),
        }
    }
}

pub(crate) fn value_ref_to_serde_json_value(value: mzdata::params::ValueRef<'_>) -> serde_json::Value {
    match value {
        mzdata::params::ValueRef::String(x) => serde_json::Value::String(x.to_string()),
        // DELIBERATE DEVIATION: JSON has no NaN or infinity, and `from_f64(..).unwrap()` aborted the
        // conversion on any header value mzdata's trial parse reads as one — a userParam whose text
        // is `NaN` or `Inf`, a digest of digits with an exponent beyond f64 (`…e99999`). Such a
        // value is written as the string Rust prints for it (`NaN`, `inf`, `-inf`).
        mzdata::params::ValueRef::Float(x) => serde_json::Number::from_f64(x)
            .map(serde_json::Value::Number)
            .unwrap_or_else(|| serde_json::Value::String(x.to_string())),
        mzdata::params::ValueRef::Int(x) => {
            serde_json::Value::Number(serde_json::Number::from_i128(x as i128).unwrap())
        }
        mzdata::params::ValueRef::Buffer(bytes) => serde_json::json!(bytes.as_ref()),
        mzdata::params::ValueRef::Empty => serde_json::Value::Null,
        mzdata::params::ValueRef::Boolean(x) => serde_json::Value::Bool(x),
        mzdata::params::ValueRef::List(values) => serde_json::Value::Array(
            values.iter().map(|v| value_ref_to_serde_json_value(v.into())).collect(),
        ),
    }
}

impl From<&mzdata::Param> for MetaParam {
    fn from(value: &mzdata::Param) -> Self {
        let curie = value.curie().map(CURIE::from);
        let val = value_ref_to_serde_json_value(value.value());
        Self {
            name: Some(value.name.clone()),
            accession: curie,
            value: val,
            unit: value.unit.to_curie().map(CURIE::from),
        }
    }
}

impl From<mzdata::Param> for MetaParam {
    fn from(value: mzdata::Param) -> Self {
        let curie = value.curie().map(CURIE::from);
        let val = value_ref_to_serde_json_value(value.value());
        Self {
            name: Some(value.name),
            accession: curie,
            value: val,
            unit: value.unit.to_curie().map(CURIE::from),
        }
    }
}

/// Ensure a CV-param list carries a mandatory term, pushing it as a value-less flag if absent.
/// The mzPeak spec's CvMapping rules require terms that source mzML frequently omits: every
/// `data_processing` method needs a child of MS:1000452 "data transformation", and
/// `file_description.contents` needs a child of MS:1000524 "data file content" (both rules are
/// `use_term:false`, so the abstract parent itself does not satisfy them — a child does). Dedup by
/// exact accession so we never duplicate a term the source already supplied.
fn ensure_cv_term(params: &mut Vec<MetaParam>, accession: CURIE, name: &str) {
    if params.iter().any(|p| p.accession == Some(accession)) {
        return;
    }
    params.push(MetaParam {
        name: Some(name.to_string()),
        accession: Some(accession),
        value: serde_json::Value::Null,
        unit: None,
    });
}


/// An adaptation of [`mzdata::meta::SourceFile`]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SourceFile {
    pub id: String,
    pub location: String,
    pub name: String,
    pub parameters: Vec<MetaParam>,
}

impl From<&mzdata::meta::SourceFile> for SourceFile {
    fn from(value: &mzdata::meta::SourceFile) -> Self {
        let mut parameters: Vec<MetaParam> = value
            .params()
            .iter()
            .cloned()
            .map(MetaParam::from)
            .collect();
        if let Some(p) = value.file_format.as_ref() {
            parameters.push(p.clone().into())
        }
        if let Some(p) = value.id_format.as_ref() {
            parameters.push(p.clone().into())
        }
        Self {
            id: value.id.clone(),
            location: value.location.clone(),
            name: value.name.clone(),
            parameters,
        }
    }
}

impl From<SourceFile> for mzdata::meta::SourceFile {
    fn from(value: SourceFile) -> Self {
        let mut params = Vec::new();
        let mut id_format = None;
        let mut file_format = None;
        for param in value.parameters {
            if let Some(curie) = param.accession {
                if let Some(term) = mzdata::meta::NativeSpectrumIdentifierFormatTerm::from_accession(
                    curie.accession,
                ) {
                    id_format = Some(term.into());
                } else if let Some(term) =
                    mzdata::meta::MassSpectrometerFileFormatTerm::from_accession(curie.accession)
                {
                    file_format = Some(term.into());
                } else {
                    params.push(param.into());
                }
            } else {
                params.push(param.into());
            }
        }

        Self {
            name: value.name,
            location: value.location,
            id: value.id,
            file_format,
            id_format,
            params,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(from = "TargetRepr")]
pub struct Target {
    pub id: String,
    pub parameters: Vec<MetaParam>,
}

impl Target {
    pub fn new(id: String, parameters: Vec<MetaParam>) -> Self {
        Self { id, parameters }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, MetaParam> {
        self.parameters.iter()
    }
}

/// Archives written before the schema's target object stored each target as a bare parameter
/// list, and before `id` without one; keep reading both.
#[derive(Deserialize)]
#[serde(untagged)]
enum TargetRepr {
    Object {
        #[serde(default)]
        id: String,
        #[serde(default)]
        parameters: Vec<MetaParam>,
    },
    Legacy(Vec<MetaParam>),
}

impl From<TargetRepr> for Target {
    fn from(value: TargetRepr) -> Self {
        match value {
            TargetRepr::Object { id, parameters } => Self { id, parameters },
            TargetRepr::Legacy(parameters) => Self { id: String::new(), parameters },
        }
    }
}

/// An adaption of [`mzdata::meta::ScanSettings`]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(from = "ScanSettingsRepr")]
pub struct ScanSettings {
    /// A unique identifier
    pub id: String,
    /// List with the source files containing the acquisition settings. DELIBERATE DEVIATION (not
    /// upstream): written under the spec's `source_file_ids` (`scan_settings_list.md`, revision of
    /// 2026-11-29) where upstream writes the field name `source_file_refs`; the converter wrote
    /// Draft 6's `source_file_references` through 0.19.4. All three read, and the key is optional.
    #[serde(rename = "source_file_ids", default)]
    pub source_file_refs: Vec<String>,
    /// Target list (or 'inclusion list') configured prior to the run
    #[serde(default)]
    pub targets: Vec<Target>,
    /// The controlled vocabulary and user parameters of the settings
    pub parameters: Vec<MetaParam>,
}

#[derive(Deserialize)]
struct ScanSettingsRepr {
    id: String,
    #[serde(default)]
    source_file_ids: Vec<String>,
    #[serde(default)]
    source_file_references: Vec<String>,
    #[serde(default)]
    source_file_refs: Vec<String>,
    #[serde(default)]
    targets: Vec<Target>,
    parameters: Vec<MetaParam>,
}

impl From<ScanSettingsRepr> for ScanSettings {
    fn from(value: ScanSettingsRepr) -> Self {
        let mut source_file_refs = value.source_file_ids;
        for id in value.source_file_references.into_iter().chain(value.source_file_refs) {
            if !source_file_refs.contains(&id) {
                source_file_refs.push(id);
            }
        }
        Self { id: value.id, source_file_refs, targets: value.targets, parameters: value.parameters }
    }
}

impl From<&mzdata::meta::ScanSettings> for ScanSettings {
    fn from(value: &mzdata::meta::ScanSettings) -> Self {
        Self {
            id: value.id.clone(),
            source_file_refs: value.source_file_refs.clone(),
            targets: value
                .targets
                .iter().enumerate()
                .map(|(i, v)| Target::new(i.to_string(), v.iter().map(MetaParam::from).collect()))
                .collect(),
            parameters: value.params.iter().map(MetaParam::from).collect(),
        }
    }
}

impl From<ScanSettings> for mzdata::meta::ScanSettings {
    fn from(value: ScanSettings) -> Self {
        mzdata::meta::ScanSettings::new(
            value.id,
            value
                .parameters
                .into_iter()
                .map(mzdata::Param::from)
                .collect(),
            value.source_file_refs,
            value
                .targets
                .into_iter()
                .map(|v| v.parameters.into_iter().map(mzdata::Param::from).collect())
                .collect(),
        )
    }
}

/// Represents a contact person for a file
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Contact {
    /// The name of the contact person. This is equivalent to `MS:1000586|contact name` (http://purl.obolibrary.org/obo/MS_1000586)
    // #[serde(default)]
    // pub contact_name: Option<String>,
    #[serde(default)]
    pub parameters: Vec<MetaParam>,
}

impl Contact {
    pub fn new(parameters: Vec<MetaParam>) -> Self {
        Self { parameters }
    }

    pub fn name(&self) -> Option<&str> {
        const TARGET: Option<mzdata::params::CURIE> = Some(curie!(MS:1000586));
        self.parameters.iter().find(|v| v.accession == TARGET).and_then(|v| v.value.as_str())
    }
}

/// An adaptation of [`mzdata::meta::FileDescription`]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FileDescription {
    pub contents: Vec<MetaParam>,
    pub source_files: Vec<SourceFile>,
}

impl From<FileDescription> for mzdata::meta::FileDescription {
    fn from(value: FileDescription) -> Self {
        let params: Vec<mzdata::params::Param> =
            value.contents.into_iter().map(|p| p.into()).collect();
        let source_files = value.source_files.into_iter().map(|sf| sf.into()).collect();
        Self::new(params, source_files)
    }
}

impl From<&mzdata::meta::FileDescription> for FileDescription {
    fn from(value: &mzdata::meta::FileDescription) -> Self {
        let mut contents: Vec<MetaParam> = value
            .contents
            .iter()
            .cloned()
            .map(MetaParam::from)
            .collect();
        // CvMapping `filecontent_must` requires a CHILD of MS:1000524 "data file content"
        // (use_term:false → the abstract parent itself is not valid). MS:1000294 "mass spectrum"
        // is the safe generic child present in any MS file — injected ONLY when nothing more
        // specific is stated: the converter now records `MS1 spectrum` / `MSn spectrum` from what
        // it wrote (and the mzML lane inherits ProteoWizard's list), and the generic parent beside
        // its own children is noise, not information.
        const DATA_FILE_CONTENT_CHILDREN: &[u32] = &[
            1000294, 1000579, 1000580, 1000341, 1000343, 1000325, 1000326, 1000581, 1000582, 1000583,
            1000322, 1000789, 1000790, 1000804, 1000805, 1000806, 1000620, 1000235, 1000628, 1001472,
            1001473,
        ];
        let has_specific = contents.iter().any(|p| {
            p.accession
                .is_some_and(|a| a.controlled_vocabulary == mzdata::params::ControlledVocabulary::MS && DATA_FILE_CONTENT_CHILDREN.contains(&a.accession))
        });
        if !has_specific {
            ensure_cv_term(&mut contents, mzdata::curie!(MS:1000294), "mass spectrum");
        }
        let source_files = value.source_files.iter().map(SourceFile::from).collect();
        Self {
            contents,
            source_files,
        }
    }
}

const SOFTWARE_ROOT: CURIE = mzdata::curie!(MS:1000531);
const CUSTOM_SOFTWARE: CURIE = mzdata::curie!(MS:1000799);

#[derive(PartialEq, Eq)]
enum SoftwareAccession {
    Software,
    Other,
    Unknown,
}

fn classify_software_accession(accession: CURIE) -> SoftwareAccession {
    use mzdata::params::{ControlledVocabulary, MSVocabulary};

    if accession.controlled_vocabulary != ControlledVocabulary::MS {
        return SoftwareAccession::Unknown;
    }
    // Software descendant changes between mzdata's embedded PSI-MS 4.1.258 and the
    // writer's pinned minimum PSI-MS 4.2.18. These are accession changes, not name guesses.
    match accession.accession {
        1003871 | 1004032..=1004039 | 1004053 => return SoftwareAccession::Software,
        1000760 | 1000762 | 1000763 | 1000765 => return SoftwareAccession::Other,
        _ => {}
    }
    MSVocabulary::init_static();
    if MSVocabulary::is_child_of(accession, SOFTWARE_ROOT) {
        SoftwareAccession::Software
    } else if MSVocabulary::get(accession).is_some() {
        SoftwareAccession::Other
    } else {
        SoftwareAccession::Unknown
    }
}

fn custom_software_parameter(stated_name: Option<&str>) -> MetaParam {
    MetaParam {
        accession: Some(CUSTOM_SOFTWARE),
        name: Some("custom unreleased software tool".into()),
        value: stated_name.map(serde_json::Value::from).unwrap_or_default(),
        unit: None,
    }
}

fn stated_software_name<'a>(parameters: impl Iterator<Item = (Option<&'a str>, &'a serde_json::Value)>) -> Option<&'a str> {
    let parameters: Vec<_> = parameters.collect();
    let names = parameters.iter().filter_map(|(name, value)| {
        name.filter(|name| name.eq_ignore_ascii_case("software name"))
            .and_then(|_| value.as_str())
            .filter(|value| !value.trim().is_empty())
    });
    let distinct = names.collect::<std::collections::HashSet<_>>();
    if distinct.len() == 1 {
        distinct.into_iter().next()
    } else if let [(Some(name), value)] = parameters.as_slice() {
        // A lone valueless user parameter can name a tool directly. An arbitrary field
        // carrying a value (e.g. "command line") doesn't identify the software.
        (value.is_null() && !name.trim().is_empty()
            && !name.eq_ignore_ascii_case("software identity not stated")).then_some(*name)
    } else {
        None
    }
}

/// Bring retained legacy software records into the single-name rule using source evidence.
/// An unknown accession in a newer PSI-MS release may be a valid name. Preserve it and
/// report that local validation could not establish the ancestry.
pub fn normalize_legacy_software(metadata: &mut serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    use serde_json::Value;
    let future_ms = metadata.get("cv_list").and_then(Value::as_array).into_iter().flatten()
        .find(|entry| entry["id"] == "MS").and_then(|entry| entry["version"].as_str())
        .is_some_and(|version| version != MIN_PSI_MS_RELEASE && newer_release(version, MIN_PSI_MS_RELEASE) == version);
    let Some(software) = metadata.get_mut("software_list") else { return Ok(()) };
    let software = software.as_array_mut().ok_or("software_list must be an array")?;
    for entry in software {
        let id = entry["id"].as_str().unwrap_or("<missing id>").to_owned();
        let params = entry["parameters"].as_array_mut()
            .ok_or_else(|| format!("software {id:?} has no parameter list"))?;
        let mut recognized = 0;
        let mut uncertain_future_ms = false;
        for accession in params.iter().filter_map(|p| p["accession"].as_str()) {
            match parse_curie(accession).map(classify_software_accession).unwrap_or(SoftwareAccession::Unknown) {
                SoftwareAccession::Software => recognized += 1,
                SoftwareAccession::Unknown if future_ms && accession.starts_with("MS:") => uncertain_future_ms = true,
                _ => {}
            }
        }
        if recognized > 1 {
            return Err(format!("software {id:?} has {recognized} recognized PSI-MS software name terms; expected one"));
        }
        if recognized == 1 {
            continue;
        }
        if uncertain_future_ms {
            log::warn!("software {id:?} uses an unrecognized accession in a newer PSI-MS release; name ancestry not verified");
            continue;
        }
        let name = stated_software_name(params.iter().filter(|p| p["accession"].is_null())
            .map(|p| (p["name"].as_str(), &p["value"])))
            .ok_or_else(|| format!("software {id:?} has no recognized PSI-MS software name term or unambiguous stated user name"))?;
        params.push(serde_json::to_value(custom_software_parameter(Some(name))).map_err(|e| e.to_string())?);
    }
    Ok(())
}

/// An adaptation of [`mzdata::meta::Software`]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Software {
    /// A unique identifier for the software within processing metadata
    pub id: String,
    /// A string denoting a particular software version, but does no guarantee is given for its format
    pub version: String,
    /// Any associated vocabulary terms, including actual software name and type
    pub parameters: Vec<MetaParam>,
}

impl From<Software> for mzdata::meta::Software {
    fn from(value: Software) -> Self {
        Self::new(
            value.id,
            value.version,
            value.parameters.into_iter().map(|p| p.into()).collect(),
        )
    }
}

impl From<&mzdata::meta::Software> for Software {
    fn from(value: &mzdata::meta::Software) -> Self {
        let mut parameters: Vec<MetaParam> =
            value.iter_params().cloned().map(MetaParam::from).collect();
        // Name choice uses accession, not its display name. A recognized, unrelated CV
        // parameter must not hide an independently stated custom tool name.
        let mut typed = false;
        let mut uncertain = false;
        for param in &parameters {
            if let Some(accession) = param.accession {
                match classify_software_accession(accession) {
                    SoftwareAccession::Software => typed = true,
                    SoftwareAccession::Unknown => uncertain = true,
                    SoftwareAccession::Other => {}
                }
            } else if param.name.as_deref().is_some_and(|name| LiteralCvParam::decode_name(name).is_some()) {
                uncertain = true;
            }
        }
        if !typed && !uncertain {
            let name = stated_software_name(parameters.iter().filter(|p| p.accession.is_none())
                .map(|p| (p.name.as_deref(), &p.value)));
            if name.is_some() || parameters.iter().all(|p| p.accession.is_none()) {
                parameters.push(custom_software_parameter(name));
            }
        }
        // software.md: custom software carries its name as the value of MS:1000799. Inputs often
        // state the term bare (imzML "TMC", "imzMLConverter"); the software's id is then its name.
        for param in parameters.iter_mut().filter(|p| p.accession == Some(CUSTOM_SOFTWARE)) {
            if (param.value.is_null() || param.value.as_str().is_some_and(|v| v.trim().is_empty())) && !value.id.trim().is_empty() {
                param.value = serde_json::Value::from(value.id.clone());
            }
        }
        Self {
            id: value.id.clone(),
            version: value.version.clone(),
            parameters,
        }
    }
}

/// An adaptation of [`mzdata::meta::ProcessingMethod`]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ProcessingMethod {
    pub order: i8,
    #[serde(alias = "software_reference")]
    pub software_id: String,
    pub parameters: Vec<MetaParam>,
}

impl From<ProcessingMethod> for mzdata::meta::ProcessingMethod {
    fn from(value: ProcessingMethod) -> Self {
        Self {
            order: value.order,
            software_reference: value.software_id,
            params: value.parameters.into_iter().map(|p| p.into()).collect(),
        }
    }
}

impl From<&mzdata::meta::ProcessingMethod> for ProcessingMethod {
    fn from(value: &mzdata::meta::ProcessingMethod) -> Self {
        Self {
            order: value.order,
            software_id: value.software_reference.clone(),
            parameters: value.iter_params().cloned().map(MetaParam::from).collect(),
        }
    }
}

/// An adaptation of [`mzdata::meta::DataProcessing`]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DataProcessing {
    pub id: String,
    pub methods: Vec<ProcessingMethod>,
}

impl From<DataProcessing> for mzdata::meta::DataProcessing {
    fn from(value: DataProcessing) -> Self {
        Self {
            id: value.id,
            methods: value.methods.into_iter().map(|p| p.into()).collect(),
        }
    }
}

impl From<&mzdata::meta::DataProcessing> for DataProcessing {
    fn from(value: &mzdata::meta::DataProcessing) -> Self {
        Self {
            id: value.id.clone(),
            methods: value.methods.iter().map(|v| v.into()).collect(),
        }
    }
}

/// An adaptation of [`mzdata::meta::ComponentType`]
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentType {
    /// A mass analyzer
    Analyzer,
    /// A source for ions
    IonSource,
    /// An abundance measuring device
    Detector,
    #[default]
    Unknown,
}

/// An adaptation of [`mzdata::meta::Component`]
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Component {
    /// The kind of component this describes
    pub component_type: ComponentType,
    /// The order in the sequence of components that the analytes interact with
    pub order: u8,
    pub parameters: Vec<MetaParam>,
}

impl From<Component> for mzdata::meta::Component {
    fn from(value: Component) -> Self {
        Self {
            component_type: match value.component_type {
                ComponentType::Analyzer => mzdata::meta::ComponentType::Analyzer,
                ComponentType::IonSource => mzdata::meta::ComponentType::IonSource,
                ComponentType::Detector => mzdata::meta::ComponentType::Detector,
                ComponentType::Unknown => mzdata::meta::ComponentType::Unknown,
            },
            order: value.order,
            params: value
                .parameters
                .into_iter()
                .map(mzdata::Param::from)
                .collect(),
        }
    }
}

impl From<&mzdata::meta::Component> for Component {
    fn from(value: &mzdata::meta::Component) -> Self {
        let component_type = match value.component_type {
            mzdata::meta::ComponentType::Analyzer => ComponentType::Analyzer,
            mzdata::meta::ComponentType::IonSource => ComponentType::IonSource,
            mzdata::meta::ComponentType::Detector => ComponentType::Detector,
            mzdata::meta::ComponentType::Unknown => ComponentType::Unknown,
        };
        let parameters = value.iter_params().cloned().map(MetaParam::from).collect();
        Self { component_type, order: value.order, parameters }
    }
}

/// Carries an instrument's scan settings link through mzdata, which has no field for it.
pub const INSTRUMENT_SCAN_SETTINGS_REF: &str = "mzPeak instrument scan settings reference";

/// An adaptation of [`mzdata::meta::InstrumentConfiguration`]
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstrumentConfiguration {
    /// The set of components involved
    pub components: Vec<Component>,
    /// A set of parameters that describe the instrument such as the model name or serial number
    pub parameters: Vec<MetaParam>,
    /// A reference to the data acquisition software involved in processing this configuration
    #[serde(alias = "software_reference")]
    pub software_id: String,
    /// A unique identifier translated to an ordinal identifying this configuration
    pub id: u32,
    /// A reference to the scan settings that governed this configuration, if any.
    #[serde(default, alias = "scan_settings_reference", skip_serializing_if = "Option::is_none")]
    pub scan_settings_id: Option<String>,
}

impl From<InstrumentConfiguration> for mzdata::meta::InstrumentConfiguration {
    fn from(value: InstrumentConfiguration) -> Self {
        let mut params: Vec<mzdata::Param> = value.parameters.into_iter().map(Into::into).collect();
        if let Some(reference) = value.scan_settings_id {
            params.push(mzdata::Param::builder().name(INSTRUMENT_SCAN_SETTINGS_REF).value(reference).build());
        }
        Self {
            components: value.components.into_iter().map(|v| v.into()).collect(),
            params,
            software_reference: value.software_id,
            id: value.id,
        }
    }
}

impl From<&mzdata::meta::InstrumentConfiguration> for InstrumentConfiguration {
    fn from(value: &mzdata::meta::InstrumentConfiguration) -> Self {
        let mut scan_settings_id = None;
        let parameters: Vec<MetaParam> = value.iter_params().filter_map(|p| {
            if p.name == INSTRUMENT_SCAN_SETTINGS_REF && p.curie().is_none() {
                if let mzdata::params::Value::String(id) = &p.value {
                    scan_settings_id = Some(id.clone());
                    return None;
                }
            }
            Some(MetaParam::from(p))
        }).collect();
        Self {
            components: value.components.iter().map(Component::from).collect(),
            parameters,
            software_id: value.software_reference.clone(),
            id: value.id,
            scan_settings_id,
        }
    }
}

/// An adaptation of [`mzdata::meta::Sample`]
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub id: String,
    pub name: Option<String>,
    pub parameters: Vec<MetaParam>,
}

impl From<Sample> for mzdata::meta::Sample {
    fn from(value: Sample) -> Self {
        Self {
            params: value.parameters.into_iter().map(|v| v.into()).collect(),
            name: value.name,
            id: value.id,
        }
    }
}

impl From<&mzdata::meta::Sample> for Sample {
    fn from(value: &mzdata::meta::Sample) -> Self {
        Self {
            parameters: value.iter_params().cloned().map(MetaParam::from).collect(),
            name: value.name.clone(),
            id: value.id.clone(),
        }
    }
}

/// Metadata describing the experiment that does not belong in any other section
/// that covers some default options.
#[derive(Debug, Default, PartialEq, Eq, Clone, serde::Serialize, serde::Deserialize)]
pub struct MassSpectrometryRun {
    /// A unique identifier for the entire MS run.
    pub id: Option<String>,
    /// The default [`DataProcessing`](crate::DataProcessing) identifier to use, if any, for entities that do not
    /// list their own method.
    pub default_data_processing_id: Option<String>,
    /// The default [`InstrumentConfiguration`](crate::InstrumentConfiguration) identifier to use, if any, for entities that do
    /// not list their own configuration.
    #[serde(alias = "default_instrument_id")]
    pub default_instrument_configuration_id: Option<u32>,
    /// The default [`SourceFile`](crate::SourceFile) identifier that entries come from, for entities that do not list their own
    /// source.
    pub default_source_file_id: Option<String>,
    /// The date and time acquisition began.
    pub start_time: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub parameters: Vec<MetaParam>,
}

impl MassSpectrometryRun {
    pub fn new(
        id: Option<String>,
        default_data_processing_id: Option<String>,
        default_instrument_configuration_id: Option<u32>,
        default_source_file_id: Option<String>,
        start_time: Option<DateTime<FixedOffset>>,
        parameters: Vec<MetaParam>,
    ) -> Self {
        Self {
            id,
            default_data_processing_id,
            default_instrument_configuration_id,
            default_source_file_id,
            start_time,
            parameters,
        }
    }
}

impl From<MassSpectrometryRun> for mzdata::meta::MassSpectrometryRun {
    fn from(value: MassSpectrometryRun) -> Self {
        Self::new_with_parameters(
            value.id,
            value.default_data_processing_id,
            value.default_instrument_configuration_id,
            value.default_source_file_id,
            value.start_time,
            value.parameters.into_iter().map(Into::into).collect(),
        )
    }
}

impl From<&mzdata::meta::MassSpectrometryRun> for MassSpectrometryRun {
    fn from(value: &mzdata::meta::MassSpectrometryRun) -> Self {
        Self::new(
            value.id.clone(),
            value.default_data_processing_id.clone(),
            value.default_instrument_id.clone(),
            value.default_source_file_id.clone(),
            value.start_time.clone(),
            value.params.iter().map(MetaParam::from).collect(),
        )
    }
}

/// A variadic data type meant to store a value that is either a path to a Parquet column
/// which holds the value for this entity that varies over rows, a constant [`CURIE`] or
/// no value stored, the equivalent of [`Option::None`].
///
/// Used primarily for denoting how to resolve the storage of [`Unit`] for a column.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathOrCURIE {
    /// The column path denoting where each row's [`CURIE`] for this entity lives
    Path(Vec<String>),
    /// A constant [`CURIE`] that applies to all rows
    CURIE(CURIE),
    /// No value is stored, as in [`Option::None`].
    #[default]
    None,
}

impl PathOrCURIE {
    /// The value is not [`Self::None`]
    pub fn is_defined(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// A [`Unit`] translates to just storing the CURIE for that unit.
impl From<Unit> for PathOrCURIE {
    fn from(value: Unit) -> Self {
        value.to_curie().map(|val| CURIE::from(val)).into()
    }
}

impl From<Option<CURIE>> for PathOrCURIE {
    fn from(value: Option<CURIE>) -> Self {
        match value {
            Some(v) => v.into(),
            None => Self::None,
        }
    }
}

impl From<Option<Vec<String>>> for PathOrCURIE {
    fn from(value: Option<Vec<String>>) -> Self {
        match value {
            Some(v) => v.into(),
            None => Self::None,
        }
    }
}

impl From<CURIE> for PathOrCURIE {
    fn from(v: CURIE) -> Self {
        Self::CURIE(v)
    }
}

impl From<Vec<String>> for PathOrCURIE {
    fn from(v: Vec<String>) -> Self {
        Self::Path(v)
    }
}

pub(crate) fn dot_path_ser<S>(path: &[String], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(path.join(".").as_str())
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum DotPath {
    Path(String),
    PathSegments(Vec<String>),
}

pub(crate) fn dot_path_de<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let res = DotPath::deserialize(deserializer)?;
    match res {
        DotPath::Path(v) => Ok(v.split('.').map(|v| v.to_string()).collect()),
        DotPath::PathSegments(items) => Ok(items),
    }
}

pub(crate) fn translate_parquet_statistics(
    column_index: usize,
    meta: &ParquetMetaData,
) -> (Option<ArrayRef>, Option<ArrayRef>) {
    let mut min_builder: Option<Box<dyn ArrayBuilder>> = None;
    let mut max_builder: Option<Box<dyn ArrayBuilder>> = None;
    for rg in meta.row_groups() {
        let col_meta = rg.column(column_index);
        if let Some(stats) = col_meta.statistics() {
            match stats {
                parquet::file::statistics::Statistics::Boolean(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(BooleanBuilder::new()));
                        max_builder = Some(Box::new(BooleanBuilder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<BooleanBuilder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt().copied());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<BooleanBuilder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt().copied());
                }
                parquet::file::statistics::Statistics::Int32(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(Int32Builder::new()));
                        max_builder = Some(Box::new(Int32Builder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Int32Builder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt().copied());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Int32Builder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt().copied());
                }
                parquet::file::statistics::Statistics::Int64(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(Int64Builder::new()));
                        max_builder = Some(Box::new(Int64Builder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Int64Builder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt().copied());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Int64Builder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt().copied());
                }
                parquet::file::statistics::Statistics::Int96(_value_statistics) => todo!(),
                parquet::file::statistics::Statistics::Float(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(Float32Builder::new()));
                        max_builder = Some(Box::new(Float32Builder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Float32Builder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt().copied());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Float32Builder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt().copied());
                }
                parquet::file::statistics::Statistics::Double(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(Float64Builder::new()));
                        max_builder = Some(Box::new(Float64Builder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Float64Builder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt().copied());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<Float64Builder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt().copied());
                }
                parquet::file::statistics::Statistics::ByteArray(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(BinaryBuilder::new()));
                        max_builder = Some(Box::new(BinaryBuilder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<BinaryBuilder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<BinaryBuilder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt());
                }
                parquet::file::statistics::Statistics::FixedLenByteArray(value_statistics) => {
                    if min_builder.is_none() {
                        min_builder = Some(Box::new(BinaryBuilder::new()));
                        max_builder = Some(Box::new(BinaryBuilder::new()));
                    }
                    min_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<BinaryBuilder>()
                        .unwrap()
                        .append_option(value_statistics.min_opt());
                    max_builder
                        .as_mut()
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<BinaryBuilder>()
                        .unwrap()
                        .append_option(value_statistics.max_opt());
                }
            }
        }
    }
    (
        min_builder.map(|mut v| v.finish()),
        max_builder.map(|mut v| v.finish()),
    )
}

/// VENDORED PATCH (Draft 6 param.md:14): a column mapping is written under the current name of its
/// accession ([`current_cv_name`]), as every metadata parameter is; the names are typed in the writer
/// and taken from input parameters, and through 0.19.4 two of them were a release behind the
/// `cv_list` (`MS:1000042` "intensity", `MS:1003821` without "parameters"). Reading keeps the name
/// as written.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "CurrentlyNamedColumn")]
pub struct MetadataColumn {
    /// A human-readable name for the parameter
    pub name: String,
    /// The path to the column in the Parquet file
    #[serde(serialize_with = "dot_path_ser", deserialize_with = "dot_path_de")]
    pub path: Vec<String>,
    /// The CURIE for the term this column refers to, if any
    #[serde(
        serialize_with = "opt_curie_serialize",
        deserialize_with = "opt_curie_deserialize",
        default
    )]
    pub accession: Option<CURIE>,
    /// The CURIE for the unit of this column, the path to another column that holds it, or None
    #[serde(
        serialize_with = "path_or_curie_serialize",
        deserialize_with = "path_or_curie_deserialize",
        default
    )]
    pub unit: PathOrCURIE,

    // mzPeak.NET emitted null for mappings without a term marker.
    #[serde(
        default,
        deserialize_with = "optional_term_marker",
        skip_serializing_if = "core::ops::Not::not"
    )]
    pub term_marker: bool,
}


fn optional_term_marker<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or_default())
}

/// [`MetadataColumn`] as written: the same fields, the name the vocabulary's current one.
#[derive(Serialize)]
struct CurrentlyNamedColumn {
    name: String,
    #[serde(serialize_with = "dot_path_ser")]
    path: Vec<String>,
    #[serde(serialize_with = "opt_curie_serialize")]
    accession: Option<CURIE>,
    #[serde(serialize_with = "path_or_curie_serialize")]
    unit: PathOrCURIE,
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    term_marker: bool,
}

impl From<MetadataColumn> for CurrentlyNamedColumn {
    fn from(c: MetadataColumn) -> Self {
        let name = match c.accession.as_ref().and_then(|a| current_cv_name(a, &c.name)) {
            Some(current) => current.into_owned(),
            None => c.name,
        };
        Self { name, path: c.path, accession: c.accession, unit: c.unit, term_marker: c.term_marker }
    }
}

impl MetadataColumn {
    pub fn new(name: String, path: Vec<String>, accession: Option<CURIE>) -> Self {
        Self::create(name, path, accession)
    }

    pub fn named(name: impl Into<String>, unit: impl Into<PathOrCURIE>) -> Self {
        let this = Self::new(name.into(), vec![], None);
        this.with_unit(unit.into())
    }

    pub const fn create(name: String, path: Vec<String>, accession: Option<CURIE>) -> Self {
        Self {
            name,
            path,
            accession,
            unit: PathOrCURIE::None,
            term_marker: false,
        }
    }

    pub const fn with_term_marker(mut self, value: bool) -> Self {
        self.term_marker = value;
        self
    }

    /// Specify the unit definition
    pub fn with_unit(mut self, value: impl Into<PathOrCURIE>) -> Self {
        self.unit = value.into();
        self
    }

    /// Get the last element in the path
    pub fn leaf(&self) -> Option<&str> {
        self.path.last().map(|s| s.as_str())
    }

    /// Get a "."-joined path as a string
    pub fn path_string(&self) -> String {
        self.path.join(".")
    }

    /// Create a [`ProjectionMask`] for the mapped column, plus `num_indices` index columns
    /// in the beginning of the schema.
    pub fn as_projection_mask<T>(
        &self,
        builder: &ArrowReaderBuilder<T>,
        num_indices: usize,
    ) -> ProjectionMask {
        let schema = builder.parquet_schema().clone();
        let mut cols = Vec::with_capacity(num_indices + 1);
        for i in 0..=num_indices {
            let path = schema.column(i).path().string();
            cols.push(path);
        }
        cols.push(self.path_string());
        ProjectionMask::columns(&schema, cols.iter().map(|s| s.as_str()))
    }

    /// Retrieve Parquet metadata min and max statistics from an [`ArrowReaderBuilder`]
    pub fn parquet_statistics<T>(
        &self,
        builder: &ArrowReaderBuilder<T>,
    ) -> (Option<ArrayRef>, Option<ArrayRef>) {
        let meta = builder.metadata();
        let schema = builder.parquet_schema();
        if let Some((i, _col)) = schema
            .columns()
            .iter()
            .enumerate()
            .find(|(_, v)| v.path().parts() == self.path.as_slice())
        {
            return translate_parquet_statistics(i, meta);
        } else if let Some((i, _col)) = schema.columns().iter().enumerate().find(|(_, v)| {
            let path = v.path();
            let tokens = path.parts();
            tokens.starts_with(&self.path[..self.path.len() - 1])
                && tokens.last().map(|s| s.as_str()) == self.leaf()
        }) {
            return translate_parquet_statistics(i, meta);
        } else {
            (None, None)
        }
    }
}

/// A thin wrapper around `Vec<MetadataColumn>` with added functionality
///
/// Implements [`Deref`] for immutable operations on the underlying data,
/// but uses [`AsMut`] for mutable ones.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MetadataColumnCollection(Vec<MetadataColumn>);

impl MetadataColumnCollection {
    /// Find a column by it's [`CURIE`].
    ///
    /// This is short-hand for [`Iterator::find`]:
    /// ```no_test
    /// self.iter().find(|c| c.accession == Some(curie))
    /// ```
    pub fn find(&self, curie: CURIE) -> Option<&MetadataColumn> {
        self.0.iter().find(|c| c.accession == Some(curie))
    }

    /// See [`Vec::push`]
    pub fn push(&mut self, value: MetadataColumn) {
        self.0.push(value)
    }

    /// Create a [`ProjectionMask`] for the columns mapped by the elements of this collection, plus `num_indices` index columns
    /// in the beginning of the schema.
    ///
    /// # Warning
    /// The order of columns in the resulting [`RecordBatch`](arrow::array::RecordBatch) will match the order
    /// of the columns in the Parquet file's schema, *not* the order of the columns in this collection.
    pub fn as_projection_mask<T>(
        &self,
        builder: &ArrowReaderBuilder<T>,
        num_indices: usize,
    ) -> ProjectionMask {
        let schema = builder.parquet_schema().clone();
        let mut cols = Vec::with_capacity(num_indices + self.len());
        for i in 0..=num_indices {
            let path = schema.column(i).path().string();
            cols.push(path);
        }
        for c in self.iter() {
            cols.push(c.path_string());
        }
        ProjectionMask::columns(&schema, cols.iter().map(|s| s.as_str()))
    }
}

impl IntoIterator for MetadataColumnCollection {
    type Item = MetadataColumn;

    type IntoIter = vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a MetadataColumnCollection {
    type Item = &'a MetadataColumn;

    type IntoIter = core::slice::Iter<'a, MetadataColumn>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl From<Vec<MetadataColumn>> for MetadataColumnCollection {
    fn from(value: Vec<MetadataColumn>) -> Self {
        Self(value)
    }
}

impl Deref for MetadataColumnCollection {
    type Target = [MetadataColumn];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsMut<Vec<MetadataColumn>> for MetadataColumnCollection {
    fn as_mut(&mut self) -> &mut Vec<MetadataColumn> {
        &mut self.0
    }
}

/// A hierarchical version of [`MetadataColumnCollection`] that handles nested columns
/// more effectively.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct MetadataMapping {
    columns: MetadataColumnCollection,
    path: Vec<String>,
    members: HashMap<String, MetadataMapping>,
    column_map: Option<HashMap<String, usize>>,
}

struct MetadataTreeIter<'a> {
    current: Option<core::slice::Iter<'a, MetadataColumn>>,
    queue: VecDeque<&'a MetadataColumnCollection>,
}

impl<'a> ExactSizeIterator for MetadataTreeIter<'a> {
    fn len(&self) -> usize {
        let z = self.current.as_ref().map(|s| s.len()).unwrap_or_default();
        z + self.queue.iter().map(|v| v.len()).sum::<usize>()
    }
}

impl<'a> Iterator for MetadataTreeIter<'a> {
    type Item = &'a MetadataColumn;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.current.as_mut() {
                Some(it) => match it.next() {
                    Some(val) => return Some(val),
                    None => {
                        self.current = self.queue.pop_front().map(|v| v.iter());
                    }
                },
                None => return None,
            }
        }
    }
}

pub struct MetadataMappingIntoIter {
    current: Option<std::vec::IntoIter<MetadataColumn>>,
    queue: VecDeque<MetadataColumnCollection>,
}

impl Iterator for MetadataMappingIntoIter {
    type Item = MetadataColumn;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.current.as_mut() {
                Some(it) => match it.next() {
                    Some(val) => return Some(val),
                    None => {
                        self.current = self.queue.pop_front().map(|v| v.into_iter());
                    }
                },
                None => return None,
            }
        }
    }
}

impl ExactSizeIterator for MetadataMappingIntoIter {
    fn len(&self) -> usize {
        let z = self.current.as_ref().map(|s| s.len()).unwrap_or_default();
        z + self.queue.iter().map(|v| v.len()).sum::<usize>()
    }
}

impl MetadataMapping {
    pub fn new(
        columns: MetadataColumnCollection,
        path: Vec<String>,
        members: HashMap<String, MetadataMapping>,
    ) -> Self {
        Self {
            columns,
            path,
            members,
            column_map: None,
        }
    }

    fn collect_node<'a>(&'a self, queue: &mut VecDeque<&'a MetadataColumnCollection>) {
        queue.push_back(&self.columns);
        for node in self.members.values() {
            node.collect_node(queue);
        }
    }

    fn collect_node_owned(self, queue: &mut VecDeque<MetadataColumnCollection>) {
        queue.push_back(self.columns);
        for node in self.members.into_values() {
            node.collect_node_owned(queue);
        }
    }

    pub fn iter<'a>(&'a self) -> impl Iterator<Item = &'a MetadataColumn> + 'a {
        let mut queue = VecDeque::new();
        self.collect_node(&mut queue);
        let it = queue.pop_front().map(|v| v.iter());
        MetadataTreeIter { current: it, queue }
    }

    /// Rebuild the name lookup map for `columns` used by `traverse`
    pub fn rebuild_column_maps(&mut self) {
        self.column_map = Some(
            self.columns
                .iter()
                .enumerate()
                .map(|(i, v)| (v.path.last().unwrap().to_string(), i))
                .collect(),
        );
        for child in self.members.values_mut() {
            child.rebuild_column_maps();
        }
    }

    /// Traverse the tree from this node down the `path` to find `name`
    pub fn traverse<Q: Borrow<str>>(&self, path: &[Q], name: &str) -> Option<&MetadataColumn> {
        let mut node = self;
        for p in path {
            node = node.members.get(p.borrow())?;
        }
        match node.column_map.as_ref().and_then(|v| v.get(name).copied()) {
            Some(i) => self.columns.get(i),
            None => node.columns.iter().find(|v| v.path.last().unwrap() == name),
        }
    }

    /// The path to this node
    #[inline(always)]
    pub fn path(&self) -> &[String] {
        &self.path
    }

    /// Get access to the list of columns in this node
    #[inline(always)]
    pub fn columns(&self) -> &MetadataColumnCollection {
        &self.columns
    }

    pub fn find(&self, curie: CURIE) -> Option<&MetadataColumn> {
        self.columns.find(curie)
    }

    /// Get access to the child node map
    #[inline(always)]
    pub fn members(&self) -> &HashMap<String, MetadataMapping> {
        &self.members
    }

    /// Get a child node by name
    #[inline(always)]
    pub fn member(&self, key: &str) -> Option<&MetadataMapping> {
        self.members.get(key)
    }
}

impl From<Vec<MetadataColumn>> for MetadataMapping {
    fn from(value: Vec<MetadataColumn>) -> Self {
        MetadataColumnCollection::from(value).into()
    }
}

impl From<MetadataColumnCollection> for MetadataMapping {
    fn from(value: MetadataColumnCollection) -> Self {
        let mut by_prefix: HashMap<Vec<String>, Vec<MetadataColumn>> =
            HashMap::with_capacity(value.len());

        for col in value {
            let n = col.path.len();
            // This is a top-level leaf node
            if n == 1 {
                by_prefix.entry(Vec::new()).or_default().push(col);
            } else {
                // Otherwise this is a child's leaf node (no internal nodes exist)
                let prefix: Vec<String> = col.path[..n - 1].iter().map(|s| s.to_string()).collect();
                by_prefix.entry(prefix).or_default().push(col);
            }
        }

        // Re-order the paths in ascending order
        let mut by_prefix: Vec<(_, _)> = by_prefix.into_iter().collect();
        by_prefix.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));

        let mut root = MetadataMapping::default();
        for (prefix, cols) in by_prefix {
            if prefix.is_empty() {
                root.columns.as_mut().extend(cols);
            } else {
                // Walk down the path, and create nodes along the way
                let n = prefix.len();
                let mut node = &mut root;
                for i in 0..n {
                    node = node.members.entry(prefix[i].clone()).or_insert_with(|| {
                        MetadataMapping::new(
                            Default::default(),
                            // Initialize the prefix of the intermediate or leaf nodes
                            prefix[0..=i].iter().cloned().collect(),
                            Default::default(),
                        )
                    });
                }
                // When we've reached the end of the path, set the leaf node's columns
                *node.columns.as_mut() = cols.into();
            }
        }
        root.rebuild_column_maps();
        root
    }
}

impl IntoIterator for MetadataMapping {
    type Item = MetadataColumn;

    type IntoIter = MetadataMappingIntoIter;

    fn into_iter(self) -> Self::IntoIter {
        let mut queue = VecDeque::new();
        self.collect_node_owned(&mut queue);
        let current = queue.pop_front().map(|v| v.into_iter());
        MetadataMappingIntoIter { current, queue }
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn null_legacy_term_marker_reads_as_absent() {
        let mut old = serde_json::json!({"name": "ms level", "path": "ms_level", "term_marker": null});
        let mapping: super::MetadataColumn = serde_json::from_value(old.clone()).unwrap();
        assert!(!mapping.term_marker);
        assert!(serde_json::to_value(&mapping)
            .unwrap()
            .get("term_marker")
            .is_none());
        old["term_marker"] = serde_json::json!(true);
        let mapping: super::MetadataColumn = serde_json::from_value(old).unwrap();
        assert_eq!(serde_json::to_value(&mapping).unwrap()["term_marker"], true);
    }

    use arrow::{
        array::AsArray,
        datatypes::{DataType, Float64Type},
    };

    use super::*;
    use std::io;

    #[test]
    fn test_metadata_col_serde() -> io::Result<()> {
        let cols = crate::spectrum::SpectrumEntry::metadata_columns();
        let text = serde_json::to_string(&cols)?;

        let dups: Vec<super::MetadataColumn> = serde_json::from_str(&text)?;

        assert_eq!(cols, dups);

        Ok(())
    }

    #[test]
    fn test_spectrum_schema_map() {
        let cols: Vec<MetadataColumn> = crate::spectrum::SpectrumEntry::metadata_columns()
            .into_iter()
            .map(|mut v| {
                v.path.remove(0);
                v
            })
            .collect();
        let n = cols.len();
        let mapping = MetadataMapping::from(cols);
        assert_eq!(mapping.columns.len(), n);
        assert_eq!(mapping.members.len(), 0);
        assert_eq!(mapping.path.len(), 0);

        let cols: Vec<MetadataColumn> = serde_json::from_str(r#"[{"name": "scan start time", "path": ["scan_start_time"], "index": 0, "accession": "MS:1000016", "unit": "UO:0000031"}, {"name": "preset scan configuration", "path": ["preset_scan_configuration"], "index": null, "accession": "MS:1000616", "unit": null}, {"name": "filter string", "path": ["filter_string"], "index": null, "accession": "MS:1000512", "unit": null}, {"name": "ion injection time", "path": ["ion_injection_time"], "index": 0, "accession": "MS:1000927", "unit": "UO:0000028"}, {"name": "scan window lower limit", "path": ["scan_windows", "scan_window_lower_limit"], "index": 0, "accession": "MS:1000501", "unit": "MS:1000040"}, {"name": "scan window upper limit", "path": ["scan_windows", "scan_window_upper_limit"], "index": 0, "accession": "MS:1000500", "unit": "MS:1000040"}]"#).unwrap();
        let n = cols.len();
        let mapping = MetadataMapping::from(cols);
        assert_eq!(mapping.columns.len(), 4);
        assert_eq!(mapping.members.len(), 1);
        let window_mapping = mapping.members.get("scan_windows").unwrap();
        assert_eq!(window_mapping.columns.len(), 2);
        assert_eq!(window_mapping.columns.len() + mapping.columns.len(), n);
        assert_eq!(window_mapping.path, vec!["scan_windows"]);
    }

    use crate::{archive::AnyArchiveReader, param::MetadataColumnCollection};

    #[test_log::test]
    #[rstest::rstest]
    fn test_archive_slice_projection() -> io::Result<()> {
        let archive = AnyArchiveReader::from_path("small.mzpeak".into())?;
        let builder = archive.spectrum_metadata_selected_ions()?;
        let target = MetadataColumn::new(
            "selected ion m/z".into(),
            vec!["selected_ion_mz".into()],
            Some(curie!(MS:1000744)),
        );

        let mask = target.as_projection_mask(&builder, 2);
        let reader = builder.with_projection(mask).with_batch_size(10).build()?;

        let mut k = 0;
        for batch in reader.flatten() {
            assert_eq!(batch.num_columns(), 4);
            k += batch.num_rows();
            for key in ["source_index", "precursor_index", "selected_ion_index"] {
                assert_eq!(batch.column_by_name(key).unwrap().data_type(), &DataType::UInt64);
            }
            assert_eq!(batch.column_by_name("selected_ion_mz").unwrap().data_type(), &DataType::Float64);
        }
        assert_eq!(k, 34);
        Ok(())
    }

    #[test_log::test]
    fn test_archive_statistics() -> io::Result<()> {
        let archive = AnyArchiveReader::from_path("small.mzpeak".into())?;
        let builder = archive.spectrum_metadata_selected_ions()?;
        let target = MetadataColumn::new(
            "selected ion m/z".into(),
            vec!["selected_ion_mz".into()],
            Some(curie!(MS:1000744)),
        );
        let (min, max) = target.parquet_statistics(&builder);
        assert!(min.is_some());
        assert!(max.is_some());

        let min = min.unwrap();
        let max = max.unwrap();
        assert_eq!(min.len(), 1);
        assert_eq!(max.len(), 1);
        let min_val = min
            .as_primitive::<Float64Type>()
            .iter()
            .min_by(|a, b| a.unwrap().total_cmp(&b.unwrap()))
            .unwrap()
            .unwrap();
        let max_val = max
            .as_primitive::<Float64Type>()
            .iter()
            .max_by(|a, b| a.unwrap().total_cmp(&b.unwrap()))
            .unwrap()
            .unwrap();
        let e = min_val - 558.749389648438;
        assert!(e.abs() < 1e-6, "{min_val} error {e} > 1e-6");
        let e = max_val - 882.535034179688;
        assert!(e.abs() < 1e-6, "{max_val} error {e} > 1e-6");
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    fn test_archive_slice_projection_multiple() -> io::Result<()> {
        let archive = AnyArchiveReader::from_path("small.mzpeak".into())?;
        let builder = archive.spectrum_metadata_selected_ions()?;

        let target1 = MetadataColumn::new(
            "selected ion m/z".into(),
            vec!["selected_ion_mz".into()],
            Some(curie!(MS:1000744)),
        );

        let target2 = MetadataColumn::new(
            "intensity".into(),
            vec!["peak_intensity".into()],
            Some(curie!(MS:1000042)),
        );

        let target = MetadataColumnCollection::from(vec![target2, target1]);

        let mask = target.as_projection_mask(&builder, 2);
        let reader = builder.with_projection(mask).with_batch_size(10).build()?;

        let mut k = 0;
        for batch in reader.flatten() {
            assert_eq!(batch.num_columns(), 5);
            k += batch.num_rows();
            for key in ["source_index", "precursor_index", "selected_ion_index"] {
                assert_eq!(batch.column_by_name(key).unwrap().data_type(), &DataType::UInt64);
            }
            assert_eq!(batch.column_by_name("selected_ion_mz").unwrap().data_type(), &DataType::Float64);
            assert_eq!(batch.column_by_name("peak_intensity").unwrap().data_type(), &DataType::Float32);
        }
        assert_eq!(k, 34);
        Ok(())
    }

    /// A converter-owned MZP term is an `Unknown`-CV CURIE; it must render as `MZP:<7 digits>` and
    /// parse back to the same CURIE (both spellings), and the `cv_list` helper must list the
    /// vocabulary exactly once.
    #[test]
    fn mzp_curie_round_trips_as_string() {
        let lower = CURIE::new(mzdata::params::ControlledVocabulary::Unknown, 1_000_006);
        assert!(is_mzp(&lower));
        assert_eq!(curie_to_string(&lower), "MZP:1000006");
        assert_eq!(parse_curie("MZP:1000006").unwrap(), lower);
        assert_eq!(parse_curie("MZP_1000006").unwrap(), lower);
        assert!(parse_curie("MZP:abc").is_err());
        // MetaParam carries the accession through its JSON form the same way.
        let mp = MetaParam {
            name: Some("isolation window inverse reduced ion mobility lower limit".into()),
            accession: Some(lower),
            value: serde_json::json!(1.25),
            unit: Some(curie!(MS:1002814)),
        };
        let json = serde_json::to_string(&mp).unwrap();
        assert!(json.contains("\"MZP:1000006\""), "{json}");
        let back: MetaParam = serde_json::from_str(&json).unwrap();
        assert_eq!(back.accession, Some(lower));
        // Standard CURIEs are untouched.
        assert_eq!(curie_to_string(&curie!(MS:1002815)), "MS:1002815");

        let mut cvs: Vec<ControlledVocabularyEntry> = vec![mzdata::params::ControlledVocabulary::MS.into()];
        ensure_mzp_cv_entry(&mut cvs);
        ensure_mzp_cv_entry(&mut cvs);
        assert_eq!(cvs.len(), 2);
        assert_eq!(cvs[1].id, "MZP");
        assert_eq!(cvs[1].version.as_deref(), Some(super::MZP_CV_VERSION));
        assert!(cvs[1].uri.ends_with("cv/mzpeak.obo"));
    }
}

/// Complete a mandatory CV category without inventing a specific instrument or action.
fn ensure_wire_category(
    entry: &mut serde_json::Value,
    category: CURIE,
    generic: CURIE,
    name: &str,
) -> bool {
    use mzdata::params::MSVocabulary;
    use serde_json::{Value, json};
    let Some(entry) = entry.as_object_mut() else { return false };
    let params = entry.entry("parameters").or_insert_with(|| json!([]));
    let Some(params) = params.as_array_mut() else { return false };
    MSVocabulary::init_static();
    let classified = params.iter().filter_map(|p| p.get("accession").and_then(Value::as_str))
        .filter_map(|a| parse_curie(a).ok()).any(|term| {
            term == generic || (term != category && MSVocabulary::is_child_of(term, category))
        });
    if !classified {
        params.push(json!({ "accession": curie_to_string(&generic), "name": name }));
    }
    !classified
}

/// A pre-Draft 6 run may have put a wall clock in its zoned start time field.
pub(crate) fn legacy_run_wall_clock(run: &serde_json::Value) -> Option<&str> {
    let clock = run.get("start_time")?.as_str()?;
    chrono::NaiveDateTime::parse_from_str(clock, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    Some(clock)
}

/// Normalize Draft 6 run metadata shared by archive conversions and rewrites.
pub fn normalize_wire_metadata(metadata: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::{Value, json};
    let legacy_clock = metadata.get("run").and_then(legacy_run_wall_clock).map(str::to_owned);
    if let Some(run) = metadata.get_mut("run").and_then(Value::as_object_mut) {
        if let Some(id) = run.remove("default_instrument_id") {
            run.entry("default_instrument_configuration_id").or_insert(id);
        }
        if legacy_clock.is_some() {
            run.insert("start_time".into(), Value::Null);
        }
    }
    if let Some(wall_clock) = legacy_clock {
        metadata.entry("acquisition_time").or_insert_with(|| json!({
            "wall_clock": wall_clock,
            "zone": "unstated",
            "source": "legacy mzPeak run.start_time",
        }));
    }

    // Older producers used a different reference key (upstream's `source_file_refs`, Draft 6's
    // `source_file_references`, written by the converter through 0.19.4) and represented each target
    // as a list. The spec's key since the 2026-11-29 revision is `source_file_ids`.
    for setting in metadata.get_mut("scan_settings_list").and_then(Value::as_array_mut).into_iter().flatten() {
        let Some(setting) = setting.as_object_mut() else { continue };
        for key in ["source_file_references", "source_file_refs"] {
            let Some(legacy) = setting.remove(key) else { continue };
            let refs = setting.entry("source_file_ids").or_insert_with(|| json!([]));
            if let (Some(current), Some(legacy)) = (refs.as_array_mut(), legacy.as_array()) {
                for id in legacy {
                    if !current.contains(id) {
                        current.push(id.clone());
                    }
                }
            }
        }
        // Upstream (f8cdbd9) writes each target as `{id, parameters}` with its position as id; an
        // archive written before the f8cdbd9 refresh holds bare parameter lists or objects without one.
        for (i, target) in setting.get_mut("targets").and_then(Value::as_array_mut).into_iter().flatten().enumerate() {
            if target.is_array() {
                *target = json!({ "parameters": std::mem::take(target) });
            }
            if let Some(target) = target.as_object_mut() {
                target.entry("id").or_insert_with(|| Value::String(i.to_string()));
            }
        }
    }

    let installed = metadata.get("software_list").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let software_ids: std::collections::HashSet<String> = installed.iter()
        .filter_map(|item| item["id"].as_str()).map(str::to_owned).collect();
    // Required references must resolve. Use a generic software category for each role and
    // label the identity as unstated, without substituting the converter or a named product.
    let placeholder = |base: &str, accession: &str, category: &str| {
        let existing = installed.iter().find(|item| {
            item["version"] == "" && item["parameters"].as_array().is_some_and(|parameters| {
                parameters.iter().any(|p| p["accession"] == accession)
                    && parameters.iter().any(|p| p["name"] == "software identity not stated")
            })
        }).and_then(|item| item["id"].as_str());
        let id = existing.map(str::to_owned).unwrap_or_else(|| {
            std::iter::once(base.to_owned()).chain((2..).map(|n| format!("{base}_{n}")))
                .find(|id| !software_ids.contains(id)).unwrap()
        });
        json!({
            "id": id, "version": "", "parameters": [
                { "accession": accession, "name": category },
                { "name": "software identity not stated" }
            ]
        })
    };
    let acquisition = placeholder("acquisition_software_not_stated", "MS:1001455", "acquisition software");
    let processing = placeholder("software_not_stated", "MS:1001457", "data processing software");
    let repair_ref = |item: &mut Value, placeholder: &Value| {
        let Some(item) = item.as_object_mut() else { return false };
        // Draft 6 key `software_id`; an archive before 0.19.0 holds `software_reference`. Normalize to
        // the new key so the typed read never sees both (serde rejects the duplicate field).
        if let Some(legacy) = item.remove("software_reference") {
            item.entry("software_id").or_insert(legacy);
        }
        if item.get("software_id").and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty() && software_ids.contains(id)) {
            return false;
        }
        item.insert("software_id".into(), placeholder["id"].clone());
        true
    };
    let normalize_order = |items: &mut [Value]| {
        items.sort_by_key(|item| item["order"].as_i64().unwrap_or_default());
        for (i, item) in items.iter_mut().enumerate() {
            if let Some(item) = item.as_object_mut() {
                item.insert("order".into(), json!(i + 1));
            }
        }
    };
    let mut needs_acquisition = false;
    let mut needs_processing = false;
    for config in metadata.get_mut("instrument_configuration_list").and_then(Value::as_array_mut).into_iter().flatten() {
        needs_acquisition |= repair_ref(config, &acquisition);
        let model = mzdata::curie!(MS:1000031);
        ensure_wire_category(config, model, model, "instrument model");
        if let Some(components) = config.get_mut("components").and_then(Value::as_array_mut) {
            normalize_order(components);
            for component in components {
                let (category, name) = match component["component_type"].as_str() {
                    Some("ionsource") => (mzdata::curie!(MS:1000008), "ionization type"),
                    Some("analyzer") => (mzdata::curie!(MS:1000443), "mass analyzer type"),
                    Some("detector") => (mzdata::curie!(MS:1000026), "detector type"),
                    _ => continue,
                };
                ensure_wire_category(component, category, category, name);
            }
        }
    }
    for pipeline in metadata.get_mut("data_processing_method_list").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(methods) = pipeline.get_mut("methods").and_then(Value::as_array_mut) {
            normalize_order(methods);
            for method in methods {
                needs_processing |= repair_ref(method, &processing);
                if ensure_wire_category(method, mzdata::curie!(MS:1000452), mzdata::curie!(MS:1000543), "data processing action") {
                    method["parameters"].as_array_mut().unwrap().push(json!({ "name": "processing action not stated" }));
                }
            }
        }
    }
    for (needed, placeholder) in [(needs_acquisition, acquisition), (needs_processing, processing)] {
        if needed && !software_ids.contains(placeholder["id"].as_str().unwrap()) {
            if let Some(software) = metadata.entry("software_list").or_insert_with(|| json!([])).as_array_mut() {
                software.push(placeholder);
            }
        }
    }

    // The prefixes of the run metadata itself, completed with pinned releases. A prefix with no
    // declaration and no pinned release is left for the archive's gate to refuse
    // (`ZipArchiveWriter::write_index`), which also sees the Parquet members: not dropped here.
    let mut usage = crate::cv_scope::CvUsage::default();
    for (key, value) in metadata.iter().filter(|(key, _)| key.as_str() != "cv_list") {
        usage.json(value, &format!("metadata `{key}`"));
    }
    if !usage.is_empty() {
        if let Some(cvs) = metadata.entry("cv_list").or_insert_with(|| json!([])).as_array_mut() {
            let _ = crate::cv_scope::reconcile(cvs, &usage);
        }
    }
}

/// Internal mzdata bridge for the Draft 6 entity processing reference.
pub const ENTITY_PROCESSING_PARAM: &str = mzdata::io::mzml::ENTITY_PROCESSING_PARAM;
/// Preserves per-entity, per-array processing overrides that cannot be expressed by a static array index.
pub const ARRAY_PROCESSING_PARAM: &str = mzdata::io::mzml::ARRAY_PROCESSING_PARAM;

/// Private selected-ion extension for the zero-based precursor row within one spectrum.
pub const PRECURSOR_ORDINAL_COLUMN: &str = "opt_mzpeakconverter_precursor_ordinal";
/// Human-readable column mapping for the precursor ownership extension.
pub const PRECURSOR_ORDINAL_NAME: &str = "mzPeakConverter precursor selection ordinal";


/// Identify the declared selected-ion ownership extension. Numbered fields avoid
/// overwriting a foreign column that uses the preferred physical spelling.
pub fn is_precursor_ordinal_mapping(column: &MetadataColumn) -> bool {
    let [path] = column.path.as_slice() else { return false };
    let private_path = path == PRECURSOR_ORDINAL_COLUMN
        || path.strip_prefix(PRECURSOR_ORDINAL_COLUMN)
            .and_then(|suffix| suffix.strip_prefix('_'))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    private_path && column.name == PRECURSOR_ORDINAL_NAME && column.accession.is_none()
        && !column.unit.is_defined() && !column.term_marker
}
