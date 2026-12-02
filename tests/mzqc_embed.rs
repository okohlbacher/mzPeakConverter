//! `--mzqc` / `--extract-mzqc`: an mzQC file embedded as the archive member `run.mzQC`, in the layout
//! FASTag writes (FASTag `src/MzPeakEmbed.h`, `test/mzpeak_roundtrip.sh`): at the root, stored, its
//! index entry `{"name": "run.mzQC", "entity_type": "other", "data_kind": "other", "column_mapping":
//! [], "parameters": [{"accession": "MS:1003160", "name": "mzQC format"}], "checksum": <SHA-512>}`.
//!
//! The fixture `tests/fixtures/mzqc/tiny.mzQC` is hand-written (mzQC 1.0.0; pymzqc 1.0.3's syntax
//! check passes it) and describes `tiny.pwiz.1.1.mzML`.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::Digest;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const MZQC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mzqc/tiny.mzQC");

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-mzqc-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `mzpeak-convert <args…>`
fn mzpc(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).args(args).output().expect("failed to run mzpeak-convert")
}

/// `mzpeak-convert <input> -o <output> --force <extra…>`
fn convert(input: &Path, output: &Path, extra: &[&std::ffi::OsStr]) -> Output {
    let mut args: Vec<&std::ffi::OsStr> = vec![input.as_os_str(), "-o".as_ref(), output.as_os_str(), "--force".as_ref()];
    args.extend_from_slice(extra);
    mzpc(&args)
}

fn ok(r: &Output) {
    assert!(r.status.success(), "exit {:?}; stderr:\n{}", r.status.code(), String::from_utf8_lossy(&r.stderr));
}

fn refused(r: &Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(!r.status.success() && stderr.contains(needle), "expected a refusal naming {needle:?}; exit {:?}, stderr:\n{stderr}", r.status.code());
}

fn members(archive: &Path) -> Vec<String> {
    let zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    zip.file_names().map(str::to_owned).collect()
}

fn member(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut entry = zip.by_name(name).unwrap_or_else(|_| panic!("{name} missing from {}", archive.display()));
    assert_eq!(entry.compression(), zip::CompressionMethod::Stored, "{name} is not stored");
    let mut v = Vec::new();
    entry.read_to_end(&mut v).unwrap();
    v
}

fn index(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&member(archive, "mzpeak_index.json")).unwrap()
}

fn entry<'a>(index: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    index["files"].as_array().unwrap().iter().find(|f| f["name"] == name)
}

fn sha512(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha512::digest(bytes))
}

/// The FASTag entry, exactly: no other key, the parameter without `value` or `unit`.
fn assert_fastag_entry(archive: &Path) {
    let bytes = member(archive, "run.mzQC");
    assert_eq!(bytes, std::fs::read(MZQC).unwrap(), "run.mzQC is not the --mzqc file byte for byte");
    let index = index(archive);
    assert_eq!(index["files"].as_array().unwrap().iter().filter(|f| f["name"] == "run.mzQC").count(), 1);
    assert_eq!(
        entry(&index, "run.mzQC").unwrap(),
        &serde_json::json!({
            "name": "run.mzQC", "entity_type": "other", "data_kind": "other", "column_mapping": [],
            "parameters": [{"accession": "MS:1003160", "name": "mzQC format"}],
            "checksum": sha512(&bytes),
        })
    );
    assert_eq!(members(archive).last().map(String::as_str), Some("mzpeak_index.json"), "the index is not the last member");
}

/// Embedded at conversion, then extracted: the bytes come back, the SHA-512 is checked, and the
/// signal facets are those of the same conversion without `--mzqc` (a reader that ignores `other`
/// members reads the same spectra; the export to mzML reads the archive through the index).
#[test]
fn embed_at_conversion_extract_and_spectra_unchanged() {
    let dir = scratch("roundtrip");
    let plain = dir.join("plain.mzpeak");
    ok(&convert(TINY.as_ref(), &plain, &[]));
    let with = dir.join("with.mzpeak");
    ok(&convert(TINY.as_ref(), &with, &["--mzqc".as_ref(), MZQC.as_ref()]));
    assert_fastag_entry(&with);
    assert!(entry(&index(&plain), "run.mzQC").is_none());
    // (The metadata facets record the command line, which differs by the flag.)
    for facet in ["spectra_data.parquet", "spectra_peaks.parquet"] {
        assert_eq!(member(&plain, facet), member(&with, facet), "{facet} differs");
    }
    let mut plain_members = members(&plain);
    plain_members.push("run.mzQC".into());
    plain_members.sort();
    let mut with_members = members(&with);
    with_members.sort();
    assert_eq!(plain_members, with_members);

    // Inspection lists the member with its format; extraction checks the checksum.
    let r = mzpc(&[with.as_os_str()]);
    ok(&r);
    assert!(String::from_utf8_lossy(&r.stdout).contains("run.mzQC (other; MS:1003160 mzQC format)"), "{}", String::from_utf8_lossy(&r.stdout));
    let out = dir.join("extracted.mzQC");
    ok(&mzpc(&[with.as_os_str(), "--extract-mzqc".as_ref(), out.as_os_str()]));
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(MZQC).unwrap());
    refused(&mzpc(&[with.as_os_str(), "--extract-mzqc".as_ref(), out.as_os_str()]), "exists");
    refused(&mzpc(&[plain.as_os_str(), "--extract-mzqc".as_ref(), dir.join("none.mzQC").as_os_str()]), "holds no mzQC");

    // Both archives read back through the index to the same spectra.
    let (a, b) = (dir.join("plain.mzML"), dir.join("with.mzML"));
    ok(&convert(&plain, &a, &[]));
    ok(&convert(&with, &b, &[]));
    let spectra = |p: &Path| std::fs::read_to_string(p).unwrap().matches("<spectrum ").count();
    assert_eq!((spectra(&a), spectra(&b)), (4, 4));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A corrupted member is not extracted: the SHA-512 the index records is checked.
#[test]
fn a_member_that_fails_its_checksum_is_not_extracted() {
    use std::io::Write;
    let dir = scratch("checksum");
    let with = dir.join("with.mzpeak");
    ok(&convert(TINY.as_ref(), &with, &["--mzqc".as_ref(), MZQC.as_ref()]));
    let bad = dir.join("bad.mzpeak");
    let mut zin = zip::ZipArchive::new(File::open(&with).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(File::create(&bad).unwrap());
    for i in 0..zin.len() {
        let e = zin.by_index(i).unwrap();
        if e.name() == "run.mzQC" {
            drop(e);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zout.start_file("run.mzQC", opts).unwrap();
            let mut bytes = std::fs::read(MZQC).unwrap();
            bytes[10] ^= 1;
            zout.write_all(&bytes).unwrap();
        } else {
            zout.raw_copy_file(e).unwrap();
        }
    }
    zout.finish().unwrap();
    let out = dir.join("x.mzQC");
    refused(&mzpc(&[bad.as_os_str(), "--extract-mzqc".as_ref(), out.as_os_str()]), "does not match the SHA-512");
    assert!(!out.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Adding to an existing archive writes a NEW archive: the input is untouched, every other member
/// is copied byte for byte with its index entry, and an mzQC already there is replaced only when
/// dropped on purpose.
#[test]
fn add_to_an_existing_archive_writes_a_new_one() {
    let dir = scratch("existing");
    let src = dir.join("src.mzpeak");
    ok(&convert(TINY.as_ref(), &src, &[]));
    let before = std::fs::read(&src).unwrap();
    let with = dir.join("with.mzpeak");
    ok(&convert(&src, &with, &["--mzqc".as_ref(), MZQC.as_ref()]));
    assert_eq!(std::fs::read(&src).unwrap(), before, "the input archive changed");
    assert_fastag_entry(&with);
    let (src_index, with_index) = (index(&src), index(&with));
    for name in members(&src).iter().filter(|n| *n != "mzpeak_index.json") {
        assert_eq!(member(&src, name), member(&with, name), "{name} differs");
        assert_eq!(entry(&src_index, name), entry(&with_index, name), "the index entry of {name} differs");
    }

    refused(&convert(&with, &dir.join("again.mzpeak"), &["--mzqc".as_ref(), MZQC.as_ref()]), "already holds an mzQC");
    let replaced = dir.join("replaced.mzpeak");
    ok(&convert(&with, &replaced, &["--mzqc".as_ref(), MZQC.as_ref(), "--drop-aux".as_ref(), "run.mzQC".as_ref()]));
    assert_fastag_entry(&replaced);
    let _ = std::fs::remove_dir_all(&dir);
}

/// SDRF and mzQC in one archive, at conversion and added later; the SDRF entry has the spec's entity
/// type `other` (data kind `sdrf`), and an archive written with the old `sample-metadata` still takes
/// an mzQC, its SDRF entry carried as it is.
#[test]
fn sdrf_and_mzqc_together() {
    let dir = scratch("sdrf");
    let sdrf = dir.join("PXD000001.sdrf.tsv");
    std::fs::write(&sdrf, "source name\tassay name\nS1\tA1\n").unwrap();
    let both = dir.join("both.mzpeak");
    ok(&convert(TINY.as_ref(), &both, &["--sdrf".as_ref(), sdrf.as_os_str(), "--mzqc".as_ref(), MZQC.as_ref()]));
    assert_fastag_entry(&both);
    let idx = index(&both);
    let s = entry(&idx, "sample_metadata/sdrf.tsv").unwrap();
    assert_eq!((&s["entity_type"], &s["data_kind"]), (&"other".into(), &"sdrf".into()));
    assert_eq!(idx["metadata"]["sample_metadata"]["member"], "sample_metadata/sdrf.tsv");
    let r = mzpc(&[both.as_os_str()]);
    ok(&r);
    let stdout = String::from_utf8_lossy(&r.stdout);
    assert!(stdout.contains("other members: 2") && stdout.contains("sample_metadata/sdrf.tsv (sdrf)"), "{stdout}");

    // An archive as 0.19.2 wrote it: the SDRF under entity type `sample-metadata`.
    let sdrf_only = dir.join("sdrf_only.mzpeak");
    ok(&convert(TINY.as_ref(), &sdrf_only, &["--sdrf".as_ref(), sdrf.as_os_str()]));
    let legacy = dir.join("legacy.mzpeak");
    rewrite_index(&sdrf_only, &legacy, |index| {
        let e = index["files"].as_array_mut().unwrap().iter_mut().find(|f| f["data_kind"] == "sdrf").unwrap();
        e["entity_type"] = "sample-metadata".into();
    }, &[]);
    let r = mzpc(&[legacy.as_os_str()]);
    ok(&r);
    assert!(String::from_utf8_lossy(&r.stdout).contains("sample_metadata/sdrf.tsv (sdrf)"));
    let added = dir.join("added.mzpeak");
    ok(&convert(&legacy, &added, &["--mzqc".as_ref(), MZQC.as_ref()]));
    assert_fastag_entry(&added);
    assert_eq!(entry(&index(&added), "sample_metadata/sdrf.tsv").unwrap()["entity_type"], "sample-metadata");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `src` copied to `dst` with its index edited and `extra` members appended (stored).
fn rewrite_index(src: &Path, dst: &Path, edit: impl FnOnce(&mut serde_json::Value), extra: &[(&str, &[u8])]) {
    use std::io::Write;
    let mut idx = index(src);
    edit(&mut idx);
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut zin = zip::ZipArchive::new(File::open(src).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(File::create(dst).unwrap());
    for i in 0..zin.len() {
        let e = zin.by_index(i).unwrap();
        if e.name() != "mzpeak_index.json" {
            zout.raw_copy_file(e).unwrap();
        }
    }
    for (name, bytes) in extra {
        zout.start_file(*name, stored).unwrap();
        zout.write_all(bytes).unwrap();
    }
    zout.start_file("mzpeak_index.json", stored).unwrap();
    zout.write_all(&serde_json::to_vec(&idx).unwrap()).unwrap();
    zout.finish().unwrap();
}

/// A signed archive is refused, with the reason, and nothing is written.
#[test]
fn a_signed_archive_is_refused() {
    let dir = scratch("signed");
    let src = dir.join("src.mzpeak");
    ok(&convert(TINY.as_ref(), &src, &[]));
    let signed = dir.join("signed.mzpeak");
    rewrite_index(&src, &signed, |index| {
        index["files"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "provenance.parquet", "entity_type": "provenance", "data_kind": "signature"
        }));
    }, &[("provenance.parquet", b"PAR1 synthetic, never read")]);
    let out = dir.join("out.mzpeak");
    refused(&convert(&signed, &out, &["--mzqc".as_ref(), MZQC.as_ref()]), "is signed (provenance member provenance.parquet)");
    assert!(!out.exists());
    assert!(!dir.join("out.mzpeak.tmp").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// What is not an mzQC 1.x file is refused before anything is written, and so is an mzML output.
#[test]
fn bad_input_and_mzml_output_are_refused() {
    let dir = scratch("refusals");
    let not_json = dir.join("qc.mzQC");
    std::fs::write(&not_json, "metric\tvalue\n").unwrap();
    let out = dir.join("out.mzpeak");
    refused(&convert(TINY.as_ref(), &out, &["--mzqc".as_ref(), not_json.as_os_str()]), "not a JSON file");
    let v2 = dir.join("v2.mzQC");
    std::fs::write(&v2, r#"{"mzQC": {"version": "2.0.0"}}"#).unwrap();
    refused(&convert(TINY.as_ref(), &out, &["--mzqc".as_ref(), v2.as_os_str()]), "only mzQC 1.x");
    refused(&convert(TINY.as_ref(), &out, &["--mzqc".as_ref(), dir.join("missing.mzQC").as_os_str()]), "reading --mzqc");
    assert!(!out.exists());
    refused(&convert(TINY.as_ref(), &dir.join("out.mzML"), &["--mzqc".as_ref(), MZQC.as_ref()]), "--mzqc");
    refused(&mzpc(&[TINY.as_ref(), "--mzqc".as_ref(), MZQC.as_ref()]), "there is no -o");
    refused(&mzpc(&[TINY.as_ref(), "--extract-mzqc".as_ref(), dir.join("x.mzQC").as_os_str()]), "give it a .mzpeak");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Paths are handled as paths, never split on '/': the source's name never reaches the member name
/// (here a name with a space and a backslash, which a Windows path would read as a separator), and
/// extraction creates the platform-joined parent directories of its destination.
#[test]
fn paths_are_not_assumed_to_use_slashes() {
    let dir = scratch("paths");
    let qc_dir = dir.join("QC reports").join("run 1");
    std::fs::create_dir_all(&qc_dir).unwrap();
    #[cfg(not(windows))]
    let source = qc_dir.join("C:\\data\\run 1.mzQC");
    #[cfg(windows)]
    let source = qc_dir.join("run 1.mzQC");
    std::fs::copy(MZQC, &source).unwrap();
    let out_dir = dir.join("out put");
    std::fs::create_dir_all(&out_dir).unwrap();
    let archive = out_dir.join("run 1.mzpeak");
    ok(&convert(TINY.as_ref(), &archive, &["--mzqc".as_ref(), source.as_os_str()]));
    assert!(members(&archive).iter().all(|m| !m.contains('\\') && !m.contains("run 1")), "{:?}", members(&archive));
    assert_fastag_entry(&archive);
    let dest = dir.join("extracted").join("nested dir").join("run 1.mzQC");
    ok(&mzpc(&[archive.as_os_str(), "--extract-mzqc".as_ref(), dest.as_os_str()]));
    assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(MZQC).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}
