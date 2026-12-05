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
    // The spec's key (upstream f8cdbd9); written as `scan_settings_reference` before that refresh.
    assert!(config.get("scan_settings_reference").is_none(), "{config}");
    config["scan_settings_id"]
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
    // No run parameter beyond the archive's own identifier.
    assert_eq!(
        without_archive_id(
            &MzPeakReader::new(&optional_archive)
                .unwrap()
                .file_index()
                .metadata["run"]["parameters"]
        ),
        serde_json::json!([])
    );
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
        assert_eq!(method["software_id"], "CompassXtract");
        assert!(has_term(&method["parameters"], "MS:1000543"));
        assert!(!has_term(&method["parameters"], "MS:1000530"));
        assert!(!has_term(&method["parameters"], "MS:1001486"));
    };
    check(&archive);

    // The same legacy omissions occur in pre-Draft 6 archives. Simulate one without changing
    // its signal or references, then invoke the normal semantic rewrite rather than copying it.
    rewrite_index(&archive, &legacy, |metadata| {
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
    });
    convert(&legacy, &rewrite, &["--ms-level", "1"]);
    check(&rewrite);
    fs::remove_dir_all(&dir).unwrap();
}

fn rewrite_index(source: &Path, output: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    use std::io::{Read, Write};
    let mut input = zip::ZipArchive::new(fs::File::open(source).unwrap()).unwrap();
    let mut index = Vec::new();
    let mut output = zip::ZipWriter::new(fs::File::create(output).unwrap());
    for i in 0..input.len() {
        let mut member = input.by_index(i).unwrap();
        if member.name() == "mzpeak_index.json" {
            member.read_to_end(&mut index).unwrap();
        } else {
            output.raw_copy_file(member).unwrap();
        }
    }
    let mut index: serde_json::Value = serde_json::from_slice(&index).unwrap();
    edit(&mut index["metadata"]);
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
    output.finish().unwrap();
}

/// The run parameters without the archive's identifier and its derived-from link, which every
/// archive draws anew (`src/archive_id.rs`).
fn without_archive_id(params: &serde_json::Value) -> serde_json::Value {
    params.as_array().unwrap().iter()
        .filter(|p| !(p["accession"].is_null() && matches!(p["name"].as_str(), Some("archive UUID" | "derived from archive UUID"))))
        .cloned()
        .collect()
}

#[test]
fn run_parameters_and_legacy_scan_settings_survive_rewrite_and_mzml_export() {
    use sha1::{Digest, Sha1};
    let dir = std::env::temp_dir().join(format!("mzpc-run-param-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fixture = include_str!("fixtures/tiny.pwiz.1.1.mzML");
    let body = &fixture[fixture.find("<mzML ").unwrap()..fixture.find("</mzML>").unwrap() + 7];
    let cv = r#"<cvParam cvRef="MS" accession="MS:1000016" name="scan start time" value="7.25" unitCvRef="UO" unitAccession="UO:0000031" unitName="minute"/>"#;
    let mut text = body
        .replace(r#"<referenceableParamGroupList count="2">"#, r#"<referenceableParamGroupList count="3">"#)
        .replace("</referenceableParamGroupList>", &format!(r#"<referenceableParamGroup id="run-group">{cv}</referenceableParamGroup></referenceableParamGroupList>"#));
    let start = text.find("<run ").unwrap();
    let attrs_end = start + text[start..].find('>').unwrap() + 1;
    text.insert_str(attrs_end, &format!(r#"<referenceableParamGroupRef ref="run-group"/>{cv}<userParam name="Batch label" value="Batch &amp; 17"/><userParam name="Replicate" value="4" type="xsd:int"/>"#));
    let source = dir.join("source.mzML");
    let full = dir.join("full.mzpeak");
    let legacy = dir.join("legacy.mzpeak");
    let filtered = dir.join("subset.mzpeak");
    fs::write(&source, text).unwrap();
    convert(&source, &full, &[]);

    let index = |path: &Path| {
        serde_json::to_value(&MzPeakReader::new(path).unwrap().file_index().metadata).unwrap()
    };
    let meta = index(&full);
    let expected = without_archive_id(&meta["run"]["parameters"]);
    assert_eq!(expected.as_array().unwrap().len(), 3);
    assert_eq!(
        expected[0],
        serde_json::json!({
            "name":"scan start time", "accession":"MS:1000016", "unit":"UO:0000031", "value":7.25
        })
    );
    assert_eq!(expected[1]["value"], "Batch & 17");
    assert_eq!(expected[2]["value"], 4);
    let given_setting = &meta["scan_settings_list"][0];
    assert_eq!(
        given_setting["source_file_ids"],
        serde_json::json!(["sf_parameters"])
    );

    const LEGACY_CLOCK: &str = "2026-05-13T14:25:48.120";
    rewrite_index(&full, &legacy, |m| {
        m["run"]["start_time"] = serde_json::json!(LEGACY_CLOCK);
        m["run"]["default_instrument_id"] = serde_json::json!(999);
        m.as_object_mut().unwrap().remove("acquisition_time");
        let settings = &mut m["scan_settings_list"][0];
        settings["source_file_refs"] = serde_json::json!(["sf_parameters", "tiny1.yep"]);
        let first = &mut settings["targets"][0];
        *first = first["parameters"].take();
        m["run"]["parameters"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name":"weights", "accession":null, "unit":null, "value":[1, true, "x"]
            }));
    });
    convert(&legacy, &filtered, &["--ms-level", "1"]);
    let rewritten = index(&filtered);
    assert!(rewritten["run"]["start_time"].is_null());
    assert!(rewritten["run"].get("default_instrument_id").is_none());
    assert_eq!(rewritten["run"]["default_instrument_configuration_id"], meta["run"]["default_instrument_configuration_id"]);
    assert_eq!(rewritten["acquisition_time"]["wall_clock"], LEGACY_CLOCK);
    assert_eq!(rewritten["acquisition_time"]["zone"], "unstated");
    assert_eq!(
        rewritten["scan_settings_list"][0]["targets"],
        given_setting["targets"]
    );
    assert_eq!(
        rewritten["scan_settings_list"][0]["source_file_ids"],
        serde_json::json!(["sf_parameters", "tiny1.yep"])
    );
    assert!(
        rewritten["scan_settings_list"][0]
            .get("source_file_refs")
            .is_none()
    );

    for (i, from) in [&source, &legacy, &filtered].into_iter().enumerate() {
        let xml = dir.join(format!("export-{i}.mzML"));
        convert(from, &xml, &["--to", "mzml"]);
        let text = fs::read_to_string(&xml).unwrap();
        let run = &text[text.find("<run ").unwrap()..text.find("<spectrumList ").unwrap()];
        if i > 0 {
            assert!(run.contains(&format!("startTimeStamp=\"{LEGACY_CLOCK}\"")), "{run}");
            assert!(run.contains(r#"defaultSourceFileRef="tiny1.yep""#), "{run}");
        }
        assert_eq!(run.matches(r#"accession="MS:1000016""#).count(), 1);
        assert!(run.contains(r#"unitAccession="UO:0000031""#));
        assert!(run.contains(r#"name="Batch label" value="Batch &amp; 17""#));
        let first_offset: usize = text
            .split_once("<offset ")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .1
            .split_once('<')
            .unwrap()
            .0
            .parse()
            .unwrap();
        assert!(text[first_offset..].starts_with("<spectrum "));
        let (before, after) = text.split_once("<fileChecksum>").unwrap();
        let observed = after.split_once('<').unwrap().0;
        assert_eq!(
            observed,
            hex::encode(Sha1::digest(format!("{before}<fileChecksum>")))
        );
        let reimport = dir.join(format!("reimport-{i}.mzpeak"));
        convert(&xml, &reimport, &[]);
        let wanted = if i == 0 {
            expected.clone()
        } else {
            without_archive_id(&rewritten["run"]["parameters"])
        };
        assert_eq!(without_archive_id(&index(&reimport)["run"]["parameters"]), wanted);
    }
    fs::remove_dir_all(&dir).unwrap();
}
