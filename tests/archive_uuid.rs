//! The per-archive identifier (`src/archive_id.rs`): every archive gets a fresh random UUID v4 as
//! `urn:uuid:…` in the user parameter `archive UUID` of `metadata.run.parameters`; a `.mzpeak` →
//! `.mzpeak` rewrite gets a new one and names its input's as `derived from archive UUID`; an input
//! without one gets no link; the mzML export writes neither; `MZPC_ARCHIVE_UUID` fixes it (tests).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const MZQC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mzqc/tiny.mzQC");
const ARCHIVE_UUID: &str = "archive UUID";
const DERIVED_FROM: &str = "derived from archive UUID";

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-uuid-{}-{test}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `mzpeak-convert <input> -o <output> --force <extra…>`, the test variable unset unless `fixed`.
fn convert(input: &Path, output: &Path, extra: &[&str], fixed: Option<&str>) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"));
    cmd.arg(input).arg("-o").arg(output).arg("--force").args(extra).env_remove("MZPC_ARCHIVE_UUID");
    if let Some(id) = fixed {
        cmd.env("MZPC_ARCHIVE_UUID", id);
    }
    let out = cmd.output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{log}");
    log
}

fn index(archive: &Path) -> serde_json::Value {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let mut text = String::new();
    zip.by_name("mzpeak_index.json").unwrap().read_to_string(&mut text).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// The values of the user parameters `name` in `metadata.run.parameters`.
fn run_param(archive: &Path, name: &str) -> Vec<String> {
    index(archive)["metadata"]["run"]["parameters"].as_array().into_iter().flatten()
        .filter(|p| p["name"] == name)
        .map(|p| {
            assert!(p["accession"].is_null(), "{name} is a user parameter: {p}");
            p["value"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn the_uuid(archive: &Path) -> String {
    let ids = run_param(archive, ARCHIVE_UUID);
    assert_eq!(ids.len(), 1, "exactly one archive UUID in {}: {ids:?}", archive.display());
    ids.into_iter().next().unwrap()
}

/// A valid lowercase hyphenated version-4 (RFC 4122 variant) UUID URN.
fn assert_v4_urn(urn: &str) {
    let hex = urn.strip_prefix("urn:uuid:").unwrap_or_else(|| panic!("not a urn:uuid: {urn}"));
    let groups: Vec<&str> = hex.split('-').collect();
    assert_eq!(groups.iter().map(|g| g.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12], "{urn}");
    assert!(hex.chars().all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c)), "{urn}");
    assert!(groups[2].starts_with('4'), "version 4: {urn}");
    assert!(matches!(groups[3].chars().next(), Some('8' | '9' | 'a' | 'b')), "RFC 4122 variant: {urn}");
}

/// The archive with `edit` applied to its index metadata (members copied raw).
fn rewrite_index(source: &Path, output: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut input = zip::ZipArchive::new(fs::File::open(source).unwrap()).unwrap();
    let mut index = Vec::new();
    let mut out = zip::ZipWriter::new(fs::File::create(output).unwrap());
    for i in 0..input.len() {
        let mut member = input.by_index(i).unwrap();
        if member.name() == "mzpeak_index.json" {
            member.read_to_end(&mut index).unwrap();
        } else {
            out.raw_copy_file(member).unwrap();
        }
    }
    let mut index: serde_json::Value = serde_json::from_slice(&index).unwrap();
    edit(&mut index["metadata"]);
    out.start_file("mzpeak_index.json", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored))
        .unwrap();
    out.write_all(&serde_json::to_vec(&index).unwrap()).unwrap();
    out.finish().unwrap();
}

#[test]
fn every_conversion_draws_a_new_v4_urn() {
    let dir = scratch("fresh");
    let (a, b) = (dir.join("a.mzpeak"), dir.join("b.mzpeak"));
    convert(Path::new(TINY), &a, &[], None);
    convert(Path::new(TINY), &b, &[], None);
    let (ua, ub) = (the_uuid(&a), the_uuid(&b));
    assert_v4_urn(&ua);
    assert_v4_urn(&ub);
    assert_ne!(ua, ub, "two conversions of one file are two archives");
    assert!(run_param(&a, DERIVED_FROM).is_empty(), "a conversion is derived from no archive");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_test_variable_fixes_the_uuid() {
    let dir = scratch("fixed");
    let (a, b) = (dir.join("a.mzpeak"), dir.join("b.mzpeak"));
    const FIXED: &str = "0f1e2d3c-4b5a-4697-8877-665544332211";
    convert(Path::new(TINY), &a, &[], Some(FIXED));
    convert(Path::new(TINY), &b, &[], Some(&format!("urn:uuid:{}", FIXED.to_uppercase())));
    assert_eq!(the_uuid(&a), format!("urn:uuid:{FIXED}"));
    assert_eq!(the_uuid(&b), the_uuid(&a), "the URN form and upper case are accepted, written lower case");
    // Not a UUID: refused, nothing written.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"));
    let bad = dir.join("bad.mzpeak");
    let out = cmd.arg(TINY).arg("-o").arg(&bad).env("MZPC_ARCHIVE_UUID", "not-a-uuid").output().unwrap();
    assert!(!out.status.success() && !bad.exists(), "{}", String::from_utf8_lossy(&out.stderr));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn every_rewrite_gets_a_new_uuid_and_names_its_input() {
    let dir = scratch("derived");
    let src = dir.join("src.mzpeak");
    convert(Path::new(TINY), &src, &[], None);
    let source_id = the_uuid(&src);
    let note = dir.join("note.txt");
    fs::write(&note, "a note").unwrap();
    let note_arg = format!("{}=notes/note.txt", note.display());
    for (i, extra) in [
        vec![],
        vec!["--ms-level", "1"],
        vec!["--rt", "0-1000"],
        vec!["--mz", "100-1000"],
        vec!["--drop-aux", "nothing-matches*"],
        vec!["--add-file", note_arg.as_str()],
        vec!["--keep-aux", "*.parquet"],
        vec!["--mzqc", MZQC],
    ]
    .into_iter()
    .enumerate()
    {
        let out = dir.join(format!("out{i}.mzpeak"));
        convert(&src, &out, &extra, None);
        let id = the_uuid(&out);
        assert_v4_urn(&id);
        assert_ne!(id, source_id, "{extra:?}: a rewrite is a new archive");
        assert_eq!(run_param(&out, DERIVED_FROM), [source_id.clone()], "{extra:?}");
    }
    // A chain names its immediate input, once.
    let (one, two) = (dir.join("out1.mzpeak"), dir.join("chain.mzpeak"));
    convert(&one, &two, &[], None);
    assert_eq!(run_param(&two, DERIVED_FROM), [the_uuid(&one)]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_input_without_a_uuid_gets_no_derived_from_link() {
    let dir = scratch("legacy");
    let (src, legacy, out) = (dir.join("src.mzpeak"), dir.join("legacy.mzpeak"), dir.join("out.mzpeak"));
    convert(Path::new(TINY), &src, &[], None);
    rewrite_index(&src, &legacy, |m| {
        m["run"].as_object_mut().unwrap().remove("parameters");
    });
    let log = convert(&legacy, &out, &["--ms-level", "1"], None);
    assert_v4_urn(&the_uuid(&out));
    assert!(run_param(&out, DERIVED_FROM).is_empty());
    assert_eq!(log.matches("carries no archive UUID").count(), 1, "{log}");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_mzml_export_leaves_the_identifiers_out_and_a_reimport_draws_anew() {
    let dir = scratch("mzml");
    let (src, derived, xml, back) =
        (dir.join("src.mzpeak"), dir.join("derived.mzpeak"), dir.join("out.mzML"), dir.join("back.mzpeak"));
    convert(Path::new(TINY), &src, &[], None);
    convert(&src, &derived, &["--ms-level", "1"], None);
    convert(&derived, &xml, &["--to", "mzml"], None);
    let text = fs::read_to_string(&xml).unwrap();
    assert!(!text.contains(ARCHIVE_UUID) && !text.contains("urn:uuid:"), "identifier leaked into the mzML");
    convert(&xml, &back, &[], None);
    let id = the_uuid(&back);
    assert_ne!(id, the_uuid(&derived));
    assert!(run_param(&back, DERIVED_FROM).is_empty());
    fs::remove_dir_all(&dir).unwrap();
}
