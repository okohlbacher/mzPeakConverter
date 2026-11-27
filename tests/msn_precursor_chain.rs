//! Draft 6, `spectra_metadata_precursors`: "When higher MSn is done, the writer MUST replicate the
//! chain of selected ions from previous MS levels using the same `source_index` but each previous MS
//! level's `precursor_index`", in descending MS level order. An MS3 spectrum therefore owns two
//! precursor rows (and two selected-ion rows): one pointing at its MS2, one at that MS2's MS1. Reading
//! the archive back and writing it again must not replicate the chain a second time.
//!
//! The fixture is the review's `ms3.mzML`: `tiny.pwiz.1.1.mzML` plus an MS3 (index 4, `scan=23`) whose
//! precursor is the MS2 `scan=20` (index 1), selected ion 220.0; scan=20's precursor is the MS1 `scan=19`.

use arrow::array::{Array, Float64Array, RecordBatch, UInt64Array};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");

/// `tiny.pwiz.1.1.mzML` with an MS3 spectrum appended: a copy of the MS2 `scan=20` renamed `scan=23`,
/// at level 3, isolated from `scan=20`, selected ion 220.0 (the review repro, byte for byte in content).
fn ms3_fixture(dir: &Path) -> PathBuf {
    let tiny = std::fs::read_to_string(TINY).unwrap();
    let start = tiny.find(r#"<spectrum index="1" id="scan=20""#).unwrap();
    let ms2 = &tiny[start..start + tiny[start..].find("</spectrum>").unwrap() + "</spectrum>".len()];
    let ms3 = ms2
        .replace(r#"index="1" id="scan=20""#, r#"index="4" id="scan=23""#)
        .replace(r#"name="ms level" value="2""#, r#"name="ms level" value="3""#)
        .replace(r#"spectrumRef="scan=19""#, r#"spectrumRef="scan=20""#)
        .replace(r#"value="445.33999999999997""#, r#"value="220.0""#);
    assert_ne!(ms2, ms3);
    // Drop the indexedmzML wrapper: its offsets would hide the appended spectrum (the repro has none).
    let body = &tiny[tiny.find("<mzML").unwrap()..tiny.find("</mzML>").unwrap() + "</mzML>".len()];
    let xml = body
        .replace(r#"<spectrumList count="4""#, r#"<spectrumList count="5""#)
        .replace("</spectrumList>", &format!("{ms3}\n</spectrumList>"));
    let p = dir.join("ms3.mzML");
    std::fs::write(&p, xml).unwrap();
    p
}

fn run(input: &Path, output: &Path) {
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--force")
        .output()
        .expect("failed to run mzpeak-convert");
    assert!(r.status.success(), "{} -> {} failed:\n{}", input.display(), output.display(), String::from_utf8_lossy(&r.stderr));
}

fn table(archive: &Path, name: &str) -> RecordBatch {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut v = Vec::new();
    zip.by_name(name).unwrap_or_else(|_| panic!("{name} missing")).read_to_end(&mut v).unwrap();
    let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(v)).unwrap();
    let schema = b.schema().clone();
    let batches: Vec<_> = b.build().unwrap().map(Result::unwrap).collect();
    arrow::compute::concat_batches(&schema, &batches).unwrap()
}

fn u64s(t: &RecordBatch, col: &str) -> Vec<Option<u64>> {
    let c = arrow::compute::cast(t.column_by_name(col).unwrap(), &arrow::datatypes::DataType::UInt64).unwrap();
    UInt64Array::from(c.to_data()).iter().collect()
}

/// (source_index, precursor_index) of every precursor row, and (source_index, precursor_index, m/z)
/// of every selected-ion row, in stored order.
fn rows(archive: &Path) -> (Vec<(Option<u64>, Option<u64>)>, Vec<(Option<u64>, Option<u64>, Option<f64>)>) {
    let p = table(archive, "spectra_metadata_precursors.parquet");
    let s = table(archive, "spectra_metadata_selected_ions.parquet");
    let mz_col = s
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .find(|n| n.contains("MS_1000744") || n == "selected_ion_mz")
        .unwrap_or_else(|| panic!("no selected ion m/z column in {:?}", s.schema()));
    let mz = Float64Array::from(arrow::compute::cast(s.column_by_name(&mz_col).unwrap(), &arrow::datatypes::DataType::Float64).unwrap().to_data());
    let pr = u64s(&p, "source_index").into_iter().zip(u64s(&p, "precursor_index")).filter(|(s, _)| s.is_some()).collect();
    let si = u64s(&s, "source_index")
        .into_iter()
        .zip(u64s(&s, "precursor_index"))
        .zip(mz.iter())
        .filter(|((s, _), _)| s.is_some())
        .map(|((a, b), c)| (a, b, c))
        .collect();
    (pr, si)
}

#[test]
fn ms3_replicates_the_precursor_chain_once() {
    let dir = std::env::temp_dir().join(format!("mzpc-msn-chain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = ms3_fixture(&dir);
    let a = dir.join("a.mzpeak");
    run(&src, &a);

    // Physical rows: the MS2 (1) points at its MS1 (0); the MS3 (4) points at its MS2 (1) first, then
    // carries the MS2's own row again under its own source_index, pointing at the MS1 (0).
    let want_p = vec![(Some(1), Some(0)), (Some(4), Some(1)), (Some(4), Some(0))];
    let want_s = vec![(Some(1), Some(0), Some(445.34)), (Some(4), Some(1), Some(220.0)), (Some(4), Some(0), Some(445.34))];
    let (p, s) = rows(&a);
    assert_eq!(p, want_p, "precursor rows (source_index, precursor_index)");
    assert_eq!(s.len(), want_s.len(), "selected-ion rows: {s:?}");
    for (got, want) in s.iter().zip(&want_s) {
        assert_eq!((got.0, got.1), (want.0, want.1), "selected-ion rows: {s:?}");
        assert!((got.2.unwrap() - want.2.unwrap()).abs() < 1e-6, "selected-ion m/z: {s:?}");
    }

    // Read back: the MS3 states both levels, its own MS2 first.
    let back = dir.join("back.mzML");
    run(&a, &back);
    let xml = std::fs::read_to_string(&back).unwrap();
    let ms3 = &xml[xml.find(r#"id="scan=23""#).expect("MS3 missing from the read-back")..];
    let ms3 = &ms3[..ms3.find("</spectrum>").unwrap()];
    let refs: Vec<&str> = ms3.split(r#"<precursor spectrumRef=""#).skip(1).map(|r| &r[..r.find('"').unwrap()]).collect();
    assert_eq!(refs, ["scan=20", "scan=19"], "MS3 precursors on read-back:\n{ms3}");

    // Re-import, from the read-back mzML and from the archive itself: the chain stays one chain.
    for (name, input) in [("b.mzpeak", &back), ("c.mzpeak", &a)] {
        let out = dir.join(name);
        run(input, &out);
        let (p2, s2) = rows(&out);
        assert_eq!(p2, want_p, "{name}: precursor rows doubled or lost on re-import");
        assert_eq!(s2.len(), want_s.len(), "{name}: selected-ion rows doubled or lost on re-import: {s2:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
