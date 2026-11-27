//! Draft 6 audit #3: `metadata.cv_list` declares every CV prefix the archive uses, anywhere
//! (conformance.md §Conformant archive / writer), each with a `uri` and a `version`.
//!
//! The probe is a real EFO term ("organism part", `EFO:0000635`) on ONE spectrum row of
//! `tiny.pwiz.1.1.mzML`, declared in the source's `<cvList>` as a writer would. EFO is not in the
//! writer's default `cv_list` (MS, UO) and appears nowhere in the run metadata, so only a writer that
//! reads its Parquet rows declares it. Through 0.18 the archive came out without EFO. The rewrite
//! lane is checked on a source archive whose `cv_list` lost the entry (copied verbatim and filtered),
//! and refuses a prefix it can neither find declared nor pin.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use arrow::array::{Array, AsArray, StructArray};
use arrow::datatypes::DataType;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde_json::{Value, json};

const TERM: &str = r#"<cvParam cvRef="EFO" accession="EFO:0000635" name="organism part" value="liver"/>"#;
const EFO_CV: &str = r#"<cv id="EFO" fullName="Experimental Factor Ontology" version="3.90.0" URI="http://www.ebi.ac.uk/efo/releases/v3.90.0/efo.obo"/>"#;

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-cv-scope-{}-{test}", std::process::id()));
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

fn ok(r: &Output) {
    assert!(r.status.success(), "exit {:?}; stderr:\n{}", r.status.code(), String::from_utf8_lossy(&r.stderr));
}

/// `tiny.pwiz.1.1.mzML` as a plain (non-indexed) mzML, EFO declared and the term on spectrum 0.
fn source_mzml(dir: &Path) -> PathBuf {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML")).unwrap();
    let mut body = text[text.find("<mzML").unwrap()..text.find("</mzML>").unwrap() + "</mzML>".len()].to_string();
    body = body.replacen(r#"<cvList count="2">"#, &format!("<cvList count=\"3\">\n      {EFO_CV}"), 1);
    let spectrum = body.find(r#"<spectrum index="0""#).unwrap();
    let first_param = spectrum + body[spectrum..].find("<cvParam").unwrap();
    body.insert_str(first_param, &format!("{TERM}\n          "));
    let path = dir.join("efo_row.mzML");
    std::fs::write(&path, format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{body}\n")).unwrap();
    path
}

fn member(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut bytes = Vec::new();
    zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn index(archive: &Path) -> Value {
    serde_json::from_slice(&member(archive, "mzpeak_index.json")).unwrap()
}

fn cv<'a>(index: &'a Value, id: &str) -> Option<&'a Value> {
    index["metadata"]["cv_list"].as_array().unwrap().iter().find(|cv| cv["id"] == id)
}

/// Every string of every leaf of a Parquet member, at any depth.
fn strings(archive: &Path, name: &str) -> HashSet<String> {
    fn walk(a: &dyn Array, out: &mut HashSet<String>) {
        match a.data_type() {
            DataType::Struct(_) => a.as_struct().columns().iter().for_each(|c| walk(c.as_ref(), out)),
            DataType::List(_) => walk(a.as_list::<i32>().values().as_ref(), out),
            DataType::LargeList(_) => walk(a.as_list::<i64>().values().as_ref(), out),
            DataType::Utf8 => out.extend(a.as_string::<i32>().iter().flatten().map(str::to_owned)),
            DataType::LargeUtf8 => out.extend(a.as_string::<i64>().iter().flatten().map(str::to_owned)),
            _ => {}
        }
    }
    let mut out = HashSet::new();
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(archive, name))).unwrap().build().unwrap();
    for batch in reader {
        walk(&StructArray::from(batch.unwrap()), &mut out);
    }
    out
}

/// A copy of `archive` with its index edited by `edit`, every other member as it was (STORED).
fn with_index(archive: &Path, out: &Path, edit: impl FnOnce(&mut Value)) {
    let mut src = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut dst = zip::ZipWriter::new(File::create(out).unwrap());
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).large_file(true);
    for i in 0..src.len() {
        let mut entry = src.by_index(i).unwrap();
        let name = entry.name().to_string();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        if name == "mzpeak_index.json" {
            let mut index: Value = serde_json::from_slice(&bytes).unwrap();
            edit(&mut index);
            bytes = serde_json::to_vec_pretty(&index).unwrap();
        }
        dst.start_file(name, opts).unwrap();
        dst.write_all(&bytes).unwrap();
    }
    dst.finish().unwrap();
}

fn without_efo(index: &mut Value) {
    index["metadata"]["cv_list"].as_array_mut().unwrap().retain(|cv| cv["id"] != "EFO");
}

#[test]
fn a_prefix_used_only_on_a_spectrum_row_is_declared_with_a_fixed_release() {
    let dir = scratch("convert");
    let archive = dir.join("efo.mzpeak");
    ok(&mzpc(&source_mzml(&dir), &archive, &[]));

    let idx = index(&archive);
    let efo = cv(&idx, "EFO").unwrap_or_else(|| panic!("EFO undeclared: {:#}", idx["metadata"]["cv_list"]));
    assert!(efo["uri"].as_str().is_some_and(|u| u.contains("/releases/")), "{efo}");
    assert!(efo["version"].as_str().is_some_and(|v| !v.is_empty()), "{efo}");
    // The row holds the literal term; nothing else in the index names EFO.
    assert!(strings(&archive, "spectra_metadata.parquet").contains("EFO:0000635"));
    let mut rest = idx["metadata"].clone();
    rest.as_object_mut().unwrap().remove("cv_list");
    assert!(!rest.to_string().contains("EFO:") && !idx["files"].to_string().contains("EFO:"));
    // Each footer copy of `cv_list` is the index's.
    let footer = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(&archive, "spectra_metadata.parquet"))).unwrap();
    let kv = footer.metadata().file_metadata().key_value_metadata().unwrap();
    let footer_cvs: Value = serde_json::from_str(kv.iter().find(|kv| kv.key == "cv_list").unwrap().value.as_deref().unwrap()).unwrap();
    assert_eq!(footer_cvs, idx["metadata"]["cv_list"]);
}

#[test]
fn the_rewrite_lane_declares_the_prefixes_of_the_members_it_carries() {
    let dir = scratch("rewrite");
    let archive = dir.join("efo.mzpeak");
    ok(&mzpc(&source_mzml(&dir), &archive, &[]));
    let lost = dir.join("lost.mzpeak");
    with_index(&archive, &lost, without_efo);
    assert!(cv(&index(&lost), "EFO").is_none());

    // Copied as it is (a drop glob that matches nothing), and re-encoded by a spectrum filter.
    for (tag, args) in [("copy", ["--drop-aux", "no-such-member"]), ("ms1", ["--ms-level", "1"])] {
        let out = dir.join(format!("{tag}.mzpeak"));
        ok(&mzpc(&lost, &out, &args));
        assert!(strings(&out, "spectra_metadata.parquet").contains("EFO:0000635"), "{tag}");
        let idx = index(&out);
        let efo = cv(&idx, "EFO").unwrap_or_else(|| panic!("{tag}: EFO undeclared"));
        assert!(efo["version"].as_str().is_some_and(|v| !v.is_empty()), "{tag}: {efo}");
    }
}

#[test]
fn the_rewrite_lane_keeps_a_source_declaration_and_refuses_an_undeclarable_prefix() {
    let dir = scratch("refuse");
    let archive = dir.join("efo.mzpeak");
    ok(&mzpc(&source_mzml(&dir), &archive, &[]));
    // A Chemical Methods Ontology term, which this writer has no release of, in the run metadata.
    let chmo = |index: &mut Value| {
        let software = index["metadata"]["software_list"].as_array_mut().unwrap();
        software[0]["parameters"].as_array_mut().unwrap().push(json!({"accession": "CHMO:0000470", "name": "mass spectrometry", "value": null, "unit": null}));
    };
    let declared = json!({"id": "CHMO", "full_name": "Chemical Methods Ontology", "uri": "http://purl.obolibrary.org/obo/chmo/releases/2022-04-19/chmo.owl", "version": "2022-04-19"});

    let undeclared = dir.join("undeclared.mzpeak");
    with_index(&archive, &undeclared, chmo);
    let out = dir.join("refused.mzpeak");
    let r = mzpc(&undeclared, &out, &["--drop-aux", "no-such-member"]);
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(!r.status.success(), "a CHMO term with no declaration was written");
    assert!(stderr.contains("`CHMO`") && stderr.contains("CHMO:0000470") && stderr.contains("software_list"), "{stderr}");
    assert!(!out.exists() && !out.with_extension("mzpeak.tmp").exists());

    let source_declared = dir.join("declared.mzpeak");
    with_index(&archive, &source_declared, |index| {
        chmo(index);
        index["metadata"]["cv_list"].as_array_mut().unwrap().push(declared.clone());
    });
    let out = dir.join("kept.mzpeak");
    ok(&mzpc(&source_declared, &out, &["--drop-aux", "no-such-member"]));
    let idx = index(&out);
    assert_eq!(cv(&idx, "CHMO"), Some(&declared));
    assert!(idx["metadata"]["software_list"].to_string().contains("CHMO:0000470"));
}
