//! Draft 6 MUST: `list` ≡ `large_list`, `string` ≡ `large_string`, `binary` ≡ `large_binary`. This
//! converter writes the 64-bit-offset forms; a third-party writer may store any of them with 32-bit
//! offsets. Each test converts a fixture, rewrites EVERY Parquet member of the archive in its
//! small-offset form (same values, field names, field and footer metadata), and runs the real CLI
//! and reader on both archives: the answers must be the same. Before this file:
//!
//!   * the mzML export panicked on the narrowed archive (`AuxiliaryArrayVisitor` viewed the
//!     chromatogram's auxiliary arrays as `large_list` / `large_string` only);
//!   * `--rt` refused it (`auxiliary_arrays is List…, not a large list`);
//!   * an m/z range query over a narrowed chunk facet panicked (`as_list::<i64>`).

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::datatypes::{DataType, Field, Schema};
use mzdata::mzpeaks::coordinate::SimpleInterval;
use mzpeak_prototyping::MzPeakReader;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

#[path = "common/range_query.rs"]
#[allow(dead_code)]
mod range_query;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const CENTROIDS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny_centroid_only.mzML");
/// The fixture's SIC, turned into a pressure trace: stored as the chromatogram's auxiliary array.
const SIC_TYPE: &str = "<cvParam cvRef=\"MS\" accession=\"MS:1000627\" name=\"selected ion current chromatogram\" value=\"\"/>";
const PRESSURE_TYPE: &str = "<cvParam cvRef=\"MS\" accession=\"MS:1003019\" name=\"pressure chromatogram\" value=\"\"/>";
const SIC_COUNTS: &str = "<cvParam cvRef=\"MS\" accession=\"MS:1000515\" name=\"intensity array\" value=\"\" unitCvRef=\"MS\" unitAccession=\"MS:1000131\" unitName=\"number of counts\"/>\n              <binary>AAAAAAAAJEAAAAAAAAAiQ";
const COUNTS_UNIT: &str = "unitCvRef=\"MS\" unitAccession=\"MS:1000131\" unitName=\"number of counts\"";
const PASCAL: &str = "unitCvRef=\"UO\" unitAccession=\"UO:0000110\" unitName=\"pascal\"";

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-d6-widths-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn mzpc(input: &Path, output: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--force")
        .args(extra)
        .output()
        .expect("failed to run mzpeak-convert")
}

fn ok(r: &Output, what: &str) {
    assert!(r.status.success(), "{what}: exit {:?}; stderr:\n{}", r.status.code(), String::from_utf8_lossy(&r.stderr));
}

/// `dt` with every list, string and binary at any depth in its 32-bit-offset form.
fn narrow(dt: &DataType) -> DataType {
    let field = |f: &Arc<Field>| Arc::new(f.as_ref().clone().with_data_type(narrow(f.data_type())));
    match dt {
        DataType::List(f) | DataType::LargeList(f) => DataType::List(field(f)),
        DataType::LargeUtf8 => DataType::Utf8,
        DataType::LargeBinary => DataType::Binary,
        DataType::Struct(fs) => DataType::Struct(fs.iter().map(field).collect()),
        other => other.clone(),
    }
}

/// `dt` with every list, string and binary at any depth in its 64-bit-offset form.
fn widen(dt: &DataType) -> DataType {
    let field = |f: &Arc<Field>| Arc::new(f.as_ref().clone().with_data_type(widen(f.data_type())));
    match dt {
        DataType::List(f) | DataType::LargeList(f) => DataType::LargeList(field(f)),
        DataType::Utf8 => DataType::LargeUtf8,
        DataType::Binary => DataType::LargeBinary,
        DataType::Struct(fs) => DataType::Struct(fs.iter().map(field).collect()),
        other => other.clone(),
    }
}

fn members(archive: &Path) -> Vec<String> {
    let zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    zip.file_names().map(str::to_string).collect()
}

fn member(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut v = Vec::new();
    zip.by_name(name).unwrap().read_to_end(&mut v).unwrap();
    v
}

/// A Parquet member: its arrow schema, all its rows, and its footer key-value metadata.
fn table(bytes: Vec<u8>) -> (Arc<Schema>, RecordBatch, Vec<KeyValue>) {
    let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
    let kv = b.metadata().file_metadata().key_value_metadata().cloned().unwrap_or_default();
    let schema = b.schema().clone();
    let batches: Vec<_> = b.build().unwrap().map(Result::unwrap).collect();
    (schema.clone(), arrow::compute::concat_batches(&schema, &batches).unwrap(), kv)
}

/// `batch` cast column by column to `schema` (same field names and metadata).
fn cast_to(batch: &RecordBatch, schema: &Arc<Schema>) -> RecordBatch {
    let cols = batch.columns().iter().zip(schema.fields()).map(|(c, f)| arrow::compute::cast(c, f.data_type()).unwrap()).collect();
    RecordBatch::try_new(schema.clone(), cols).unwrap()
}

fn with_types(schema: &Schema, map: fn(&DataType) -> DataType) -> Arc<Schema> {
    let fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone().with_data_type(map(f.data_type()))).collect();
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

/// `src` with every Parquet member rewritten in its 32-bit-offset form, as `dst`. Returns how many
/// members had a 64-bit-offset type to narrow, so a test cannot pass on an archive without one.
fn narrow_archive(src: &Path, dst: &Path) -> usize {
    let mut zin = zip::ZipArchive::new(File::open(src).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(File::create(dst).unwrap());
    let mut narrowed = 0;
    for i in 0..zin.len() {
        let mut entry = zin.by_index(i).unwrap();
        if !entry.name().ends_with(".parquet") {
            zout.raw_copy_file(entry).unwrap();
            continue;
        }
        let name = entry.name().to_string();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        drop(entry);
        let (schema, batch, kv) = table(bytes);
        let small = with_types(&schema, narrow);
        narrowed += usize::from(small != schema);
        let kv: Vec<KeyValue> = kv.into_iter().filter(|kv| kv.key != "ARROW:schema").collect();
        let props = WriterProperties::builder().set_key_value_metadata(Some(kv)).build();
        let mut out = Vec::new();
        let mut w = ArrowWriter::try_new(&mut out, small.clone(), Some(props)).unwrap();
        w.write(&cast_to(&batch, &small)).unwrap();
        w.close().unwrap();
        zout.start_file(name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
        zout.write_all(&out).unwrap();
    }
    zout.finish().unwrap();
    narrowed
}

/// Every Parquet member of `narrow_out` holds what `wide_out`'s does, and in types equivalent to
/// those `narrow_in` stored: a facet the rewrite copies keeps its 32-bit types, one it re-encodes
/// may take the 64-bit form. The auxiliary arrays, cut in place, keep their own field exactly.
fn assert_same_archive(wide_out: &Path, narrow_out: &Path, narrow_in: &Path, what: &str) {
    let mut names = members(narrow_out);
    names.sort();
    let mut wide_names = members(wide_out);
    wide_names.sort();
    assert_eq!(names, wide_names, "{what}: members");
    let stored: HashMap<String, Arc<Schema>> = members(narrow_in)
        .into_iter()
        .filter(|n| n.ends_with(".parquet"))
        .map(|n| (n.clone(), table(member(narrow_in, &n)).0))
        .collect();
    for name in names.iter().filter(|n| n.ends_with(".parquet")) {
        let (wide_schema, wide, wide_kv) = table(member(wide_out, name));
        let (schema, narrow, kv) = table(member(narrow_out, name));
        if let Some(stored) = stored.get(name) {
            assert!(with_types(&schema, widen).fields() == with_types(stored, widen).fields(), "{what}: {name} changed its fields");
        }
        if let (Ok(a), Some(s)) = (schema.field_with_name("auxiliary_arrays"), stored.get(name)) {
            assert_eq!(a, s.field_with_name("auxiliary_arrays").unwrap(), "{what}: {name} auxiliary_arrays field");
        }
        assert_eq!(cast_to(&narrow, &wide_schema), wide, "{what}: {name} rows");
        let counts = |kv: &[KeyValue]| -> Vec<(String, Option<String>)> {
            let mut v: Vec<_> = kv.iter().filter(|kv| kv.key != "ARROW:schema").map(|kv| (kv.key.clone(), kv.value.clone())).collect();
            v.sort();
            v
        };
        assert_eq!(counts(&kv), counts(&wide_kv), "{what}: {name} footer");
    }
}

fn pressure_fixture(dir: &Path) -> PathBuf {
    let text = std::fs::read_to_string(TINY).unwrap();
    assert!(text.contains(SIC_TYPE) && text.contains(SIC_COUNTS), "fixture drifted");
    let text = text.replace(SIC_TYPE, PRESSURE_TYPE).replace(SIC_COUNTS, &SIC_COUNTS.replace(COUNTS_UNIT, PASCAL));
    let path = dir.join("pressure.mzML");
    std::fs::write(&path, text).unwrap();
    path
}

/// The rewrite and both exports read a narrowed archive as the archive it came from: `--rt` cuts the
/// auxiliary arrays in their own field, `--ms-level` drops the references to spectra it drops.
#[test]
fn a_small_offset_archive_rewrites_and_exports_as_its_source() {
    let dir = scratch("cli");
    let wide = dir.join("wide/src.mzpeak");
    let small = dir.join("small/src.mzpeak");
    std::fs::create_dir_all(wide.parent().unwrap()).unwrap();
    std::fs::create_dir_all(small.parent().unwrap()).unwrap();
    ok(&mzpc(&pressure_fixture(&dir), &wide, &[]), "convert");
    assert!(narrow_archive(&wide, &small) >= 3, "the archive must have 64-bit-offset types to narrow");
    let (schema, _, _) = table(member(&small, "chromatograms_metadata.parquet"));
    assert!(
        matches!(schema.field_with_name("auxiliary_arrays").unwrap().data_type(), DataType::List(_)),
        "the fixture's chromatograms carry an auxiliary-array list"
    );

    // mzML export: the same document, but for the source file each names.
    let export = |archive: &Path| -> String {
        let out = archive.with_extension("mzML");
        ok(&mzpc(archive, &out, &[]), &format!("export {}", archive.display()));
        let text = std::fs::read_to_string(out).unwrap();
        text[text.find("<run ").unwrap()..text.find("</run>").unwrap()].to_string()
    };
    let exported = export(&wide);
    assert!(exported.contains("name=\"pressure array\" unitCvRef=\"UO\" unitAccession=\"UO:0000110\""), "the trace is exported");
    assert_eq!(export(&small), exported, "mzML export");

    // The time window cuts the chromatograms (and their auxiliary arrays); the level drops MS1
    // spectra the MS2 spectra name as their precursors.
    for (args, tag) in [(&["--rt", "0-0.05"][..], "rt"), (&["--ms-level", "2"][..], "ms2")] {
        let (wide_out, small_out) = (dir.join(format!("wide/{tag}.mzpeak")), dir.join(format!("small/{tag}.mzpeak")));
        let (w, s) = (mzpc(&wide, &wide_out, args), mzpc(&small, &small_out, args));
        ok(&w, &format!("{tag} wide"));
        ok(&s, &format!("{tag} small"));
        assert_same_archive(&wide_out, &small_out, &small, tag);
        let warnings = |o: &Output| String::from_utf8_lossy(&o.stderr).lines().filter(|l| l.contains("WARN") || l.contains("warning")).count();
        assert_eq!(warnings(&s), warnings(&w), "{tag}: the same warnings; small:\n{}", String::from_utf8_lossy(&s.stderr));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An m/z window over a narrowed chunk facet returns what it returns over the source.
#[test]
fn an_mz_window_over_a_small_offset_chunk_facet_matches_its_source() {
    let dir = scratch("range");
    let wide = dir.join("wide.mzpeak");
    let small = dir.join("small.mzpeak");
    ok(&mzpc(Path::new(CENTROIDS), &wide, &["--no-numpress", "--no-mz-lattice"]), "convert");
    assert!(narrow_archive(&wide, &small) > 0);
    let rows = |archive: &Path, window: Option<(f64, f64)>| {
        let mut reader = MzPeakReader::new(archive).unwrap();
        let (it, _) = reader.query_peaks(SimpleInterval::new(-1.0, 1.0e9), window.map(|(lo, hi)| SimpleInterval::new(lo, hi)), None, None).unwrap();
        range_query::rows(it)
    };
    let all = rows(&wide, None);
    assert!(!all.is_empty(), "the fixture has centroids");
    let mut mzs: Vec<f64> = all.iter().map(|r| f64::from_bits(r.1)).collect();
    mzs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    // The middle half of the observed m/z, so the window cuts through chunks.
    let window = Some((mzs[mzs.len() / 4], mzs[3 * mzs.len() / 4]));
    let want = rows(&wide, window);
    assert!(!want.is_empty() && want.len() < all.len());
    assert_eq!(rows(&small, None), all);
    assert_eq!(rows(&small, window), want);
    // The full read, spectrum by spectrum.
    let (mut w, mut s) = (MzPeakReader::new(&wide).unwrap(), MzPeakReader::new(&small).unwrap());
    for i in 0..w.len() as u64 {
        let arrays = |r: &mut MzPeakReader| r.get_spectrum_peak_arrays_for(i).unwrap().map(|a| (a.mzs().unwrap().to_vec(), a.intensities().unwrap().to_vec()));
        assert_eq!(arrays(&mut s), arrays(&mut w), "spectrum {i}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
