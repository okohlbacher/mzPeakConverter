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
                <userParam name="ms level" value="2.0" type="xsd:double"/>
                <cvParam cvRef="MS" accession="MS:1000827" name="isolation window target m/z" value="445.30000000000001""#,
        ),
        (
            r#"<cvParam cvRef="MS" accession="MS:1000045" name="collision energy" value="35" unitCvRef="UO" unitAccession="UO:0000266" unitName="electronvolt"/>
              </activation>
            </precursor>
          "#,
            r#"<cvParam cvRef="MS" accession="MS:1000045" name="collision energy" value="35" unitCvRef="UO" unitAccession="UO:0000266" unitName="electronvolt"/>
                <userParam name="mzPeak precursor spectrum ms level" value="1"/>
              </activation>
            </precursor>
          "#,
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
    assert_eq!(unlinked, [Some("2".to_string()), Some("1".to_string())], "a stated 2.0 is level 2");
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
    assert!(!names.iter().any(|n| n == "ms level"), "the stated level is no parameter: {names:?}");
    // An input's own parameter of any name is kept, whatever the converter calls things inside.
    assert!(names.iter().any(|n| n == "mzPeak precursor spectrum ms level"), "{names:?}");

    // mzML → mzPeak → mzML → mzPeak: the export states each level where ProteoWizard does.
    let mzml = dir.join("out.mzML");
    run(&[archive.as_os_str(), "--to".as_ref(), "mzml".as_ref(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()]);
    assert_eq!(std::fs::read_to_string(&mzml).unwrap().matches(r#"name="ms level" value=""#).count() - 4, 2, "two isolation-window levels beside the four spectra's");
    let again_dir = dir.join("again");
    std::fs::create_dir_all(&again_dir).unwrap();
    let again = convert(&mzml, &again_dir);
    let levels: Vec<_> = strings(&again, "spectra_metadata_precursors.parquet", "ms_level").into_iter().flatten().collect();
    assert_eq!(levels, ["2", "1"]);
}

/// A scan's `spectrumRef` naming a spectrum of the raw file, not of the mzML (ProteoWizard's
/// combined timsTOF spectra), is written as a USI of an unpublished collection with the run's
/// default source file, its native id spelled as that file's format defines (tiny1.yep: YEP,
/// `scan=` → `scan:`), whatever the attribute order. The mzML export writes it the schema's way,
/// `sourceFileRef` + `externalSpectrumID`, which the import reads back into the same USI. Without
/// a default source file the reference is kept as the source spells it. An obsolete term without
/// replacement (MS:1000095 `linear` on a scan, MS:1000843 `wavelength` in the instrument
/// configuration, MS:1000498 `full scan` on the run) is a user parameter, and each is declared.
#[test]
fn external_scan_references_become_usis_and_obsolete_terms_user_parameters() {
    let dir = tmp("usi");
    let edits = [
        (r#"<scan instrumentConfigurationRef="LCQ_x0020_Deca">"#, r#"<scan instrumentConfigurationRef="LCQ_x0020_Deca"
              spectrumRef="scan=229">
              <cvParam cvRef="MS" accession="MS:1000095" name="linear" value=""/>"#),
        (
            r#"<cvParam cvRef="MS" accession="MS:1000082" name="quadrupole ion trap" value=""/>"#,
            r#"<cvParam cvRef="MS" accession="MS:1000082" name="quadrupole ion trap" value=""/>
            <cvParam cvRef="MS" accession="MS:1000843" name="wavelength" value="337" unitCvRef="UO" unitAccession="UO:0000018" unitName="nanometer"/>"#,
        ),
        (r#"<spectrumList count="4" defaultDataProcessingRef="pwiz_processing">"#, r#"<cvParam cvRef="MS" accession="MS:1000498" name="full scan" value=""/>
      <spectrumList count="4" defaultDataProcessingRef="pwiz_processing">"#),
    ];
    let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "in.mzML", &edits);
    let archive = convert(&input, &dir);
    let usi = "mzspec:USI000000:tiny1.yep:scan:229";
    // tiny's fourth scan (of its third `<scan>` element's spectrum) states no reference.
    let refs: Vec<String> = strings(&archive, "spectra_metadata_scans.parquet", "spectrum_reference").into_iter().flatten().collect();
    assert_eq!(refs, vec![usi; 3]);
    let md = index(&archive);
    let applied: Vec<&str> = md["metadata"]["transformations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for entry in ["mzml:external-spectrum-reference-as-usi", "obsolete-term-as-user-parameter:MS:1000095",
        "obsolete-term-as-user-parameter:MS:1000498", "obsolete-term-as-user-parameter:MS:1000843"] {
        assert!(applied.contains(&entry), "{entry}: {applied:?}");
    }

    let text = serde_json::to_string(&md["metadata"]).unwrap();
    assert!(!text.contains("\"accession\":\"MS:1000843\"") && !text.contains("\"accession\":\"MS:1000498\""), "no obsolete accession in the index");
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
                if names.as_string::<i32>().value(j) == "linear" {
                    assert!(acc.is_null(j), "linear is a user parameter");
                    linear += 1;
                }
            }
        }
    }
    assert_eq!(linear, refs.len(), "every scan keeps its scan law");

    let mzml = dir.join("out.mzML");
    run(&[archive.as_os_str(), "--to".as_ref(), "mzml".as_ref(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()]);
    let xml = std::fs::read_to_string(&mzml).unwrap();
    assert_eq!(xml.matches(r#"sourceFileRef="tiny1.yep" externalSpectrumID="scan=229""#).count(), 3, "the schema's external reference");
    assert!(!xml.contains("mzspec:"));
    let again_dir = dir.join("again");
    std::fs::create_dir_all(&again_dir).unwrap();
    let again = convert(&mzml, &again_dir);
    let back: Vec<String> = strings(&again, "spectra_metadata_scans.parquet", "spectrum_reference").into_iter().flatten().collect();
    assert_eq!(back, vec![usi; 3], "read back into the same USI");

    // No default source file: the reference stays as stated, nothing nulled.
    let bare_dir = dir.join("bare");
    std::fs::create_dir_all(&bare_dir).unwrap();
    let mut no_default = edits.to_vec();
    no_default.push((r#" defaultSourceFileRef="tiny1.yep""#, ""));
    let bare = convert(&edited_fixture(&bare_dir, "tiny.pwiz.1.1.mzML", "in.mzML", &no_default), &bare_dir);
    let refs: Vec<String> = strings(&bare, "spectra_metadata_scans.parquet", "spectrum_reference").into_iter().flatten().collect();
    assert!(refs.len() == 3 && refs.iter().all(|r| r == "scan=229" || r == usi), "{refs:?}");
}

/// A chromatogram type mzdata's enum does not name (MS:1000810 ion current chromatogram) is the
/// row's `chromatogram_type`, not null. An untyped chromatogram with any selection — precursor and
/// product, precursor alone (with its CID activation), product alone — or, without one, with an
/// intensity array in detector counts is an ion current chromatogram (MS:1000810), never a SIM or
/// SRM guess (review 2026-12-05); the generic term is not kept, the archive declares how, and the
/// inferred row, and only it, carries a `transformation` parameter saying so.
#[test]
fn unmapped_and_selection_typed_chromatograms_fill_the_type_column() {
    const GENERIC: &str = r#"<cvParam cvRef="MS" accession="MS:1000625" name="chromatogram" value=""/>"#;
    const SIC: &str = r#"<cvParam cvRef="MS" accession="MS:1000627" name="selected ion current chromatogram" value=""/>"#;
    const TIC: &str = r#"<cvParam cvRef="MS" accession="MS:1000235" name="total ion current chromatogram" value=""/>"#;
    let precursor = "          <precursor>\n            <isolationWindow>\n              <cvParam cvRef=\"MS\" accession=\"MS:1000827\" name=\"isolation window target m/z\" value=\"456.69999999999999\" unitCvRef=\"MS\" unitAccession=\"MS:1000040\" unitName=\"m/z\"/>\n            </isolationWindow>\n            <activation>\n              <cvParam cvRef=\"MS\" accession=\"MS:1000133\" name=\"collision-induced dissociation\" value=\"\"/>\n            </activation>\n          </precursor>\n";
    let product = "          <product>\n            <isolationWindow>\n              <cvParam cvRef=\"MS\" accession=\"MS:1000827\" name=\"isolation window target m/z\" value=\"678.89999999999998\" unitCvRef=\"MS\" unitAccession=\"MS:1000040\" unitName=\"m/z\"/>\n            </isolationWindow>\n          </product>\n";
    let tic_810 = (TIC, r#"<cvParam cvRef="MS" accession="MS:1000810" name="ion current chromatogram" value=""/>"#);
    let cases: [(&str, Vec<(&str, &str)>, &str, Option<&str>); 5] = [
        ("both", vec![tic_810, (SIC, GENERIC)], "chromatogram-type-from-selections", None),
        ("precursor", vec![tic_810, (SIC, GENERIC), (product, "")], "chromatogram-type-from-selections", None),
        ("product", vec![tic_810, (SIC, GENERIC), (precursor, "")], "chromatogram-type-from-selections", None),
        // No selection: the counts unit of the intensity array; `tic` stated its own type.
        ("counts", vec![tic_810, (SIC, GENERIC), (precursor, ""), (product, "")], "chromatogram-type-from-intensity-unit", None),
        // The source's own type is kept and nothing is inferred.
        ("stated", vec![tic_810], "", Some("MS:1000627")),
    ];
    for (case, edits, declared, sic_type) in cases {
        let dir = tmp(&format!("types-{case}"));
        let input = edited_fixture(&dir, "tiny.pwiz.1.1.mzML", "in.mzML", &edits);
        let archive = convert(&input, &dir);
        let ids = strings(&archive, "chromatograms_metadata.parquet", "id");
        let types = strings(&archive, "chromatograms_metadata.parquet", "chromatogram_type");
        let row = |id: &str| ids.iter().position(|i| i.as_deref() == Some(id)).unwrap_or_else(|| panic!("{case}: no {id}: {ids:?}"));
        assert_eq!(types[row("tic")].as_deref(), Some("MS:1000810"), "{case}");
        assert_eq!(types[row("sic")].as_deref(), Some(sic_type.unwrap_or("MS:1000810")), "{case}");
        assert!(types.iter().all(Option::is_some), "{case}: {ids:?} {types:?}");
        // The row-level mark: `transformation` = the declaration, on the inferred row alone.
        let marks: Vec<Vec<String>> = member(&archive, "chromatograms_metadata.parquet")
            .iter()
            .flat_map(|b| {
                let p = b.column_by_name("parameters").unwrap().as_list::<i64>();
                (0..p.len())
                    .map(|i| {
                        let v = p.value(i);
                        let s = v.as_struct();
                        let names = arrow::compute::cast(s.column_by_name("name").unwrap(), &DataType::Utf8).unwrap();
                        let values = s.column_by_name("value").unwrap();
                        let names = names.as_string::<i32>();
                        (0..names.len())
                            .filter(|&j| names.value(j) == "transformation")
                            .map(|j| arrow::util::display::array_value_to_string(values, j).unwrap())
                            .collect()
                    })
                    .collect::<Vec<Vec<String>>>()
            })
            .collect();
        assert!(marks[row("tic")].is_empty(), "{case}: {marks:?}");
        if declared.is_empty() {
            assert!(marks[row("sic")].is_empty(), "{case}: {marks:?}");
        } else {
            assert_eq!(marks[row("sic")].len(), 1, "{case}: {marks:?}");
            assert!(marks[row("sic")][0].contains(declared), "{case}: {marks:?}");
        }
        let md = index(&archive);
        let applied: Vec<&str> = md["metadata"]["transformations"].as_array().map_or(vec![], |a| a.iter().filter_map(Value::as_str).collect());
        for entry in ["chromatogram-type-from-selections", "chromatogram-type-from-intensity-unit"] {
            assert_eq!(applied.contains(&entry), entry == declared, "{case}: {applied:?}");
        }
        assert!(!applied.contains(&"chromatogram-untyped-to-proprietary"), "{case}: a product-only trace stays a chromatogram");
        // The export states the inferred type, never a SIM or SRM the source did not.
        if !declared.is_empty() {
            let mzml = dir.join("out.mzML");
            run(&[archive.as_os_str(), "--to".as_ref(), "mzml".as_ref(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()]);
            let xml = std::fs::read_to_string(&mzml).unwrap();
            assert!(!xml.contains("MS:1001472") && !xml.contains("MS:1001473"), "{case}");
            let at = xml.find(r#"id="sic""#).unwrap();
            let sic = &xml[at..at + xml[at..].find("</chromatogram>").unwrap()];
            assert!(sic.contains("MS:1000810") && sic.contains(declared), "{case}: {sic}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// `scan_window_lower_below_upper` (info): a scan window is stored as the source states it and
/// never made up. A scan without `<scanWindowList>` gets no window in the archive or in either mzML
/// export (no `[0, 0]`), and one the source states reversed — ProteoWizard's Shimadzu scheduled-SRM
/// mzML states all 21 so, e.g. 487.3 / 347.25 — keeps its bounds as stated, not swapped. The
/// census's `[0, 0]` (ABI `-srmSpectra`), `[1, 1]` (Waters `DDA_IsolationWindow`) and reversed
/// windows are all in those ProteoWizard mzMLs' text; the converter copies them.
#[test]
fn scan_windows_are_stored_as_stated_and_none_is_made_up() {
    let dir = tmp("scan-windows");
    let first = "              <scanWindowList count=\"1\">\n                <scanWindow>\n                  <cvParam cvRef=\"MS\" accession=\"MS:1000501\" name=\"scan window lower limit\" value=\"400\" unitCvRef=\"MS\" unitAccession=\"MS:1000040\" unitName=\"m/z\"/>\n                  <cvParam cvRef=\"MS\" accession=\"MS:1000500\" name=\"scan window upper limit\" value=\"1800\" unitCvRef=\"MS\" unitAccession=\"MS:1000040\" unitName=\"m/z\"/>\n                </scanWindow>\n              </scanWindowList>\n";
    let input = edited_fixture(
        &dir,
        "tiny.pwiz.1.1.mzML",
        "windows.mzML",
        &[
            (first, ""),
            ("name=\"scan window lower limit\" value=\"110\"", "name=\"scan window lower limit\" value=\"905\""),
            ("name=\"scan window upper limit\" value=\"905\"", "name=\"scan window upper limit\" value=\"110\""),
        ],
    );
    let archive = convert(&input, &dir);
    let mut reader = mzpeak_prototyping::MzPeakReader::new(&archive).unwrap();
    let windows: Vec<Vec<(f32, f32)>> = (0..reader.len())
        .map(|i| {
            let s = reader.get_spectrum(i).unwrap();
            s.description.acquisition.scans.iter().flat_map(|scan| scan.scan_windows.iter().map(|w| (w.lower_bound, w.upper_bound))).collect()
        })
        .collect();
    assert_eq!(windows, [vec![], vec![(905.0, 110.0)], vec![], vec![(100.0, 1000.0)]], "as the source states them");
    for (route, from) in [("direct", input.as_path()), ("export", archive.as_path())] {
        let out = dir.join(format!("{route}.mzML"));
        run(&[from.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()]);
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.matches("<scanWindowList").count(), 2, "{route}");
        assert!(text.contains("name=\"scan window lower limit\" value=\"905\""), "{route}: the reversed window as stated");
        assert!(!text.contains("name=\"scan window lower limit\" value=\"0\""), "{route}: no made-up window");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
