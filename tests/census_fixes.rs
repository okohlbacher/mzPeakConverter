//! What the mzPeakValidator corpus census of 2026-12-03 asked of the converter
//! (`HANDOFF-corpus-census-converter.md`): every chromatogram row typed, an untyped device trace kept
//! in a proprietary member instead (`chromatogram_must`); the MS level a source states for a
//! precursor outside the archive (`precursor_ms_level_when_unlinked`); a scan's reference to an
//! external spectrum as a USI (`external_spectrum_usi`); an obsolete PSI-MS term without
//! replacement as a user parameter (`cv_terms_exist`).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use arrow::array::{Array, AsArray, RecordBatch};
use arrow::datatypes::DataType;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-census-{}-{name}", std::process::id()));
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

fn run(args: &[&std::ffi::OsStr]) {
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).args(args).output().unwrap();
    assert!(r.status.success(), "mzpeak-convert {args:?} failed:\n{}", String::from_utf8_lossy(&r.stderr));
}

fn convert(input: &Path, dir: &Path) -> PathBuf {
    let out = dir.join("out.mzpeak");
    run(&[input.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()]);
    out
}

fn index(archive: &Path) -> Value {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    serde_json::from_reader(zip.by_name("mzpeak_index.json").unwrap()).unwrap()
}

fn member(archive: &Path, name: &str) -> Vec<RecordBatch> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let extracted = archive.with_file_name(name);
    std::io::copy(&mut zip.by_name(name).unwrap(), &mut File::create(&extracted).unwrap()).unwrap();
    ParquetRecordBatchReaderBuilder::try_new(File::open(&extracted).unwrap()).unwrap().build().unwrap().map(Result::unwrap).collect()
}

/// A column of a member as text, row by row (null as `None`).
fn strings(archive: &Path, name: &str, column: &str) -> Vec<Option<String>> {
    member(archive, name)
        .iter()
        .flat_map(|b| {
            let c = arrow::compute::cast(b.column_by_name(column).unwrap(), &DataType::Utf8).unwrap();
            let c = c.as_string::<i32>();
            (0..c.len()).map(|i| c.is_valid(i).then(|| c.value(i).to_string())).collect::<Vec<_>>()
        })
        .collect()
}

/// A Bruker HyStar solvent trace as ProteoWizard writes it (`Fraction A - [%]`, typed only as
/// MS:1000625 `chromatogram`, its values in percent) is no chromatogram of the archive: every row of
/// the facet is typed, the trace is in `vendor_device_traces.parquet` (proprietary) in minutes with
/// its unit, the archive declares the routing, and the mzML export writes it as a chromatogram again.
#[test]
fn an_untyped_trace_is_kept_beside_the_chromatograms_and_exported() {
    let dir = tmp("traces");
    let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "in.mzML", &[
        (r#"id="tic" defaultArrayLength="15""#, r#"id="Fraction A - [%]" defaultArrayLength="15""#),
        (
            r#"<cvParam cvRef="MS" accession="MS:1000235" name="total ion current chromatogram" value=""/>"#,
            r#"<cvParam cvRef="MS" accession="MS:1000625" name="chromatogram" value=""/>
          <userParam name="Instrument" value="Elute Pump"/>"#,
        ),
        (
            r#"unitAccession="MS:1000131" unitName="number of counts"/>
              <binary>AAAAAAAALkAA"#,
            r#"unitAccession="UO:0000187" unitName="percent"/>
              <binary>AAAAAAAALkAA"#,
        ),
    ]);
    let archive = convert(&input, &dir);
    let ids = strings(&archive, "chromatograms_metadata.parquet", "id");
    assert!(!ids.contains(&Some("Fraction A - [%]".into())), "{ids:?}");
    let types = strings(&archive, "chromatograms_metadata.parquet", "chromatogram_type");
    assert!(types.iter().all(Option::is_some), "every chromatogram row is typed: {ids:?} {types:?}");

    let md = index(&archive);
    let entry = md["files"].as_array().unwrap().iter().find(|f| f["name"] == "vendor_device_traces.parquet").expect("the member is listed");
    assert_eq!((entry["entity_type"].as_str(), entry["data_kind"].as_str()), (Some("proprietary"), Some("proprietary")));
    let applied: Vec<&str> = md["metadata"]["transformations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(applied.contains(&"chromatogram-untyped-to-proprietary"), "{applied:?}");

    let member_name = "vendor_device_traces.parquet";
    assert!(strings(&archive, member_name, "trace").iter().all(|t| t.as_deref() == Some("Fraction A - [%]")));
    assert!(strings(&archive, member_name, "source").iter().all(|t| t.as_deref() == Some("Elute Pump")));
    assert!(strings(&archive, member_name, "unit_accession").iter().all(|t| t.as_deref() == Some("UO:0000187")));
    let batches = member(&archive, member_name);
    let floats = |c: &str| -> Vec<f64> {
        batches.iter().flat_map(|b| b.column_by_name(c).unwrap().as_primitive::<arrow::datatypes::Float64Type>().values().to_vec()).collect()
    };
    assert_eq!(floats("time"), (0..15).map(|s| s as f64 / 60.0).collect::<Vec<_>>(), "seconds stored as minutes");
    assert_eq!(floats("value"), (1..=15).rev().map(f64::from).collect::<Vec<_>>());

    let mzml = dir.join("out.mzML");
    run(&[archive.as_os_str(), "--to".as_ref(), "mzml".as_ref(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()]);
    let text = std::fs::read_to_string(&mzml).unwrap();
    let at = text.find(r#"id="Fraction A - [%]""#).expect("the export writes the trace as a chromatogram");
    let element = &text[at..at + text[at..].find("</chromatogram>").unwrap()];
    assert!(element.contains(r#"accession="MS:1000625""#) && element.contains(r#"value="Elute Pump""#), "{element}");
    assert!(element.contains(r#"unitAccession="UO:0000187""#), "{element}");
}

/// ProteoWizard states the MS level of each precursor's spectrum (a `ms level` userParam in the
/// isolation window). An MS3 whose precursors are outside the file gets them in the precursor
/// table's `ms_level`: 2 and 1 here, where "one below the spectrum's" would give 2 for both.
#[test]
fn a_stated_precursor_level_is_written_for_an_unlinked_precursor() {
    let dir = tmp("levels");
    let input = edited_fixture(&dir, "two_precursors.mzML", "in.mzML", &[
        (
            r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="2"/>"#,
            r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="3"/>"#,
        ),
        (
            r#"<precursor spectrumRef="scan=19">
              <isolationWindow>
                <cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="445.30000000000001""#,
            r#"<precursor>
              <isolationWindow>
                <userParam name="ms level" value="2"/>
                <cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="445.30000000000001""#,
        ),
        (
            r#"<precursor spectrumRef="scan=19">
              <isolationWindow>
                <cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="645.29999999999995""#,
            r#"<precursor>
              <isolationWindow>
                <userParam name="ms level" value="1"/>
                <cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="645.29999999999995""#,
        ),
    ]);
    let archive = convert(&input, &dir);
    let levels = strings(&archive, "spectra_metadata_precursors.parquet", "ms_level");
    let linked = strings(&archive, "spectra_metadata_precursors.parquet", "precursor_index");
    let unlinked: Vec<_> = levels.iter().zip(&linked).filter(|(_, l)| l.is_none()).map(|(m, _)| m.clone()).collect();
    assert_eq!(unlinked, [Some("2".to_string()), Some("1".to_string())]);
    let names: Vec<_> = member(&archive, "spectra_metadata_precursors.parquet")
        .iter()
        .flat_map(|b| {
            let act = b.column_by_name("activation").unwrap().as_struct();
            let p = act.column_by_name("parameters").unwrap().as_list::<i64>();
            (0..p.len()).flat_map(|i| {
                let v = p.value(i);
                let n = arrow::compute::cast(v.as_struct().column_by_name("name").unwrap(), &DataType::Utf8).unwrap();
                (0..n.len()).map(|j| n.as_string::<i32>().value(j).to_string()).collect::<Vec<_>>()
            }).collect::<Vec<_>>()
        })
        .collect();
    assert!(!names.iter().any(|n| n.contains("ms level")), "the carried level is no parameter: {names:?}");
}

/// A scan's `spectrumRef` naming a spectrum of the raw file, not of the mzML (ProteoWizard's
/// combined timsTOF spectra), is written as a USI of an unpublished collection with the run's
/// default source file: `frame=1 scan=229` → `nativeId:1,229` (USI 1.0 §3.6.4). An obsolete term
/// without replacement (MS:1000095 `linear`) is a user parameter, on a scan and in the instrument
/// configuration alike.
#[test]
fn external_scan_references_become_usis_and_obsolete_terms_user_parameters() {
    let dir = tmp("usi");
    let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "in.mzML", &[
        (r#"<scan instrumentConfigurationRef="LCQ_x0020_Deca">"#, r#"<scan spectrumRef="frame=1 scan=229" instrumentConfigurationRef="LCQ_x0020_Deca">
              <cvParam cvRef="MS" accession="MS:1000095" name="linear" value=""/>"#),
        (
            r#"<cvParam cvRef="MS" accession="MS:1000082" name="quadrupole ion trap" value=""/>"#,
            r#"<cvParam cvRef="MS" accession="MS:1000082" name="quadrupole ion trap" value=""/>
            <cvParam cvRef="MS" accession="MS:1000843" name="wavelength" value="337" unitCvRef="UO" unitAccession="UO:0000018" unitName="nanometer"/>"#,
        ),
    ]);
    let archive = convert(&input, &dir);
    // tiny's fourth scan (of its third `<scan>` element's spectrum) states no reference.
    let refs: Vec<String> = strings(&archive, "spectra_metadata_scans.parquet", "spectrum_reference").into_iter().flatten().collect();
    assert_eq!(refs, vec!["mzspec:USI000000:tiny1.yep:nativeId:1,229"; 3]);
    let md = index(&archive);
    let applied: Vec<&str> = md["metadata"]["transformations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(applied.contains(&"mzml:external-spectrum-reference-as-usi"), "{applied:?}");

    let text = serde_json::to_string(&md).unwrap();
    assert!(!text.contains("MS:1000843") && !text.contains("MS:1000095"), "no obsolete term in the index");
    let wavelength = md["metadata"]["instrument_configuration_list"][0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["parameters"].as_array().unwrap())
        .find(|p| p["name"] == "wavelength")
        .expect("the wavelength is kept");
    assert_eq!((wavelength["accession"].is_null(), wavelength["unit"].as_str()), (true, Some("UO:0000018")), "{wavelength}");
    let batches = member(&archive, "spectra_metadata_scans.parquet");
    let mut linear = 0;
    for b in &batches {
        let p = b.column_by_name("parameters").unwrap().as_list::<i64>();
        for i in 0..p.len() {
            let v = p.value(i);
            let s = v.as_struct();
            let acc = arrow::compute::cast(s.column_by_name("accession").unwrap(), &DataType::Utf8).unwrap();
            let names = arrow::compute::cast(s.column_by_name("name").unwrap(), &DataType::Utf8).unwrap();
            for j in 0..acc.len() {
                assert_ne!(acc.as_string::<i32>().is_valid(j).then(|| acc.as_string::<i32>().value(j)), Some("MS:1000095"));
                if names.as_string::<i32>().value(j) == "linear" {
                    assert!(acc.is_null(j), "linear is a user parameter");
                    linear += 1;
                }
            }
        }
    }
    assert_eq!(linear, refs.len(), "every scan keeps its scan law");
}
