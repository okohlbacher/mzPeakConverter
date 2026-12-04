//! A scan that states no start time is stored with a null `scan_start_time`, and a spectrum's `time`
//! is the earliest time its scans state, null when none does (owner decision, 0.20).
//!
//! mzdata's model gives a scan without `MS:1000016` the time 0, and through 0.19 the archive stored
//! that 0 — as the scan's time and, from the first scan, as the spectrum's — so a reader could not
//! tell it from a measured 0. ProteoWizard's `combineIMS` mzMLs state the time on the first of each
//! spectrum's 25 scans only (`Hela_QC_PASEF_Slot1-first-6-frames-combineIMS-centroid`); an imzML
//! usually states none at all. A `scan start time` of 0 the source writes itself stays 0.
//!
//! The fixture: four MS1 spectra. `scan=1` states 0, `scan=2` states 1 min, `scan=3` sums three
//! scans that state 2 min, nothing (a `spectrumRef` scan, as combineIMS writes them) and 1.5 min,
//! `scan=4` states no time.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use arrow::array::{Array, Float64Array, RecordBatch, StructArray, UInt64Array};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mzpc-null-time-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn mzpc(input: &Path, output: &Path, extra: &[&str]) -> Output {
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--force")
        .args(extra)
        .output()
        .expect("failed to run mzpeak-convert");
    assert!(r.status.success(), "exit {:?}; stderr:\n{}", r.status.code(), String::from_utf8_lossy(&r.stderr));
    r
}

/// Two points, 64-bit, uncompressed: m/z 100, 200 and intensities 10, 20.
const MZ: &str = "AAAAAAAAWUAAAAAAAABpQA==";
const INTENSITY: &str = "AAAAAAAAJEAAAAAAAAA0QA==";

fn time(minutes: &str) -> String {
    format!(r#"<cvParam cvRef="MS" accession="MS:1000016" name="scan start time" value="{minutes}" unitCvRef="UO" unitAccession="UO:0000031" unitName="minute"/>"#)
}

fn spectrum(index: usize, scans: &[String], combination: &str) -> String {
    let scans: String = scans.iter().map(|s| format!("<scan instrumentConfigurationRef=\"IC1\"{s}</scan>\n")).collect();
    format!(
        r#"<spectrum index="{index}" id="scan={n}" defaultArrayLength="2">
<cvParam cvRef="MS" accession="MS:1000579" name="MS1 spectrum" value=""/>
<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="1"/>
<cvParam cvRef="MS" accession="MS:1000130" name="positive scan" value=""/>
<cvParam cvRef="MS" accession="MS:1000127" name="centroid spectrum" value=""/>
<scanList count="{count}">
<cvParam cvRef="MS" accession="{combination}" name="combination" value=""/>
{scans}</scanList>
<binaryDataArrayList count="2">
<binaryDataArray encodedLength="24"><cvParam cvRef="MS" accession="MS:1000523" name="64-bit float" value=""/><cvParam cvRef="MS" accession="MS:1000576" name="no compression" value=""/><cvParam cvRef="MS" accession="MS:1000514" name="m/z array" value="" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/><binary>{MZ}</binary></binaryDataArray>
<binaryDataArray encodedLength="24"><cvParam cvRef="MS" accession="MS:1000523" name="64-bit float" value=""/><cvParam cvRef="MS" accession="MS:1000576" name="no compression" value=""/><cvParam cvRef="MS" accession="MS:1000515" name="intensity array" value="" unitCvRef="MS" unitAccession="MS:1000131" unitName="number of detector counts"/><binary>{INTENSITY}</binary></binaryDataArray>
</binaryDataArrayList>
</spectrum>
"#,
        n = index + 1,
        count = scans.matches("<scan ").count(),
    )
}

fn fixture(dir: &Path) -> PathBuf {
    let single = |t: Option<&str>| vec![format!(">{}", t.map(time).unwrap_or_default())];
    let spectra = [
        spectrum(0, &single(Some("0")), "MS:1000795"),
        spectrum(1, &single(Some("1.0")), "MS:1000795"),
        spectrum(
            2,
            &[format!(">{}", time("2.0")), " spectrumRef=\"scan=1\">".to_string(), format!(">{}", time("1.5"))],
            "MS:1000571",
        ),
        spectrum(3, &single(None), "MS:1000795"),
    ];
    let doc = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<mzML xmlns="http://psi.hupo.org/ms/mzml" id="null_scan_time" version="1.1.0">
<cvList count="2">
<cv id="MS" fullName="Proteomics Standards Initiative Mass Spectrometry Ontology" version="4.1.0" URI="https://raw.githubusercontent.com/HUPO-PSI/psi-ms-CV/master/psi-ms.obo"/>
<cv id="UO" fullName="Unit Ontology" version="09:04:2014" URI="https://raw.githubusercontent.com/bio-ontology-research-group/unit-ontology/master/unit.obo"/>
</cvList>
<fileDescription><fileContent><cvParam cvRef="MS" accession="MS:1000579" name="MS1 spectrum" value=""/></fileContent></fileDescription>
<softwareList count="1"><software id="pwiz" version="3.0.26175"><cvParam cvRef="MS" accession="MS:1000615" name="ProteoWizard software" value=""/></software></softwareList>
<instrumentConfigurationList count="1"><instrumentConfiguration id="IC1"><cvParam cvRef="MS" accession="MS:1000031" name="instrument model" value=""/></instrumentConfiguration></instrumentConfigurationList>
<dataProcessingList count="1"><dataProcessing id="pwiz_conversion"><processingMethod order="0" softwareRef="pwiz"><cvParam cvRef="MS" accession="MS:1000544" name="Conversion to mzML" value=""/></processingMethod></dataProcessing></dataProcessingList>
<run id="null_scan_time" defaultInstrumentConfigurationRef="IC1">
<spectrumList count="4" defaultDataProcessingRef="pwiz_conversion">
{}</spectrumList>
</run>
</mzML>
"#,
        spectra.concat()
    );
    let path = dir.join("null_scan_time.mzML");
    std::fs::write(&path, doc).unwrap();
    path
}

fn member(archive: &Path, name: &str) -> Vec<RecordBatch> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut bytes = Vec::new();
    std::io::copy(&mut zip.by_name(name).unwrap(), &mut bytes).unwrap();
    ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap().build().unwrap().map(|b| b.unwrap()).collect()
}

fn floats(batches: &[RecordBatch], column: &str) -> Vec<Option<f64>> {
    batches
        .iter()
        .flat_map(|b| {
            let c = b.column_by_name(column).unwrap().as_any().downcast_ref::<Float64Array>().unwrap();
            (0..c.len()).map(|i| c.is_valid(i).then(|| c.value(i))).collect::<Vec<_>>()
        })
        .collect()
}

/// `time` of each spectrum and `scan_start_time` of each scan.
fn times(archive: &Path) -> (Vec<Option<f64>>, Vec<Option<f64>>) {
    (floats(&member(archive, "spectra_metadata.parquet"), "time"), floats(&member(archive, "spectra_metadata_scans.parquet"), "scan_start_time"))
}

/// Each chromatogram's stored times.
fn chromatogram_times(archive: &Path) -> std::collections::BTreeMap<u64, Vec<f64>> {
    let mut out = std::collections::BTreeMap::<u64, Vec<f64>>::new();
    for batch in member(archive, "chromatograms_data.parquet") {
        let point = batch.column_by_name("point").unwrap().as_any().downcast_ref::<StructArray>().unwrap();
        let index = point.column_by_name("chromatogram_index").unwrap().as_any().downcast_ref::<UInt64Array>().unwrap();
        let time = point.column_by_name("time").unwrap().as_any().downcast_ref::<Float64Array>().unwrap();
        for r in 0..index.len() {
            out.entry(index.value(r)).or_default().push(time.value(r));
        }
    }
    out
}

const SPECTRUM_TIMES: [Option<f64>; 4] = [Some(0.0), Some(1.0), Some(1.5), None];
const SCAN_TIMES: [Option<f64>; 6] = [Some(0.0), Some(1.0), Some(2.0), None, Some(1.5), None];

#[test]
fn a_scan_that_states_no_time_is_stored_null() {
    let dir = scratch("convert");
    let archive = dir.join("a.mzpeak");
    let r = mzpc(&fixture(&dir), &archive, &[]);
    let (spectra, scans) = times(&archive);
    assert_eq!(spectra, SPECTRUM_TIMES, "the earliest stated time; null when none is stated");
    assert_eq!(scans, SCAN_TIMES, "a stated 0 stays 0");
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains("2 scan(s) state no scan start time"), "{stderr}");
    // The synthesized TIC and base-peak chromatograms: a point for each spectrum that states a time.
    let chroms = chromatogram_times(&archive);
    assert_eq!(chroms.len(), 2, "{chroms:?}");
    for t in chroms.values() {
        assert_eq!(t, &[0.0, 1.0, 1.5]);
    }
}

/// mzML → mzPeak → mzML → mzPeak: the export states no `scan start time` where the archive holds
/// null, and the archive converted from it holds null there again.
#[test]
fn unstated_survives_the_mzml_round_trip() {
    let dir = scratch("roundtrip");
    let archive = dir.join("a.mzpeak");
    mzpc(&fixture(&dir), &archive, &[]);
    let mzml = dir.join("a.mzML");
    mzpc(&archive, &mzml, &[]);
    let text = std::fs::read_to_string(&mzml).unwrap();
    assert_eq!(text.matches("MS:1000016").count(), 4, "the four stated times only");
    assert!(!text.contains("NaN"));
    let unstated = &text[text.find("id=\"scan=4\"").unwrap()..];
    let unstated = &unstated[..unstated.find("</spectrum>").unwrap()];
    assert!(!unstated.contains("MS:1000016"), "{unstated}");
    let again = dir.join("b.mzpeak");
    mzpc(&mzml, &again, &[]);
    let (spectra, scans) = times(&again);
    assert_eq!(spectra, SPECTRUM_TIMES);
    assert_eq!(scans, SCAN_TIMES);
}

/// `--rt`: no window holds a spectrum without a time, and the filter says how many it left out.
#[test]
fn rt_leaves_out_a_spectrum_without_a_time() {
    let dir = scratch("rt");
    let archive = dir.join("a.mzpeak");
    mzpc(&fixture(&dir), &archive, &[]);
    let filtered = dir.join("f.mzpeak");
    let r = mzpc(&archive, &filtered, &["--rt", "0-100"]);
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains("--rt: 1 spectra state no time"), "{stderr}");
    let (spectra, scans) = times(&filtered);
    assert_eq!(spectra, &SPECTRUM_TIMES[..3]);
    assert_eq!(scans, &SCAN_TIMES[..5]);
}
