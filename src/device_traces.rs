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
//! Columns: `trace` (the chromatogram id), `source` (the instrument that recorded it, HyStar's
//! `Instrument`, when stated), `array` / `array_accession` (the value array, an mzML array name and
//! its PSI-MS term, null for a non-standard array), `unit` / `unit_accession` (the value unit, null
//! when unstated), `value_type` (the stored data type, e.g. MS:1000521 32-bit float), `time` (minutes,
//! as every chromatogram time), `value` (as a 64-bit float, which holds every 32-bit float and
//! integer exactly) and `parameters` (the chromatogram's other parameters as JSON, for the export).
//!
//! The mzML export of the archive reads the member back as chromatograms ([`read`]), typed
//! MS:1000625 `chromatogram` as ProteoWizard writes such a trace, so its chromatogram list holds the
//! same traces as before (after the archive's own).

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
    let unit = c.arrays.iter().map(|(_, a)| a).find(|a| a.name != ArrayType::TimeArray).map_or(Unit::Unknown, |a| a.unit);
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
    let mut cols: [Vec<Option<String>>; 7] = Default::default();
    let (mut times, mut values, mut parameters) = (Vec::new(), Vec::new(), Vec::new());
    for c in traces {
        let source = c.params().iter().find(|p| p.name == "Instrument" && p.curie().is_none()).map(|p| p.value.to_string());
        let params: Vec<&Param> = c.params().iter().filter(|p| p.curie() != Some(mzdata::curie!(MS:1000625))).collect();
        let params = serde_json::to_string(&params).context("encoding a device trace's parameters")?;
        let time = match c.arrays.get(&ArrayType::TimeArray) {
            Some(t) => t.to_f64().map_err(|e| anyhow!("device trace {:?}: time array: {e}", c.id()))?.to_vec(),
            None => Vec::new(),
        };
        for (kind, a) in c.arrays.iter().filter(|(k, _)| **k != ArrayType::TimeArray) {
            let v = a.to_f64().map_err(|e| anyhow!("device trace {:?}: {kind:?}: {e}", c.id()))?;
            let (array, accession) = match kind {
                ArrayType::NonStandardDataArray { name } => (name.to_string(), None),
                k => {
                    let p = k.as_param(None);
                    (p.name.to_string(), p.curie().map(|k| k.to_string()))
                }
            };
            let unit = a.unit.to_curie().map(|k| (a.unit.for_param().1.to_string(), k.to_string()));
            for i in 0..time.len().max(v.len()) {
                cols[0].push(Some(c.id().to_string()));
                cols[1].push(source.clone());
                cols[2].push(Some(array.clone()));
                cols[3].push(accession.clone());
                cols[4].push(unit.as_ref().map(|u| u.0.clone()));
                cols[5].push(unit.as_ref().map(|u| u.1.clone()));
                cols[6].push(a.dtype.curie().map(|k| k.to_string()));
                times.push(time.get(i).copied());
                values.push(v.get(i).copied());
                parameters.push(params.clone());
            }
        }
    }
    let names = ["trace", "source", "array", "array_accession", "unit", "unit_accession", "value_type"];
    let mut fields: Vec<Field> = names.iter().map(|n| Field::new(*n, DataType::Utf8, *n != "trace" && *n != "array")).collect();
    fields.push(Field::new("time", DataType::Float64, true));
    fields.push(Field::new("value", DataType::Float64, true));
    fields.push(Field::new("parameters", DataType::Utf8, false));
    let mut arrays: Vec<ArrayRef> = cols.iter().map(|c| Arc::new(StringArray::from(c.clone())) as ArrayRef).collect();
    arrays.push(Arc::new(Float64Array::from(times)));
    arrays.push(Arc::new(Float64Array::from(values)));
    arrays.push(Arc::new(StringArray::from(parameters)));
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema.clone(), arrays)?;
    write(schema, &[batch]).map(Some)
}

/// The member `bytes` with the rows whose time lies in `window` (minutes, both ends included):
/// `--rt` on an archive cuts these traces as it cuts the chromatograms.
pub fn cut(bytes: &[u8], (lo, hi): (f64, f64)) -> Result<Vec<u8>> {
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::copy_from_slice(bytes))?;
    let schema = reader.schema().clone();
    let mut kept = Vec::new();
    for batch in reader.build()? {
        let batch = batch?;
        let time = batch.column_by_name("time").and_then(|c| c.as_any().downcast_ref::<Float64Array>().cloned()).ok_or_else(|| anyhow!("{MEMBER}: no time column"))?;
        let keep: arrow::array::BooleanArray = (0..time.len()).map(|i| Some(time.is_valid(i) && time.value(i) >= lo && time.value(i) <= hi)).collect();
        kept.push(arrow::compute::filter_record_batch(&batch, &keep)?);
    }
    write(schema, &kept)
}

fn write(schema: Arc<Schema>, batches: &[RecordBatch]) -> Result<Vec<u8>> {
    let mut props = WriterProperties::builder().set_compression(Compression::ZSTD(ZstdLevel::try_new(3).unwrap()));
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
    let mut bytes = Vec::new();
    if path.is_dir() {
        let member = path.join(MEMBER);
        if !member.is_file() {
            return Ok(Vec::new());
        }
        bytes = std::fs::read(member)?;
    } else {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
        match zip.by_name(MEMBER) {
            Ok(mut m) => m.read_to_end(&mut bytes)?,
            Err(zip::result::ZipError::FileNotFound) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
    }
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))?.build()?;
    let mut out: Vec<Chromatogram> = Vec::new();
    // (trace, array) → time, values, while that run of rows lasts.
    let mut open: Option<(String, String, Option<String>, Option<String>, Option<String>, String, Vec<f64>, Vec<f64>)> = None;
    let mut traces: Vec<(String, String, Vec<(String, Option<String>, Option<String>, Option<String>, Vec<f64>, Vec<f64>)>)> = Vec::new();
    let flush = |open: &mut Option<(String, String, Option<String>, Option<String>, Option<String>, String, Vec<f64>, Vec<f64>)>,
                 traces: &mut Vec<(String, String, Vec<(String, Option<String>, Option<String>, Option<String>, Vec<f64>, Vec<f64>)>)>| {
        if let Some((trace, array, acc, unit, dtype, params, t, v)) = open.take() {
            match traces.last_mut() {
                Some((id, _, arrays)) if *id == trace => arrays.push((array, acc, unit, dtype, t, v)),
                _ => traces.push((trace, params, vec![(array, acc, unit, dtype, t, v)])),
            }
        }
    };
    for batch in reader {
        let batch = batch?;
        let s = |n: &str| batch.column_by_name(n).and_then(|c| c.as_any().downcast_ref::<StringArray>().cloned()).ok_or_else(|| anyhow!("{MEMBER}: no string column {n}"));
        let f = |n: &str| batch.column_by_name(n).and_then(|c| c.as_any().downcast_ref::<Float64Array>().cloned()).ok_or_else(|| anyhow!("{MEMBER}: no float column {n}"));
        let (trace, array, acc, unit, dtype, params) = (s("trace")?, s("array")?, s("array_accession")?, s("unit_accession")?, s("value_type")?, s("parameters")?);
        let (time, value) = (f("time")?, f("value")?);
        let opt = |a: &StringArray, i: usize| (!a.is_null(i)).then(|| a.value(i).to_string());
        for i in 0..batch.num_rows() {
            let same = open.as_ref().is_some_and(|o| o.0 == trace.value(i) && o.1 == array.value(i));
            if !same {
                flush(&mut open, &mut traces);
                open = Some((trace.value(i).into(), array.value(i).into(), opt(&acc, i), opt(&unit, i), opt(&dtype, i), params.value(i).into(), Vec::new(), Vec::new()));
            }
            let o = open.as_mut().unwrap();
            if !time.is_null(i) {
                o.6.push(time.value(i));
            }
            if !value.is_null(i) {
                o.7.push(value.value(i));
            }
        }
    }
    flush(&mut open, &mut traces);
    for (id, params, arrays) in traces {
        let mut descr = ChromatogramDescription { id, ..Default::default() };
        descr.add_param(Param::builder().name("chromatogram").curie(mzdata::curie!(MS:1000625)).build());
        let params: Vec<Param> = serde_json::from_str(&params).with_context(|| format!("{MEMBER}: parameters of {:?}", descr.id))?;
        descr.params.extend(params);
        let mut map = BinaryArrayMap::new();
        let mut time_set = false;
        for (name, acc, unit, dtype, t, v) in arrays {
            if !time_set {
                let mut time = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, Vec::new());
                time.update_buffer(&t).map_err(|e| anyhow!("{e}"))?;
                time.unit = Unit::Minute;
                map.add(time);
                time_set = true;
            }
            let kind = acc.as_deref().and_then(|a| a.parse().ok()).and_then(ArrayType::from_accession).unwrap_or_else(|| ArrayType::nonstandard(&name));
            let dtype = dtype.as_deref().and_then(|a| a.parse().ok()).and_then(BinaryDataArrayType::from_accession).unwrap_or(BinaryDataArrayType::Float64);
            let bytes: Vec<u8> = match dtype {
                BinaryDataArrayType::Float32 => v.iter().flat_map(|x| (*x as f32).to_ne_bytes()).collect(),
                BinaryDataArrayType::Int32 => v.iter().flat_map(|x| (*x as i32).to_ne_bytes()).collect(),
                BinaryDataArrayType::Int64 => v.iter().flat_map(|x| (*x as i64).to_ne_bytes()).collect(),
                _ => v.iter().flat_map(|x| x.to_ne_bytes()).collect(),
            };
            let dtype = if matches!(dtype, BinaryDataArrayType::Float32 | BinaryDataArrayType::Int32 | BinaryDataArrayType::Int64) { dtype } else { BinaryDataArrayType::Float64 };
            let mut a = DataArray::wrap(&kind, dtype, bytes);
            a.unit = unit.as_deref().and_then(|u| u.parse().ok()).map_or(Unit::Unknown, |k| Unit::from_curie(&k));
            map.add(a);
        }
        out.push(Chromatogram::new(descr, map));
    }
    Ok(out)
}
