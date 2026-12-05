//! Chromatograms without a PSI-MS chromatogram type → the proprietary member
//! `vendor_device_traces.parquet`.
//!
//! Every chromatogram row needs a chromatogram type, a child of MS:1000626 (chromatograms.md; the
//! validator's `chromatogram_must`, checked per row since the 2026-12-03 corpus census). PSI-MS
//! 4.2.18 has none for an LC system's solvent composition, pump displacement, volume or setpoint,
//! or a valve angle, and six corpus archives carried such HyStar traces as chromatograms: the
//! timsTOF `.d` runs of PXD059079, PXD078573 and PXD079300 directly, ProteoWizard's
//! `timsTOF_autoMSMS_Urine_50s_neg` mzML (`Fraction A - [%]`, typed MS:1000625 `chromatogram`) through
//! the mzML lane. [`finish_chromatograms`](crate) first types a chromatogram that has none by its
//! unit, else its name ([`crate::bruker_traces::type_by_unit_or_name`]); what stays untyped is not
//! written as a chromatogram but kept here, one row per point, so nothing is dropped. The archive
//! declares [`ROUTED`] in `transformations`.
//!
//! One row per point and value array, the traces in the order they came (`trace_index`, the key:
//! two traces may share an id, as two HyStar sources may share a description). Per trace: `trace`
//! (its id), `source` (the instrument, HyStar's `Instrument`, when stated), `polarity` (1, -1),
//! `ms_level`, `parameters` (its other parameters, JSON in Draft 6's parameter form: `accession`,
//! `name`, `value`, `unit`; mzdata's serde form through 0.19.5, still read). Per array: `array` / `array_accession`
//! (an mzML array name and its PSI-MS term, the accession null for a non-standard array; `array`
//! null for a trace with no value array), `array_parameters` and `array_processing` (its own
//! parameters, JSON, and its data processing), `unit` / `unit_accession`, `value_type` (its stored
//! data type, e.g. MS:1000521 32-bit float); the time array's `time_type` (null when the trace has
//! none), `time_unit_accession`, `time_parameters`, `time_processing`. Per point: `time` (minutes,
//! as every chromatogram time) and `value` (a float array's value as a 64-bit float, which holds
//! every 32-bit float) or `value_int` (an integer array's value, exactly). A trace with no point
//! keeps one row whose `time`, `value` and `value_int` are all null.
//!
//! The mzML export of the archive reads the member back as chromatograms ([`read`]), typed
//! MS:1000625 `chromatogram` as ProteoWizard writes such a trace, so its chromatogram list holds the
//! same traces as before (after the archive's own). `--rt` cuts them as it cuts the chromatograms
//! ([`cut`]): a trace whose points all fall outside the window is kept with none, one without
//! times is kept whole.

use std::cell::RefCell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use arrow::array::{Array, ArrayRef, Float64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use mzdata::params::{Param, Unit};
use mzdata::prelude::*;
use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
use mzdata::spectrum::{Chromatogram, ChromatogramDescription, ChromatogramType};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, Encoding, ZstdLevel};
use parquet::file::properties::WriterProperties;

/// The member's name in the archive.
pub const MEMBER: &str = "vendor_device_traces.parquet";
/// The `transformations` entry of an archive whose untyped chromatograms were written to [`MEMBER`].
pub const ROUTED: &str = "chromatogram-untyped-to-proprietary";
/// The `transformations` entry of an archive with an untyped chromatogram typed ion current
/// chromatogram (MS:1000810) because it has a precursor or a product (`type_as_ion_current`);
/// through 0.19.5, selected reaction or ion monitoring by the two.
pub const TYPED_BY_SELECTIONS: &str = "chromatogram-type-from-selections";
/// The `transformations` entry of an archive with an untyped chromatogram, without selections,
/// typed ion current chromatogram because its intensity array is in detector counts.
pub const TYPED_BY_INTENSITY_UNIT: &str = "chromatogram-type-from-intensity-unit";
/// The parameter that marks a chromatogram row whose type was inferred, its value the
/// `transformations` entry that says how.
pub const INFERRED_PARAM: &str = "transformation";

/// Whether a chromatogram states a chromatogram type: its typed field, or a parameter whose term
/// is a child of MS:1000626 (a type mzdata's enum does not name).
pub fn has_type(c: &Chromatogram) -> bool {
    c.chromatogram_type() != ChromatogramType::Unknown
        || c.params().iter().filter_map(|p| p.curie()).any(|k| {
            mzdata::params::MSVocabulary::is_child_of(k, mzdata::curie!(MS:1000626))
        })
}

/// Give an untyped chromatogram the type its value unit, else its name, states
/// ([`crate::bruker_traces::type_by_unit_or_name`]): the typed field, and the type term in place of
/// ProteoWizard's generic `chromatogram` (MS:1000625). Whether it now has one.
pub fn type_by_unit_or_name(c: &mut Chromatogram) -> bool {
    if has_type(c) {
        return true;
    }
    // Every value array's unit, not whichever the map yields first: two that disagree contradict
    // each other, and the trace stays untyped.
    let mut units = c.arrays.iter().map(|(_, a)| a).filter(|a| a.name != ArrayType::TimeArray).map(|a| a.unit).filter(|u| *u != Unit::Unknown);
    let unit = match (units.next(), units.next()) {
        (Some(u), None) => u,
        (None, _) => Unit::Unknown,
        (Some(u), Some(v)) if units.all(|w| w == u) && v == u => u,
        _ => return false,
    };
    let title = c.params().iter().find(|p| p.curie() == Some(mzdata::curie!(MS:1000809))).map(|p| p.value.to_string());
    let kind = crate::bruker_traces::type_by_unit_or_name(unit, title.as_deref().unwrap_or(c.id()));
    let Some(param) = crate::chromatogram_type_param(kind) else { return false };
    let descr = c.description_mut();
    descr.chromatogram_type = kind;
    descr.params.retain(|p| p.curie() != Some(mzdata::curie!(MS:1000625)));
    descr.params.insert(0, param);
    true
}

thread_local! {
    /// The member [`stash`] built for an input, until [`take`] embeds it ([`crate::finish_archive`]).
    static STASHED: RefCell<Option<(PathBuf, Vec<u8>)>> = const { RefCell::new(None) };
}

/// Keep `bytes` (or nothing) for `input`'s archive; replaces what an earlier conversion left.
pub fn stash(input: &Path, bytes: Option<Vec<u8>>) {
    STASHED.with(|s| *s.borrow_mut() = bytes.map(|b| (input.to_path_buf(), b)));
}

/// The member stashed for `input`, once.
pub fn take(input: &Path) -> Option<Vec<u8>> {
    STASHED.with(|s| {
        let mut s = s.borrow_mut();
        if s.as_ref().is_some_and(|(p, _)| p == input) { s.take().map(|(_, b)| b) } else { None }
    })
}

/// The member's bytes for `traces` (times already in minutes); `None` for none.
pub fn build(traces: &[Chromatogram]) -> Result<Option<Vec<u8>>> {
    if traces.is_empty() {
        return Ok(None);
    }
    let mut rows = Rows::default();
    for (ordinal, c) in traces.iter().enumerate() {
        let ordinal = u32::try_from(ordinal).context("too many device traces")?;
        let source = c.params().iter().find(|p| p.name == "Instrument" && p.curie().is_none()).map(|p| p.value.to_string());
        let params: Vec<Param> = c.params().iter().filter(|p| p.curie() != Some(mzdata::curie!(MS:1000625))).cloned().map(demoted).collect();
        let trace = TraceColumns {
            ordinal,
            id: c.id().to_string(),
            source,
            polarity: match c.description().polarity {
                mzdata::spectrum::ScanPolarity::Positive => Some(1),
                mzdata::spectrum::ScanPolarity::Negative => Some(-1),
                mzdata::spectrum::ScanPolarity::Unknown => None,
            },
            ms_level: c.description().ms_level,
            parameters: params_json(&params).context("encoding a device trace's parameters")?,
        };
        let time_array = c.arrays.get(&ArrayType::TimeArray);
        let time = match time_array {
            Some(t) => Some((ArrayColumns::of(t)?, t.to_f64().map_err(|e| anyhow!("device trace {:?}: time array: {e}", c.id()))?.to_vec())),
            None => None,
        };
        let times: &[f64] = time.as_ref().map_or(&[], |t| &t.1);
        // Arrays in a fixed order (the map's own is not), so the member's bytes are reproducible.
        let mut arrays: Vec<(&ArrayType, &DataArray)> = c.arrays.iter().filter(|(k, _)| **k != ArrayType::TimeArray).collect();
        arrays.sort_by_key(|(k, _)| format!("{k:?}"));
        if arrays.is_empty() {
            for i in 0..times.len().max(1) {
                rows.push(&trace, time.as_ref().map(|t| &t.0), None, times.get(i).copied(), Value::None);
            }
        }
        for (kind, a) in arrays {
            let columns = ArrayColumns::of(a)?;
            let values = Values::of(a).with_context(|| format!("device trace {:?}: {kind:?}", c.id()))?;
            for i in 0..times.len().max(values.len()).max(1) {
                rows.push(&trace, time.as_ref().map(|t| &t.0), Some((kind, &columns)), times.get(i).copied(), values.get(i));
            }
        }
    }
    rows.write().map(Some)
}

/// A trace's own columns.
struct TraceColumns {
    ordinal: u32,
    id: String,
    source: Option<String>,
    polarity: Option<i8>,
    ms_level: Option<u8>,
    parameters: String,
}

/// An array's columns: its data type, unit, parameters (JSON) and data processing.
struct ArrayColumns {
    dtype: Option<String>,
    unit: Option<(String, String)>,
    parameters: Option<String>,
    processing: Option<String>,
}

impl ArrayColumns {
    fn of(a: &DataArray) -> Result<Self> {
        let params: Vec<Param> = a.params.as_deref().into_iter().flatten().cloned().map(demoted).collect();
        Ok(Self {
            dtype: a.dtype.curie().map(|k| k.to_string()),
            unit: a.unit.to_curie().map(|k| (a.unit.for_param().1.to_string(), k.to_string())),
            parameters: (!params.is_empty()).then(|| params_json(&params)).transpose()?,
            processing: a.data_processing_reference().map(str::to_string),
        })
    }
}

/// An array's values in the column that holds them exactly.
enum Values {
    Float(Vec<f64>),
    Int(Vec<i64>),
}

#[derive(Clone, Copy)]
enum Value {
    None,
    Float(f64),
    Int(i64),
}

impl Values {
    fn of(a: &DataArray) -> Result<Self> {
        Ok(match a.dtype {
            BinaryDataArrayType::Int32 | BinaryDataArrayType::Int64 => Self::Int(a.to_i64().map_err(|e| anyhow!("{e}"))?.to_vec()),
            _ => Self::Float(a.to_f64().map_err(|e| anyhow!("{e}"))?.to_vec()),
        })
    }
    fn len(&self) -> usize {
        match self {
            Self::Float(v) => v.len(),
            Self::Int(v) => v.len(),
        }
    }
    fn get(&self, i: usize) -> Value {
        match self {
            Self::Float(v) => v.get(i).map_or(Value::None, |x| Value::Float(*x)),
            Self::Int(v) => v.get(i).map_or(Value::None, |x| Value::Int(*x)),
        }
    }
}

/// Parameters as the member stores them: a JSON list in Draft 6's parameter form, as every index
/// block states one (`accession` and `unit` CURIE strings or null, `name`, `value` a plain JSON
/// value). Through 0.19.5 the member held mzdata's serde form (an integer `accession` beside a
/// `controlled_vocabulary`, a `{"String": …}` value), private to this converter; [`parse_params`]
/// reads both.
fn params_json(params: &[Param]) -> serde_json::Result<String> {
    serde_json::to_string(&params.iter().map(mzpeak_prototyping::param::MetaParam::from).collect::<Vec<_>>())
}

/// The parameters [`params_json`] wrote, or mzdata's serde form of an archive written through
/// 0.19.5 (told apart by its `controlled_vocabulary` key).
fn parse_params(text: &str) -> serde_json::Result<Vec<Param>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(text)?;
    if list.iter().any(|p| p.get("controlled_vocabulary").is_some()) {
        return serde_json::from_str(text);
    }
    list.into_iter()
        .map(|p| serde_json::from_value::<mzpeak_prototyping::param::MetaParam>(p).map(Param::from))
        .collect()
}

/// An obsolete term without replacement as a user parameter (census 2026-12-03, `cv_terms_exist`),
/// as every other serializer writes it.
fn demoted(mut p: Param) -> Param {
    if p.curie().is_some_and(|c| mzpeak_prototyping::param::obsolete_term(&c).is_some()) {
        let c = p.curie().unwrap();
        match mzpeak_prototyping::param::obsolete_term(&c).flatten() {
            Some((term, name)) => {
                p.controlled_vocabulary = Some(term.controlled_vocabulary);
                p.accession = Some(term.accession);
                p.name = name.into();
            }
            None => {
                p.controlled_vocabulary = None;
                p.accession = None;
            }
        }
    }
    p
}

#[derive(Default)]
struct Rows {
    ordinal: Vec<u32>,
    text: [Vec<Option<String>>; 15],
    polarity: Vec<Option<i8>>,
    ms_level: Vec<Option<u8>>,
    time: Vec<Option<f64>>,
    value: Vec<Option<f64>>,
    value_int: Vec<Option<i64>>,
}

/// The text columns, in [`Rows::text`]'s order.
const TEXT: [&str; 15] = [
    "trace", "source", "parameters", "array", "array_accession", "array_parameters", "array_processing", "unit",
    "unit_accession", "value_type", "time_type", "time_unit_accession", "time_parameters", "time_processing", "",
];

impl Rows {
    fn push(&mut self, t: &TraceColumns, time: Option<&ArrayColumns>, array: Option<(&ArrayType, &ArrayColumns)>, at: Option<f64>, value: Value) {
        self.ordinal.push(t.ordinal);
        self.polarity.push(t.polarity);
        self.ms_level.push(t.ms_level);
        let (name, accession) = match array.map(|a| a.0) {
            Some(ArrayType::NonStandardDataArray { name }) => (Some(name.to_string()), None),
            Some(k) => {
                let p = k.as_param(None);
                (Some(p.name.to_string()), p.curie().map(|k| k.to_string()))
            }
            None => (None, None),
        };
        let a = array.map(|a| a.1);
        let row: [Option<String>; 15] = [
            Some(t.id.clone()),
            t.source.clone(),
            Some(t.parameters.clone()),
            name,
            accession,
            a.and_then(|a| a.parameters.clone()),
            a.and_then(|a| a.processing.clone()),
            a.and_then(|a| a.unit.as_ref().map(|u| u.0.clone())),
            a.and_then(|a| a.unit.as_ref().map(|u| u.1.clone())),
            a.and_then(|a| a.dtype.clone()),
            time.and_then(|t| t.dtype.clone()).or_else(|| time.map(|_| String::new())),
            time.and_then(|t| t.unit.as_ref().map(|u| u.1.clone())),
            time.and_then(|t| t.parameters.clone()),
            time.and_then(|t| t.processing.clone()),
            None,
        ];
        for (col, v) in self.text.iter_mut().zip(row) {
            col.push(v);
        }
        self.time.push(at);
        let (f, i) = match value {
            Value::None => (None, None),
            Value::Float(x) => (Some(x), None),
            Value::Int(x) => (None, Some(x)),
        };
        self.value.push(f);
        self.value_int.push(i);
    }

    fn write(self) -> Result<Vec<u8>> {
        let mut fields = vec![Field::new("trace_index", DataType::UInt32, false)];
        let mut arrays: Vec<ArrayRef> = vec![Arc::new(arrow::array::UInt32Array::from(self.ordinal))];
        for (name, col) in TEXT.iter().zip(self.text).take(14) {
            fields.push(Field::new(*name, DataType::Utf8, !matches!(*name, "trace" | "parameters")));
            arrays.push(Arc::new(StringArray::from(col)));
        }
        fields.push(Field::new("polarity", DataType::Int8, true));
        arrays.push(Arc::new(arrow::array::Int8Array::from(self.polarity)));
        fields.push(Field::new("ms_level", DataType::UInt8, true));
        arrays.push(Arc::new(arrow::array::UInt8Array::from(self.ms_level)));
        fields.push(Field::new("time", DataType::Float64, true));
        arrays.push(Arc::new(Float64Array::from(self.time)));
        fields.push(Field::new("value", DataType::Float64, true));
        arrays.push(Arc::new(Float64Array::from(self.value)));
        fields.push(Field::new("value_int", DataType::Int64, true));
        arrays.push(Arc::new(arrow::array::Int64Array::from(self.value_int)));
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), arrays)?;
        write(schema, &[batch])
    }
}

/// The member `bytes` cut to `window` (minutes, both ends included) as `--rt` cuts a chromatogram
/// ([`crate::cut_chromatogram_to_window`]): a trace keeps the points inside, none if none is, and
/// all of them when it has no times.
pub fn cut(bytes: &[u8], window: (f64, f64)) -> Result<Vec<u8>> {
    let mut traces = read_bytes(bytes.to_vec())?;
    for c in traces.iter_mut() {
        crate::cut_chromatogram_to_window(c, window);
    }
    // Read back, a trace carries the generic type term again, which `build` leaves out.
    Ok(build(&traces)?.expect("a member holds at least one trace"))
}

fn write(schema: Arc<Schema>, batches: &[RecordBatch]) -> Result<Vec<u8>> {
    let mut props = WriterProperties::builder().set_compression(Compression::ZSTD(ZstdLevel::try_new(mzpeak_prototyping::writer::METADATA_ZSTD_LEVEL).unwrap()));
    for column in ["time", "value"] {
        let path = parquet::schema::types::ColumnPath::from(column);
        props = props.set_column_dictionary_enabled(path.clone(), false).set_column_encoding(path, Encoding::BYTE_STREAM_SPLIT);
    }
    let mut buf = Vec::new();
    {
        let mut w = ArrowWriter::try_new(&mut buf, schema, Some(props.build())).context("creating the device-trace writer")?;
        for b in batches {
            w.write(b)?;
        }
        w.close()?;
    }
    Ok(buf)
}

/// The traces [`MEMBER`] of the archive at `path` holds, as chromatograms typed MS:1000625; none
/// when the archive has no such member.
pub fn read(path: &Path) -> Result<Vec<Chromatogram>> {
    let bytes = if path.is_dir() {
        let member = path.join(MEMBER);
        if !member.is_file() {
            return Ok(Vec::new());
        }
        std::fs::read(member)?
    } else {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
        let mut bytes = Vec::new();
        match zip.by_name(MEMBER) {
            Ok(mut m) => m.read_to_end(&mut bytes)?,
            Err(zip::result::ZipError::FileNotFound) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        bytes
    };
    read_bytes(bytes)
}

/// One array of a trace as read: its row's columns and its points.
struct ReadArray {
    name: Option<String>,
    accession: Option<String>,
    columns: [Option<String>; 6],
    times: Vec<f64>,
    floats: Vec<f64>,
    ints: Vec<i64>,
}

fn read_bytes(bytes: Vec<u8>) -> Result<Vec<Chromatogram>> {
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))?.build()?;
    // Per trace (by `trace_index`): its first row's description and its arrays in row order.
    let mut traces: Vec<(u32, ChromatogramDescription, [Option<String>; 4], Vec<ReadArray>)> = Vec::new();
    for batch in reader {
        let batch = batch?;
        let col = |n: &str| batch.column_by_name(n).ok_or_else(|| anyhow!("{MEMBER}: no column {n}"));
        let text = |n: &str| -> Result<StringArray> {
            col(n)?.as_any().downcast_ref::<StringArray>().cloned().ok_or_else(|| anyhow!("{MEMBER}: {n} is not text"))
        };
        let ordinal = arrow::compute::cast(col("trace_index")?, &DataType::UInt32)?;
        let ordinal = ordinal.as_any().downcast_ref::<arrow::array::UInt32Array>().unwrap().clone();
        let texts: Vec<StringArray> = TEXT[..14].iter().map(|n| text(n)).collect::<Result<_>>()?;
        let polarity = arrow::compute::cast(col("polarity")?, &DataType::Int8)?;
        let polarity = polarity.as_any().downcast_ref::<arrow::array::Int8Array>().unwrap().clone();
        let ms_level = arrow::compute::cast(col("ms_level")?, &DataType::UInt8)?;
        let ms_level = ms_level.as_any().downcast_ref::<arrow::array::UInt8Array>().unwrap().clone();
        let float = |n: &str| -> Result<Float64Array> { Ok(col(n)?.as_any().downcast_ref::<Float64Array>().cloned().ok_or_else(|| anyhow!("{MEMBER}: {n}"))?) };
        let (time, value) = (float("time")?, float("value")?);
        let value_int = col("value_int")?.as_any().downcast_ref::<arrow::array::Int64Array>().cloned().ok_or_else(|| anyhow!("{MEMBER}: value_int"))?;
        let opt = |a: &StringArray, i: usize| (!a.is_null(i)).then(|| a.value(i).to_string());
        for i in 0..batch.num_rows() {
            let t = ordinal.value(i);
            if traces.last().is_none_or(|(o, ..)| *o != t) {
                let mut descr = ChromatogramDescription { id: texts[0].value(i).to_string(), ..Default::default() };
                descr.add_param(Param::builder().name("chromatogram").curie(mzdata::curie!(MS:1000625)).build());
                let params = parse_params(texts[2].value(i)).with_context(|| format!("{MEMBER}: parameters of {:?}", descr.id))?;
                descr.params.extend(params);
                descr.polarity = match (!polarity.is_null(i)).then(|| polarity.value(i)) {
                    Some(1) => mzdata::spectrum::ScanPolarity::Positive,
                    Some(-1) => mzdata::spectrum::ScanPolarity::Negative,
                    _ => mzdata::spectrum::ScanPolarity::Unknown,
                };
                descr.ms_level = (!ms_level.is_null(i)).then(|| ms_level.value(i));
                traces.push((t, descr, [opt(&texts[10], i), opt(&texts[11], i), opt(&texts[12], i), opt(&texts[13], i)], Vec::new()));
            }
            let arrays = &mut traces.last_mut().unwrap().3;
            let (name, accession) = (opt(&texts[3], i), opt(&texts[4], i));
            if arrays.last().is_none_or(|a| a.name != name || a.accession != accession) {
                arrays.push(ReadArray {
                    name,
                    accession,
                    columns: [opt(&texts[5], i), opt(&texts[6], i), opt(&texts[7], i), opt(&texts[8], i), opt(&texts[9], i), None],
                    times: Vec::new(),
                    floats: Vec::new(),
                    ints: Vec::new(),
                });
            }
            let a = arrays.last_mut().unwrap();
            if !time.is_null(i) {
                a.times.push(time.value(i));
            }
            if !value.is_null(i) {
                a.floats.push(value.value(i));
            }
            if !value_int.is_null(i) {
                a.ints.push(value_int.value(i));
            }
        }
    }
    let mut out = Vec::with_capacity(traces.len());
    for (_, descr, [time_type, time_unit, time_params, time_processing], arrays) in traces {
        let mut map = BinaryArrayMap::new();
        if let Some(dtype) = time_type {
            let times = arrays.first().map(|a| a.times.clone()).unwrap_or_default();
            let dtype = dtype.parse().ok().and_then(BinaryDataArrayType::from_accession).unwrap_or(BinaryDataArrayType::Float64);
            let mut t = encoded(&ArrayType::TimeArray, dtype, &times, &[])?;
            t.unit = time_unit.as_deref().and_then(|u| u.parse().ok()).map_or(Unit::Minute, |k| Unit::from_curie(&k));
            restore(&mut t, time_params.as_deref(), time_processing)?;
            map.add(t);
        }
        for a in arrays {
            let Some(name) = a.name else { continue };
            let kind = a.accession.as_deref().and_then(|k| k.parse().ok()).and_then(ArrayType::from_accession).unwrap_or_else(|| ArrayType::nonstandard(&name));
            let [params, processing, _, unit, dtype, _] = a.columns;
            let dtype = dtype.as_deref().and_then(|k| k.parse().ok()).and_then(BinaryDataArrayType::from_accession).unwrap_or(BinaryDataArrayType::Float64);
            let mut array = encoded(&kind, dtype, &a.floats, &a.ints)?;
            array.unit = unit.as_deref().and_then(|u| u.parse().ok()).map_or(Unit::Unknown, |k| Unit::from_curie(&k));
            restore(&mut array, params.as_deref(), processing)?;
            map.add(array);
        }
        out.push(Chromatogram::new(descr, map));
    }
    Ok(out)
}

/// An array of `dtype` holding `floats` (a float type) or `ints` (an integer type).
fn encoded(kind: &ArrayType, dtype: BinaryDataArrayType, floats: &[f64], ints: &[i64]) -> Result<DataArray> {
    let bytes: Vec<u8> = match dtype {
        BinaryDataArrayType::Float32 => floats.iter().flat_map(|x| (*x as f32).to_ne_bytes()).collect(),
        BinaryDataArrayType::Int32 => ints.iter().map(|x| i32::try_from(*x).map(i32::to_ne_bytes)).collect::<std::result::Result<Vec<_>, _>>()?.concat(),
        BinaryDataArrayType::Int64 => ints.iter().flat_map(|x| x.to_ne_bytes()).collect(),
        _ => floats.iter().flat_map(|x| x.to_ne_bytes()).collect(),
    };
    let dtype = match dtype {
        BinaryDataArrayType::Float32 | BinaryDataArrayType::Int32 | BinaryDataArrayType::Int64 => dtype,
        _ => BinaryDataArrayType::Float64,
    };
    Ok(DataArray::wrap(kind, dtype, bytes))
}

/// An array's own parameters (JSON) and data processing, as stored.
fn restore(a: &mut DataArray, params: Option<&str>, processing: Option<String>) -> Result<()> {
    if let Some(params) = params {
        let params = parse_params(params).with_context(|| format!("{MEMBER}: array parameters"))?;
        a.params = Some(Box::new(params));
    }
    a.set_data_processing_reference(processing.map(Into::into));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn array(kind: ArrayType, dtype: BinaryDataArrayType, bytes: Vec<u8>, unit: Unit) -> DataArray {
        let mut a = DataArray::wrap(&kind, dtype, bytes);
        a.unit = unit;
        a
    }

    fn trace(id: &str, times: &[f64], values: Option<DataArray>) -> Chromatogram {
        let mut arrays = BinaryArrayMap::new();
        arrays.add(array(ArrayType::TimeArray, BinaryDataArrayType::Float64, times.iter().flat_map(|t| t.to_ne_bytes()).collect(), Unit::Minute));
        if let Some(v) = values {
            arrays.add(v);
        }
        let mut descr = ChromatogramDescription { id: id.to_string(), ..Default::default() };
        descr.add_param(Param::builder().name("Instrument").value("pump").build());
        Chromatogram::new(descr, arrays)
    }

    fn floats(values: &[f32]) -> DataArray {
        array(ArrayType::nonstandard("Valve A Angle"), BinaryDataArrayType::Float32, values.iter().flat_map(|v| v.to_ne_bytes()).collect(), Unit::Unknown)
    }

    fn back(traces: &[Chromatogram]) -> Vec<Chromatogram> {
        read_bytes(build(traces).unwrap().unwrap()).unwrap()
    }

    fn points(c: &Chromatogram, kind: &ArrayType) -> (Vec<f64>, Vec<f64>) {
        (c.arrays.get(&ArrayType::TimeArray).unwrap().to_f64().unwrap().to_vec(), c.arrays.get(kind).unwrap().to_f64().unwrap().to_vec())
    }

    /// Review 2026-12-03 (Codex, PXD078573 `Valve T Angle`): a trace with no point keeps its row,
    /// and comes back as an empty chromatogram with its arrays and parameters.
    #[test]
    fn a_trace_without_points_is_kept() {
        let got = back(&[trace("Valve T Angle", &[], Some(floats(&[])))]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id(), "Valve T Angle");
        assert_eq!(points(&got[0], &ArrayType::nonstandard("Valve A Angle")), (vec![], vec![]));
        assert!(got[0].params().iter().any(|p| p.name == "Instrument"));
    }

    /// Two traces with one id (two HyStar sources with one description) stay two traces, each with
    /// its own points, in their order.
    #[test]
    fn traces_sharing_an_id_stay_apart() {
        let got = back(&[trace("Valve A Angle", &[1.0, 2.0], Some(floats(&[10.0, 20.0]))), trace("Valve A Angle", &[3.0], Some(floats(&[30.0])))]);
        let kind = ArrayType::nonstandard("Valve A Angle");
        assert_eq!(got.iter().map(|c| points(c, &kind)).collect::<Vec<_>>(), [(vec![1.0, 2.0], vec![10.0, 20.0]), (vec![3.0], vec![30.0])]);
    }

    /// The member's `parameters` and `array_parameters` are Draft 6 parameters (accession and unit
    /// CURIE strings, a plain value), not mzdata's serde form (review 2026-12-05); the member of an
    /// archive written through 0.19.5, in that form, reads as before.
    #[test]
    fn parameters_are_stored_in_draft_6_form_and_the_old_form_reads() {
        let mut values = floats(&[1.0, 2.0]);
        values.params = Some(Box::new(vec![Param::builder().name("scan time offset").curie(mzdata::curie!(MS:1000016)).value(1.5).unit(Unit::Minute).build()]));
        let mut c = trace("Valve A Angle", &[1.0, 2.0], Some(values));
        c.description_mut().add_param(Param::builder().name("chromatogram title").curie(mzdata::curie!(MS:1000809)).value("Valve A Angle").build());
        let bytes = build(&[c]).unwrap().unwrap();
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().build().unwrap();
        let batch = reader.into_iter().next().unwrap().unwrap();
        let text = |n: &str| batch.column_by_name(n).unwrap().as_any().downcast_ref::<StringArray>().unwrap().value(0).to_string();
        let params: serde_json::Value = serde_json::from_str(&text("parameters")).unwrap();
        assert_eq!(
            params,
            serde_json::json!([
                {"name": "Instrument", "accession": null, "value": "pump", "unit": null},
                {"name": "chromatogram title", "accession": "MS:1000809", "value": "Valve A Angle", "unit": null},
            ])
        );
        let array_params: serde_json::Value = serde_json::from_str(&text("array_parameters")).unwrap();
        assert_eq!(array_params, serde_json::json!([{"name": "scan start time", "accession": "MS:1000016", "value": 1.5, "unit": "UO:0000031"}]));
        let got = read_bytes(bytes).unwrap();
        let title = got[0].params().iter().find(|p| p.curie() == Some(mzdata::curie!(MS:1000809))).unwrap();
        assert_eq!(title.value.to_string(), "Valve A Angle");
        let a = got[0].arrays.get(&ArrayType::nonstandard("Valve A Angle")).unwrap();
        let p = &a.params.as_ref().unwrap()[0];
        assert_eq!((p.curie(), p.unit, p.value.to_f64().unwrap()), (Some(mzdata::curie!(MS:1000016)), Unit::Minute, 1.5));
        // 0.19.3-0.19.5's form (the Urine archive's first trace).
        let old = r#"[{"name":"chromatogram title","value":{"String":"Fraction A - [%]"},"accession":1000809,"controlled_vocabulary":"MS","unit":"Unknown"},{"name":"Instrument","value":{"String":"Elute Pump"},"accession":null,"controlled_vocabulary":null,"unit":"Unknown"}]"#;
        let old = parse_params(old).unwrap();
        assert_eq!((old[0].curie(), old[0].value.to_string()), (Some(mzdata::curie!(MS:1000809)), "Fraction A - [%]".to_string()));
        assert_eq!((old[1].name.as_str(), old[1].curie(), old[1].value.to_string()), ("Instrument", None, "Elute Pump".to_string()));
        assert_eq!(parse_params(&params_json(&old).unwrap()).unwrap(), old, "either form, the same parameters");
    }

    /// An array's parameters and data processing, the time array's 32-bit type, and the trace's
    /// polarity and MS level come back; 64-bit integers beyond 2^53 exactly.
    #[test]
    fn array_metadata_polarity_and_integers_round_trip() {
        let big = [(1i64 << 53) + 1, -7];
        let mut ints = array(ArrayType::IntensityArray, BinaryDataArrayType::Int64, big.iter().flat_map(|v| v.to_ne_bytes()).collect(), Unit::DetectorCounts);
        ints.params = Some(Box::new(vec![Param::builder().name("vendor note").value("x").build()]));
        ints.set_data_processing_reference(Some("smooth1".into()));
        let mut c = trace("counts", &[], Some(ints));
        let time = array(ArrayType::TimeArray, BinaryDataArrayType::Float32, [0.5f32, 1.5].iter().flat_map(|t| t.to_ne_bytes()).collect(), Unit::Minute);
        c.arrays.add(time);
        c.description_mut().polarity = mzdata::spectrum::ScanPolarity::Negative;
        c.description_mut().ms_level = Some(1);
        let got = back(&[c]);
        let a = got[0].arrays.get(&ArrayType::IntensityArray).unwrap();
        assert_eq!((a.dtype, a.to_i64().unwrap().to_vec()), (BinaryDataArrayType::Int64, big.to_vec()));
        assert_eq!(a.data_processing_reference(), Some("smooth1"));
        assert_eq!(a.params.as_ref().unwrap()[0].name, "vendor note");
        assert_eq!(a.unit, Unit::DetectorCounts);
        let t = got[0].arrays.get(&ArrayType::TimeArray).unwrap();
        assert_eq!((t.dtype, t.to_f64().unwrap().to_vec()), (BinaryDataArrayType::Float32, vec![0.5, 1.5]));
        assert_eq!((got[0].description().polarity, got[0].description().ms_level), (mzdata::spectrum::ScanPolarity::Negative, Some(1)));
    }

    /// `--rt` keeps a trace whose points all fall outside the window, with none, and one without
    /// times whole, as it does a chromatogram.
    #[test]
    fn a_cut_keeps_empty_and_timeless_traces() {
        let outside = trace("Valve I Angle", &[0.132, 2.846], Some(floats(&[1.0, 2.0])));
        let mut timeless = trace("timeless", &[], Some(floats(&[5.0, 6.0])));
        timeless.arrays.byte_buffer_map.remove(&ArrayType::TimeArray);
        let bytes = build(&[outside, timeless]).unwrap().unwrap();
        let got = read_bytes(cut(&bytes, (1.0, 2.0)).unwrap()).unwrap();
        let kind = ArrayType::nonstandard("Valve A Angle");
        assert_eq!(got.len(), 2);
        assert_eq!(points(&got[0], &kind), (vec![], vec![]));
        assert!(got[1].arrays.get(&ArrayType::TimeArray).is_none());
        assert_eq!(got[1].arrays.get(&kind).unwrap().to_f64().unwrap().to_vec(), [5.0, 6.0]);
    }

    /// An obsolete term without replacement in a trace's parameters is a user parameter there too.
    #[test]
    fn obsolete_terms_in_a_trace_are_user_parameters() {
        let mut c = trace("t", &[1.0], Some(floats(&[1.0])));
        c.description_mut().add_param(Param::builder().name("wavelength").curie(mzdata::curie!(MS:1000843)).value(337).build());
        let got = back(&[c]);
        let p = got[0].params().iter().find(|p| p.name == "wavelength").unwrap();
        assert!(p.curie().is_none());
    }
}
