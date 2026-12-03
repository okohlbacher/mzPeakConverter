//! Draft 6 SHOULDs the mzPeakValidator v0.10.0 corpus run still warned about (issue #4): term names
//! of an older vocabulary release (param.md:14), the input mzML missing from the source files
//! (file_description.md:17-20), the MS level of a precursor outside the archive (spectra.md:287-289),
//! the nativeID format and checksum of a source file (spectra.md:96-99, file_description.md:15), and
//! the ion mobility frame representation of a PASEF-style peak list (spectra.md:16-19).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use arrow::array::{Array, AsArray};
use arrow::datatypes::DataType;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
const PASEF: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pasef_combineims_centroid.pwiz.mzML");

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-should-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `src` with each `(from, to)` replaced, written as `name` into `dir`.
fn edited_fixture(dir: &Path, src: &str, name: &str, edits: &[(&str, &str)]) -> PathBuf {
    let mut text = std::fs::read_to_string(Path::new(FIXTURES).join(src)).unwrap();
    for (from, to) in edits {
        assert!(text.contains(from), "{src} no longer holds {from:?}");
        text = text.replace(from, to);
    }
    let out = dir.join(name);
    std::fs::write(&out, text).unwrap();
    out
}

fn convert(input: &Path, dir: &Path) -> PathBuf {
    let out = dir.join("out.mzpeak");
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).arg(input).arg("-o").arg(&out).arg("--force").output().unwrap();
    assert!(r.status.success(), "conversion of {} failed:\n{}", input.display(), String::from_utf8_lossy(&r.stderr));
    out
}

fn metadata(archive: &Path) -> Value {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let index: Value = serde_json::from_reader(zip.by_name("mzpeak_index.json").unwrap()).unwrap();
    index["metadata"].clone()
}

fn member(archive: &Path, name: &str) -> Vec<arrow::array::RecordBatch> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let extracted = archive.with_file_name(name);
    std::io::copy(&mut zip.by_name(name).unwrap(), &mut File::create(&extracted).unwrap()).unwrap();
    let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&extracted).unwrap()).unwrap().build().unwrap();
    reader.map(Result::unwrap).collect()
}

/// `(accession, name)` of every entry of the `parameters` column, row by row.
fn parameters(archive: &Path, name: &str) -> Vec<Vec<(Option<String>, String)>> {
    let mut rows = Vec::new();
    for batch in member(archive, name) {
        let params = batch.column_by_name("parameters").unwrap().as_list::<i64>();
        for row in 0..params.len() {
            let items = params.value(row);
            let items = items.as_struct();
            let acc = arrow::compute::cast(items.column_by_name("accession").unwrap(), &DataType::Utf8).unwrap();
            let acc = acc.as_string::<i32>();
            let names = arrow::compute::cast(items.column_by_name("name").unwrap(), &DataType::Utf8).unwrap();
            let names = names.as_string::<i32>();
            rows.push((0..acc.len()).map(|i| (acc.is_valid(i).then(|| acc.value(i).to_string()), names.value(i).to_string())).collect());
        }
    }
    rows
}

fn source_file<'a>(md: &'a Value, name: &str) -> &'a Value {
    md["file_description"]["source_files"].as_array().unwrap().iter().find(|sf| sf["name"] == name).unwrap_or_else(|| panic!("no source file {name}: {md:#}"))
}

fn param<'a>(sf: &'a Value, accession: &str) -> Option<&'a Value> {
    sf["parameters"].as_array().unwrap().iter().find(|p| p["accession"] == accession)
}

#[test]
fn names_of_an_older_release_are_written_as_the_current_ones() {
    let dir = tmp("names");
    // tiny states `ABI WIFF file` (MS:1000562) on a source file; a spectrum gets `offset voltage`.
    let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "in.mzML", &[(
        r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="2"/>"#,
        r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="2"/>
          <cvParam cvRef="MS" accession="MS:1001879" name="offset voltage" value="5"/>"#,
    )]);
    let archive = convert(&input, &dir);
    let md = metadata(&archive);
    assert_eq!(param(source_file(&md, "tiny.wiff"), "MS:1000562").unwrap()["name"], "ABI WIFF format");
    let rows = parameters(&archive, "spectra_metadata.parquet");
    let names: Vec<_> = rows.iter().flatten().filter(|(a, _)| a.as_deref() == Some("MS:1001879")).map(|(_, n)| n.as_str()).collect();
    assert_eq!(names, ["source offset voltage"]);
    use mzpeak_prototyping::param::current_cv_name;
    assert_eq!(current_cv_name(&mzdata::curie!(IMS:1000046), "pixel size x").as_deref(), Some("pixel size (x)"));
    assert_eq!(current_cv_name(&mzdata::curie!(MS:1000563), "thermo raw FORMAT"), None, "ASCII case is not a rename");
    assert_eq!(current_cv_name(&mzdata::curie!(MS:1000563), "Thermo RAW file").as_deref(), Some("Thermo RAW format"));
    assert_eq!(current_cv_name(&mzdata::curie!(MS:1000639), "Thermo Exactive Orbitrap"), None, "an instrument model keeps the input's name");
}

#[test]
fn an_mzml_that_lists_its_sources_is_listed_after_them() {
    let dir = tmp("derived");
    let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "tiny.mzML", &[]);
    let md = metadata(&convert(&input, &dir));
    let files = md["file_description"]["source_files"].as_array().unwrap();
    let last = files.last().unwrap();
    assert_eq!(last["name"], "tiny.mzML", "{md:#}");
    assert_eq!(param(last, "MS:1000584").unwrap()["name"], "mzML format");
    assert_eq!(param(last, "MS:1000569").unwrap()["value"].as_str().map(str::len), Some(40));
    assert_eq!(md["run"]["default_source_file_id"], files[0]["id"], "the raw file stays the default");
}

#[test]
fn an_unlinked_precursor_states_its_ms_level() {
    let dir = tmp("ms-level");
    let input = edited_fixture(&dir, "no_selected_ion_mz.mzML", "in.mzML", &[]);
    let archive = convert(&input, &dir);
    let mut levels = Vec::new();
    for batch in member(&archive, "spectra_metadata_precursors.parquet") {
        let link = batch.column_by_name("precursor_index").unwrap();
        let level = batch.column_by_name("ms_level").expect("ms_level column").as_primitive::<arrow::datatypes::UInt8Type>();
        for row in 0..batch.num_rows() {
            levels.push((link.is_null(row), level.is_valid(row).then(|| level.value(row))));
        }
    }
    assert!(!levels.is_empty());
    assert!(levels.iter().all(|&(unlinked, level)| !unlinked || level == Some(1)), "{levels:?}");
}

#[test]
fn the_default_source_file_states_the_id_format_and_a_local_checksum() {
    let dir = tmp("native-id");
    // no_selected_ion_mz lists no source file and its ids are `scan=N`; tiny names `tiny1.yep`,
    // here without its SHA-1, and a file of that name lies beside the input.
    let input = edited_fixture(&dir, "no_selected_ion_mz.mzML", "in.mzML", &[]);
    let md = metadata(&convert(&input, &dir));
    let sf = source_file(&md, "in.mzML");
    assert_eq!(md["run"]["default_source_file_id"], sf["id"]);
    assert_eq!(param(sf, "MS:1000776").unwrap()["name"], "scan number only nativeID format");

    let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "tiny.mzML", &[(
        r#"<cvParam cvRef="MS" accession="MS:1000569" name="SHA-1" value="1234567890123456789012345678901234567890"/>"#,
        "",
    )]);
    std::fs::write(dir.join("tiny1.yep"), "x").unwrap();
    let md = metadata(&convert(&input, &dir));
    let yep = source_file(&md, "tiny1.yep");
    assert_eq!(param(yep, "MS:1000569").unwrap()["value"], "11f6ad8ec52a2984abaafd7c3b516503785c2072", "{yep:#}");
    assert!(param(source_file(&md, "tiny.wiff"), "MS:1000569").unwrap()["value"].as_str().unwrap().starts_with("2345"), "a stated checksum stays");

    use mzpeak_prototyping::param::native_id_format;
    assert_eq!(native_id_format(["controllerType=0 controllerNumber=1 scan=7"]), Some((1000768, "Thermo nativeID format")));
    assert_eq!(native_id_format(["scan=1", "spectrum=2"]), None, "mixed formats state none");
    assert_eq!(native_id_format(["scan=x"]), None);
}

#[test]
fn a_pasef_peak_list_states_its_ion_mobility_frame() {
    let dir = tmp("frame");
    let archive = convert(Path::new(PASEF), &dir);
    let rows = parameters(&archive, "spectra_metadata.parquet");
    assert!(!rows.is_empty());
    for (row, params) in rows.iter().enumerate() {
        let frames: Vec<_> = params.iter().filter(|(a, _)| a.as_deref() == Some("MS:1003440")).collect();
        assert_eq!(frames.len(), 1, "row {row}: {params:?}");
        assert_eq!(frames[0].1, "ion mobility profile frame");
    }
}

#[test]
fn a_bare_custom_software_term_takes_the_software_id_as_its_name() {
    use mzdata::params::{Param, ParamDescribed};
    let mut sw = mzdata::meta::Software::new("TMC".into(), "1.0".into(), vec![]);
    sw.add_param(Param::builder().name("custom unreleased software tool").curie(mzdata::curie!(MS:1000799)).build());
    let out = mzpeak_prototyping::param::Software::from(&sw);
    let custom: Vec<_> = out.parameters.iter().filter(|p| p.accession == Some(mzdata::curie!(MS:1000799))).collect();
    assert_eq!(custom.len(), 1);
    assert_eq!(custom[0].value, serde_json::json!("TMC"));
}
