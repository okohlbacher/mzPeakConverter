use std::fs;
use std::path::Path;
use std::process::Command;

use mzpeak_prototyping::MzPeakReader;

const SETTINGS: &str = "tiny_x0020_scan_x0020_settings";

fn convert(input: &Path, output: &Path, options: &[&str]) -> String {
    let child = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .args(options)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&child.stderr).into_owned();
    assert!(child.status.success(), "{log}");
    log
}

fn stored_reference(archive: &Path) -> Option<String> {
    let r = MzPeakReader::new(archive).unwrap();
    let meta = &r.file_index().metadata;
    let id = &meta["run"]["default_instrument_configuration_id"];
    let config = meta["instrument_configuration_list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| &c["id"] == id)
        .unwrap();
    assert!(
        !config["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| { p["name"] == mzpeak_prototyping::param::INSTRUMENT_SCAN_SETTINGS_REF })
    );
    config["scan_settings_reference"]
        .as_str()
        .map(str::to_owned)
}

#[test]
fn scan_settings_reference_survives_cli_import_filter_and_exports() {
    let dir = std::env::temp_dir().join(format!("mzpc-scan-settings-ref-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let fixture = include_str!("fixtures/tiny.pwiz.1.1.mzML");
    let body = &fixture[fixture.find("<mzML ").unwrap()..fixture.find("</mzML>").unwrap() + 7];
    let config = r#"<instrumentConfiguration id="LCQ_x0020_Deca""#;
    let related = body.replace(config, &format!(r#"{config} scanSettingsRef="{SETTINGS}""#));
    assert_ne!(related, body);

    let source = dir.join("linked.mzML");
    let archive = dir.join("linked.mzpeak");
    let subset = dir.join("filtered.mzpeak");
    fs::write(&source, &related).unwrap();
    convert(&source, &archive, &[]);
    assert_eq!(stored_reference(&archive).as_deref(), Some(SETTINGS));

    convert(&archive, &subset, &["--ms-level", "1"]);
    assert_eq!(stored_reference(&subset).as_deref(), Some(SETTINGS));

    for (i, from) in [&source, &subset].into_iter().enumerate() {
        let output = dir.join(format!("export-{i}.mzML"));
        convert(from, &output, &["--to", "mzml"]);
        let xml = fs::read_to_string(&output).unwrap();
        assert_eq!(
            xml.matches(&format!(r#"scanSettingsRef="{SETTINGS}""#))
                .count(),
            1
        );
        assert!(xml.contains(&format!(r#"<scanSettings id="{SETTINGS}""#)));
        assert!(!xml.contains(mzpeak_prototyping::param::INSTRUMENT_SCAN_SETTINGS_REF));
        let reimport = dir.join(format!("reimport-{i}.mzpeak"));
        convert(&output, &reimport, &[]);
        assert_eq!(stored_reference(&reimport).as_deref(), Some(SETTINGS));
    }

    let optional = dir.join("optional.mzML");
    let optional_output = dir.join("optional-out.mzML");
    let optional_archive = dir.join("optional.mzpeak");
    fs::write(&optional, body).unwrap();
    convert(&optional, &optional_archive, &[]);
    assert_eq!(stored_reference(&optional_archive), None);
    convert(&optional_archive, &optional_output, &["--to", "mzml"]);
    assert!(
        !fs::read_to_string(&optional_output)
            .unwrap()
            .contains("scanSettingsRef=")
    );

    let dangling = dir.join("dangling.mzML");
    let dangling_archive = dir.join("dangling.mzpeak");
    fs::write(
        &dangling,
        related.replace(
            &format!(r#"scanSettingsRef="{SETTINGS}""#),
            r#"scanSettingsRef="ghost""#,
        ),
    )
    .unwrap();
    let log = convert(&dangling, &dangling_archive, &[]);
    assert_eq!(stored_reference(&dangling_archive), None);
    assert!(log.contains("scanSettingsRef (ghost)"), "{log}");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn generic_categories_preserve_unrelated_terms_on_import_and_rewrite() {
    use std::io::{Read, Write};

    let dir = std::env::temp_dir().join(format!("mzpc-run-categories-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fixture = include_str!("fixtures/tiny.pwiz.1.1.mzML");
    let body = &fixture[fixture.find("<mzML ").unwrap()..fixture.find("</mzML>").unwrap() + 7];
    let source = dir.join("unclassified.mzML");
    let archive = dir.join("normalized.mzpeak");
    let legacy = dir.join("legacy.mzpeak");
    let rewrite = dir.join("rewrite.mzpeak");
    let absent = [
        "MS:1000554",
        "MS:1000398",
        "MS:1000082",
        "MS:1000253",
        "MS:1000033",
        "MS:1000034",
        "MS:1000035",
    ];
    fs::write(
        &source,
        body.lines()
            .filter(|line| !absent.iter().any(|term| line.contains(term)))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    convert(&source, &archive, &[]);

    let instrument_terms = ["MS:1000008", "MS:1000443", "MS:1000026"];
    let check = |path: &Path| {
        let reader = MzPeakReader::new(path).unwrap();
        let meta = &reader.file_index().metadata;
        let config = &meta["instrument_configuration_list"][0];
        let has_term = |parameters: &serde_json::Value, term: &str| {
            parameters
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["accession"] == term)
        };
        assert!(has_term(&config["parameters"], "MS:1000031"));
        assert!(has_term(&config["parameters"], "MS:1000529"));
        for (i, category) in instrument_terms.iter().enumerate() {
            assert!(has_term(&config["components"][i]["parameters"], category));
        }
        let dp = meta["data_processing_method_list"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dp| dp["id"] == "CompassXtract_x0020_processing")
            .unwrap();
        let method = &dp["methods"][0];
        assert_eq!(method["software_reference"], "CompassXtract");
        assert!(has_term(&method["parameters"], "MS:1000543"));
        assert!(!has_term(&method["parameters"], "MS:1000530"));
        assert!(!has_term(&method["parameters"], "MS:1001486"));
    };
    check(&archive);

    // The same legacy omissions occur in pre-Draft 6 archives. Simulate one without changing
    // its signal or references, then invoke the normal semantic rewrite rather than copying it.
    let mut input = zip::ZipArchive::new(fs::File::open(&archive).unwrap()).unwrap();
    let mut output = zip::ZipWriter::new(fs::File::create(&legacy).unwrap());
    for i in 0..input.len() {
        let mut member = input.by_index(i).unwrap();
        if member.name() != "mzpeak_index.json" {
            output.raw_copy_file(member).unwrap();
            continue;
        }
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes).unwrap();
        let mut index: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let metadata = &mut index["metadata"];
        let configuration = &mut metadata["instrument_configuration_list"][0];
        configuration["parameters"]
            .as_array_mut()
            .unwrap()
            .retain(|p| p["accession"] != "MS:1000031");
        for component in configuration["components"].as_array_mut().unwrap() {
            component["parameters"] = serde_json::json!([]);
        }
        let dp = metadata["data_processing_method_list"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|dp| dp["id"] == "CompassXtract_x0020_processing")
            .unwrap();
        dp["methods"][0]["parameters"] = serde_json::json!([]);
        output
            .start_file(
                "mzpeak_index.json",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        output
            .write_all(&serde_json::to_vec(&index).unwrap())
            .unwrap();
    }
    output.finish().unwrap();
    convert(&legacy, &rewrite, &["--ms-level", "1"]);
    check(&rewrite);
    fs::remove_dir_all(&dir).unwrap();
}
