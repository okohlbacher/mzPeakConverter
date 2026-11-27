//! A chunk facet's columns are found by their ARRAY-INDEX role, never by name or position
//! (conformance: "resolve signal columns and transforms via the array index, not by column name";
//! chunked-layout.md fixes only the entity index as first column).
//!
//! The fixture rewrites the chunked peaks facet of a small archive three ways at once:
//! * every child after the entity index in REVERSE order (so `*_chunk_end` precedes `*_chunk_start`:
//!   the m/z range predicate took the start/end bounds as projected columns 0 and 1, i.e. file order);
//! * every indexed column RENAMED (`mz_lo`, `mz_hi`, `mz_coded`, `signal`, ...), the index following;
//! * a `chunk_secondary` DECOY named `opt_gate_chunk_start`, which a name-suffix rule takes for a bound.
//!
//! Tight indexed reads (`get_spectrum_peak_arrays_for`, page-index row selection), an m/z window
//! scan, and the CLI export to mzML must all give the original archive's points.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch, StructArray};
use arrow::datatypes::{DataType, Field, Schema};
use mzdata::io::MzMLReader;
use mzdata::mzpeaks::coordinate::SimpleInterval;
use mzdata::prelude::*;
use mzpeak_prototyping::MzPeakReader;
use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

#[path = "common/range_query.rs"]
mod range_query;

const FACET: &str = "spectra_peaks.parquet";
const KEY: &str = mzpeak_prototyping::constants::SPECTRUM_ARRAY_INDEX;
const DECOY: &str = "opt_gate_chunk_start";

fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!("mzpc-chunkroles-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cli(args: &[&std::ffi::OsStr]) {
    let st = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).args(args).arg("-f").arg("-q").status().unwrap();
    assert!(st.success(), "mzpeak-convert {args:?} failed: {st}");
}

fn rename(leaf: &str) -> String {
    match leaf {
        "mz_chunk_start" => "mz_lo".into(),
        "mz_chunk_end" => "mz_hi".into(),
        "mz_chunk_values" => "mz_coded".into(),
        "chunk_encoding" => "enc".into(),
        "intensity" => "signal".into(),
        other => other.into(),
    }
}

fn mutate_facet(parquet: &[u8]) -> Vec<u8> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::copy_from_slice(parquet)).unwrap();
    let mut kvs: Vec<KeyValue> = builder.metadata().file_metadata().key_value_metadata().into_iter().flatten()
        .filter(|kv| kv.key != "ARROW:schema").cloned().collect();
    let kv = kvs.iter_mut().find(|kv| kv.key == KEY).expect("the facet has an array index");
    let mut index: serde_json::Value = serde_json::from_str(kv.value.as_deref().unwrap()).unwrap();
    assert_eq!(index["prefix"], "chunk", "the fixture must be a chunk facet");

    // Rename only what the index lists — an unlisted column keeps its legacy name.
    let entries = index["entries"].as_array_mut().unwrap();
    let mut renamed: HashMap<String, String> = HashMap::new();
    let mut intensity_entry = None;
    for e in entries.iter_mut() {
        let leaf = e["path"].as_str().unwrap().strip_prefix("chunk.").unwrap().to_string();
        if e["buffer_format"] == "index" {
            continue;
        }
        let new = rename(&leaf);
        e["path"] = format!("chunk.{new}").into();
        if leaf == "intensity" {
            intensity_entry = Some(e.clone());
        }
        renamed.insert(leaf, new);
    }
    for role in ["mz_chunk_start", "mz_chunk_end", "mz_chunk_values", "intensity"] {
        assert!(renamed.contains_key(role), "{role} has no array-index entry: {index}");
    }
    let mut decoy = intensity_entry.unwrap();
    decoy["path"] = format!("chunk.{DECOY}").into();
    decoy["array_type"] = "MS:1000786".into(); // non-standard data array
    decoy["array_name"] = "opt_gate".into();
    decoy["data_type"] = "MS:1000523".into(); // 64-bit float
    decoy["buffer_format"] = "chunk_secondary".into();
    decoy["unit"] = serde_json::Value::Null;
    decoy.as_object_mut().unwrap().remove("buffer_priority");
    decoy["sorting_rank"] = serde_json::Value::Null;
    entries.push(decoy);
    kv.value = Some(index.to_string());

    let batches: Vec<RecordBatch> = builder.build().unwrap().map(|b| b.unwrap()).collect();
    let mut out_batches = Vec::new();
    let mut out_schema = None;
    for batch in &batches {
        let root = batch.column(0).as_struct();
        let mut children: Vec<(Arc<Field>, ArrayRef)> = root.fields().iter().cloned().zip(root.columns().iter().cloned()).collect();
        let first = children.remove(0);
        children.reverse(); // entity index stays first (MUST); the rest flip, end before start
        children.insert(0, first);
        let mut fields = Vec::new();
        let mut columns = Vec::new();
        for (f, c) in &children {
            let name = renamed.get(f.name()).cloned().unwrap_or_else(|| f.name().clone());
            fields.push(Arc::new(f.as_ref().clone().with_name(name)));
            columns.push(c.clone());
            if f.name() == "intensity" {
                let target = match c.data_type() {
                    DataType::List(item) => DataType::List(Arc::new(item.as_ref().clone().with_data_type(DataType::Float64))),
                    DataType::LargeList(item) => DataType::LargeList(Arc::new(item.as_ref().clone().with_data_type(DataType::Float64))),
                    other => panic!("intensity is {other:?}"),
                };
                fields.push(Arc::new(Field::new(DECOY, target.clone(), true)));
                columns.push(arrow::compute::cast(c, &target).unwrap());
            }
        }
        let root = StructArray::new(fields.into(), columns, root.nulls().cloned());
        let schema = Arc::new(Schema::new(vec![Field::new("chunk", root.data_type().clone(), false)]));
        out_batches.push(RecordBatch::try_new(schema.clone(), vec![Arc::new(root)]).unwrap());
        out_schema = Some(schema);
    }
    // Small pages, so the page index the tight read selects through has many entries.
    let props = WriterProperties::builder()
        .set_data_page_row_count_limit(4)
        .set_write_batch_size(4)
        .set_key_value_metadata(Some(kvs))
        .build();
    let mut out = Vec::new();
    let mut w = ArrowWriter::try_new(&mut out, out_schema.expect("the facet has rows"), Some(props)).unwrap();
    for b in &out_batches {
        w.write(b).unwrap();
    }
    w.close().unwrap();
    out
}

fn rewrite_archive(src: &Path, dst: &Path) {
    let mut zin = zip::ZipArchive::new(std::fs::File::open(src).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(std::fs::File::create(dst).unwrap());
    let mut seen = false;
    for i in 0..zin.len() {
        let mut entry = zin.by_index(i).unwrap();
        let name = entry.name().to_string();
        if name == FACET {
            let mut raw = Vec::new();
            entry.read_to_end(&mut raw).unwrap();
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zout.start_file(name, opts).unwrap();
            zout.write_all(&mutate_facet(&raw)).unwrap();
            seen = true;
        } else {
            zout.raw_copy_file(entry).unwrap();
        }
    }
    assert!(seen, "the archive has no {FACET}");
    zout.finish().unwrap();
}

fn mzml_points(path: &Path) -> Vec<(Vec<u64>, Vec<f32>)> {
    MzMLReader::open_path(path).unwrap().map(|s| {
        let arrays = s.arrays.expect("arrays");
        (arrays.mzs().unwrap().iter().map(|v| v.to_bits()).collect(), arrays.intensities().unwrap().to_vec())
    }).collect()
}

#[test]
fn chunk_columns_resolve_by_array_index_role_not_name_or_position() {
    let dir = scratch();
    let original = dir.join("tiny.mzpeak");
    let mutated = dir.join("tiny.roles.mzpeak");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny_centroid_only.mzML");
    // Delta chunking: lossless, so every comparison is bit for bit.
    cli(&[src.as_os_str(), "-o".as_ref(), original.as_os_str(), "--no-numpress".as_ref(), "--no-mz-lattice".as_ref()]);
    rewrite_archive(&original, &mutated);

    let mut a = MzPeakReader::new(&original).unwrap();
    let mut b = MzPeakReader::new(&mutated).unwrap();
    assert_eq!(a.len(), b.len());
    let mut all = Vec::new();
    for i in 0..a.len() as u64 {
        let (Some(x), Some(y)) = (a.get_spectrum_peak_arrays_for(i).unwrap(), b.get_spectrum_peak_arrays_for(i).unwrap()) else {
            panic!("spectrum {i}: peak arrays missing on one side");
        };
        assert_eq!(x.mzs().unwrap().as_ref(), y.mzs().unwrap().as_ref(), "spectrum {i}: m/z");
        assert_eq!(x.intensities().unwrap().as_ref(), y.intensities().unwrap().as_ref(), "spectrum {i}: intensity");
        // The decoy decodes as the secondary array it is declared to be: intensity as f64.
        let gate = y.iter().find(|(k, _)| format!("{k:?}").contains("opt_gate")).map(|(_, v)| v.to_f64().unwrap().to_vec())
            .unwrap_or_else(|| panic!("spectrum {i}: the opt_gate secondary array is missing"));
        let want: Vec<f64> = x.intensities().unwrap().iter().map(|v| *v as f64).collect();
        assert_eq!(gate, want, "spectrum {i}: opt_gate");
        range_query::expected(i, &x, None, &mut all);
    }
    assert!(!all.is_empty(), "the fixture has centroids");

    // An m/z window through the reordered, renamed bounds: the full read filtered in memory.
    let mut mzs: Vec<f64> = all.iter().map(|r| f64::from_bits(r.1)).collect();
    mzs.sort_by(|p, q| p.partial_cmp(q).unwrap());
    let window = (mzs[mzs.len() / 4], mzs[3 * mzs.len() / 4]);
    let mut want: Vec<_> = all.iter().copied().filter(|r| (window.0..=window.1).contains(&f64::from_bits(r.1))).collect();
    want.sort_by(|p, q| p.partial_cmp(q).unwrap());
    assert!(!want.is_empty() && want.len() < all.len());
    let everything = SimpleInterval::new(-1.0, 1.0e9);
    let (it, _) = b.query_peaks(everything, Some(SimpleInterval::new(window.0, window.1)), None, None).unwrap();
    assert_eq!(range_query::rows(it), want, "m/z window over the mutated facet");

    // The CLI export reads through the same paths.
    let (mzml_a, mzml_b) = (dir.join("a.mzML"), dir.join("b.mzML"));
    cli(&[original.as_os_str(), "-o".as_ref(), mzml_a.as_os_str()]);
    cli(&[mutated.as_os_str(), "-o".as_ref(), mzml_b.as_os_str()]);
    let (pa, pb) = (mzml_points(&mzml_a), mzml_points(&mzml_b));
    assert!(pa.iter().any(|(m, _)| !m.is_empty()));
    assert_eq!(pa, pb, "the mzML exports differ");
    let _ = std::fs::remove_dir_all(&dir);
}
