use arrow::array::AsArray;
use arrow::datatypes::Float64Type;
use mzdata::params::Unit;
use mzdata::prelude::*;
use mzdata::spectrum::{IsolationWindow, IsolationWindowState, Precursor, SelectedIon};
use mzpeak_prototyping::param::{MZP_IM_WINDOW_LOWER, MZP_IM_WINDOW_UPPER};
use mzpeak_prototyping::{MzPeakReader, MzPeakWriter};

#[test]
fn bruker_mobility_interval_is_in_precursor_isolation_parameters() {
    let mut source = mzdata::MZReader::open_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.pwiz.1.1.mzML"),
    )
    .unwrap();
    let mut spectrum = source.get_spectrum_by_index(1).unwrap();
    spectrum.description.index = 0;
    spectrum.description.ms_level = 2;
    let lower = 1.203_234_567_891_234_f64;
    let upper = 1.367_654_321_098_765_f64;
    // The observed DDA ion mobility can lie outside the scheduled mobility window.
    let selected_ion_mobility = 1.42_f64;
    let ion = |lower, upper| {
        let mut ion = SelectedIon {
            mz: 500.0,
            ..Default::default()
        };
        for (accession, name, value) in [
            (
                MZP_IM_WINDOW_LOWER,
                "isolation window inverse reduced ion mobility lower limit",
                lower,
            ),
            (
                MZP_IM_WINDOW_UPPER,
                "isolation window inverse reduced ion mobility upper limit",
                upper,
            ),
            (
                mzdata::curie!(MS:1002815),
                "inverse reduced ion mobility",
                selected_ion_mobility,
            ),
        ] {
            ion.add_param(
                mzdata::Param::builder()
                    .name(name)
                    .curie(accession)
                    .unit(Unit::VoltSecondPerSquareCentimeter)
                    .value(value)
                    .build(),
            );
        }
        ion
    };
    spectrum.description.precursor.clear();
    for ions in [
        vec![ion(lower, upper)],
        vec![ion(lower, upper), ion(lower + 0.05, upper)],
    ] {
        spectrum.description.precursor.push(Precursor {
            isolation_window: IsolationWindow::new(
                500.0,
                495.0,
                505.0,
                IsolationWindowState::Complete,
            ),
            ions,
            ..Default::default()
        });
    }

    let mut container = std::io::Cursor::new(Vec::new());
    let mut writer = MzPeakWriter::<std::io::Cursor<Vec<u8>>>::builder()
        .sample_array_types_from_spectra(std::iter::once(spectrum.clone()))
        .build(&mut container, false);
    writer.copy_metadata_from(&source);
    writer.write_owned(spectrum).unwrap();
    writer.finish().unwrap();
    drop(writer);

    let mut reader = MzPeakReader::from_buf(container.into_inner().into()).unwrap();
    let batch = reader
        .open_parquet("spectra_metadata_precursors.parquet")
        .unwrap()
        .build()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let parameters = batch
        .column_by_name("isolation_window")
        .unwrap()
        .as_struct()
        .column_by_name("parameters")
        .unwrap()
        .as_list::<i64>();
    let encoded = parameters.value(0);
    let encoded = encoded.as_struct();
    let accessions = encoded
        .column_by_name("accession")
        .unwrap()
        .as_string::<i32>();
    let units = encoded.column_by_name("unit").unwrap().as_string::<i32>();
    let values = encoded.column_by_name("value").unwrap().as_struct();
    let numeric = values
        .column_by_name("float")
        .unwrap()
        .as_primitive::<Float64Type>();
    let string = values.column_by_name("string").unwrap().as_string::<i64>();
    for (row, accession) in ["MS:1004014", "MS:1004015", "MS:1004016"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(accessions.value(row), accession);
        assert_eq!(units.value(row), "MS:1002814");
    }
    let target = lower.midpoint(upper);
    assert_eq!(numeric.value(0), target);
    assert_eq!(numeric.value(0) - numeric.value(1), lower);
    assert_eq!(numeric.value(0) + numeric.value(2), upper);
    assert_eq!(
        string.value(3),
        "arithmetic midpoint of the calibrated inverse reduced ion mobility bounds"
    );
    assert_eq!(
        parameters.value_length(1),
        0,
        "conflicting selected-ion bounds do not define one precursor window"
    );

    let decoded = reader.get_spectrum_by_index(0).unwrap();
    let precursors = &decoded.description.precursor;
    assert_eq!(precursors[0].isolation_window.target, 500.0);
    assert_eq!(precursors[0].isolation_window.lower_bound, 495.0);
    assert_eq!(precursors[0].isolation_window.upper_bound, 505.0);
    let params = precursors[0].ions[0].params.as_deref().unwrap();
    for (accession, expected) in [
        (MZP_IM_WINDOW_LOWER, lower),
        (MZP_IM_WINDOW_UPPER, upper),
        (mzdata::curie!(MS:1002815), selected_ion_mobility),
    ] {
        let param = params
            .iter()
            .find(|p| p.curie() == Some(accession))
            .unwrap();
        assert_eq!(param.unit, Unit::VoltSecondPerSquareCentimeter);
        assert_eq!(param.value.to_f64().unwrap(), expected);
    }
}

#[test]
fn standard_only_mobility_terms_survive_cli_archive_export_and_import() {
    use std::{fs, process::Command};
    let tmp = std::env::temp_dir().join(format!("mzpc-window-roundtrip-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let input = tmp.join("source.mzML");
    let archive = tmp.join("source.mzpeak");
    let exported = tmp.join("exported.mzML");
    let rewritten = tmp.join("rewritten.mzpeak");
    let fixture = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.pwiz.1.1.mzML"),
    )
    .unwrap();
    let start = fixture.find("<mzML").unwrap();
    let stop = fixture.rfind("</mzML>").unwrap() + "</mzML>".len();
    let fixture = &fixture[start..stop];
    let terms = [
        (
            "MS:1004014",
            "ion mobility isolation window target",
            "0.407125",
        ),
        (
            "MS:1004015",
            "ion mobility isolation window lower offset",
            "0.013",
        ),
        (
            "MS:1004016",
            "ion mobility isolation window upper offset",
            "0.0235",
        ),
    ];
    let mut xml = String::from("<isolationWindow>");
    for (accession, name, value) in terms {
        xml.push_str(&format!(
            r#"<cvParam cvRef="MS" accession="{accession}" name="{name}" value="{value}" unitCvRef="UO" unitAccession="UO:0000010" unitName="second"/>"#,
        ));
    }
    assert!(fixture.contains("<isolationWindow>"));
    fs::write(&input, fixture.replacen("<isolationWindow>", &xml, 2)).unwrap();

    let convert = |from: &std::path::Path, to: &std::path::Path, options: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
            .arg(from)
            .args(options)
            .arg("--force")
            .arg("-o")
            .arg(to)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let check = |path: &std::path::Path| {
        let mut reader = MzPeakReader::new(path).unwrap();
        for facet in [
            "spectra_metadata_precursors.parquet",
            "chromatograms_metadata_precursors.parquet",
        ] {
            let batches = reader.open_parquet(facet).unwrap().build().unwrap();
            let mut found = Vec::new();
            for batch in batches {
                let batch = batch.unwrap();
                let windows = batch
                    .column_by_name("isolation_window")
                    .unwrap()
                    .as_struct();
                for row in windows
                    .column_by_name("parameters")
                    .unwrap()
                    .as_list::<i64>()
                    .iter()
                    .flatten()
                {
                    let params = row.as_struct();
                    let accessions = params
                        .column_by_name("accession")
                        .unwrap()
                        .as_string::<i32>();
                    let units = params.column_by_name("unit").unwrap().as_string::<i32>();
                    let values = params.column_by_name("value").unwrap().as_struct();
                    let values = values
                        .column_by_name("float")
                        .unwrap()
                        .as_primitive::<Float64Type>();
                    for (i, accession) in accessions.iter().enumerate() {
                        if let Some(accession) = accession.filter(|s| s.starts_with("MS:100401")) {
                            found.push((
                                accession.to_owned(),
                                units.value(i).to_owned(),
                                values.value(i),
                            ));
                        }
                    }
                }
                let activation = batch.column_by_name("activation").unwrap().as_struct();
                let params = activation
                    .column_by_name("parameters")
                    .unwrap()
                    .as_list::<i64>();
                for row in params.iter().flatten() {
                    let names = row
                        .as_struct()
                        .column_by_name("name")
                        .unwrap()
                        .as_string::<i64>();
                    assert!(
                        !names
                            .iter()
                            .flatten()
                            .any(|s| s.starts_with("mzPeak precursor isolation window "))
                    );
                }
            }
            let expected: Vec<_> = terms
                .iter()
                .map(|(acc, _, value)| {
                    (
                        acc.to_string(),
                        "UO:0000010".to_owned(),
                        value.parse::<f64>().unwrap(),
                    )
                })
                .collect();
            assert_eq!(found, expected);
        }
        for spectrum in reader.iter() {
            for precursor in spectrum.precursor_iter() {
                for ion in &precursor.ions {
                    assert!(!ion.params.as_deref().into_iter().flatten().any(|p| {
                        matches!(p.curie(), Some(MZP_IM_WINDOW_LOWER | MZP_IM_WINDOW_UPPER))
                    }));
                }
            }
        }
    };
    convert(&input, &archive, &[]);
    check(&archive);
    convert(&archive, &exported, &["--to", "mzml"]);
    let text = fs::read_to_string(&exported).unwrap();
    for (term, _, _) in terms {
        assert!(text.contains(term), "export lost {term}");
    }
    convert(&exported, &rewritten, &[]);
    check(&rewritten);
    fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn faims_ramp_types_survive_real_scan_and_selected_ion_columns() {
    use std::fs;
    use std::process::Command;
    let tmp = std::env::temp_dir().join(format!("mzpc-faims-ramp-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let input = tmp.join("in.mzML");
    let archive = tmp.join("out.mzpeak");
    let export = tmp.join("out.mzML");
    let fixture = include_str!("fixtures/two_precursors.mzML");
    let mut xml = fixture[fixture.find("<mzML ").unwrap()..fixture.find("</mzML>").unwrap()+7].to_owned();
    let examples = [
        ("<scan instrumentConfigurationRef=\"LCQ_x0020_Deca\">", "MS:1003450", "FAIMS compensation voltage ramp start", -68.25),
        ("<selectedIon>", "MS:1003451", "FAIMS compensation voltage ramp end", -51.75),
    ];
    for (element, accession, name, value) in examples {
        let p = format!(r#"<cvParam cvRef="MS" accession="{accession}" name="{name}" value="{value}" unitCvRef="UO" unitAccession="UO:0000218" unitName="volt"/>"#);
        xml = xml.replacen(element, &format!("{element}{p}"), 1);
    }
    fs::write(&input, xml).unwrap();
    for (from, to) in [(&input, &archive), (&archive, &export)] {
        let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
            .arg(from).arg("-o").arg(to).arg("--force").output().unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    }
    let reader = MzPeakReader::new(&archive).unwrap();
    let export = fs::read_to_string(export).unwrap();
    for (facet, (_, accession, _, expected)) in ["spectra_metadata_scans.parquet", "spectra_metadata_selected_ions.parquet"].into_iter().zip(examples) {
        let mut values = Vec::new();
        for batch in reader.open_parquet(facet).unwrap().build().unwrap() {
            let batch = batch.unwrap();
            let types = batch.column_by_name("ion_mobility_type").unwrap().as_string::<i32>();
            let stored = batch.column_by_name("ion_mobility_value").unwrap().as_primitive::<Float64Type>();
            values.extend(types.iter().enumerate().filter_map(|(i, t)| (t == Some(accession)).then(|| stored.value(i))));
        }
        assert_eq!(values, [expected], "{facet} {accession}");
        let tags: Vec<_> = export.split('<').filter(|tag| tag.starts_with("cvParam") && tag.contains(accession)).collect();
        assert_eq!(tags.len(), 1, "{accession} {tags:?}");
        assert!(tags[0].contains("UO:0000218") && tags[0].contains(&format!("value=\"{expected}\"")));
    }
    fs::remove_dir_all(tmp).unwrap();
}
