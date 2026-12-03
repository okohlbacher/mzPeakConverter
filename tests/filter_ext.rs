//! The `.mzpeak → .mzpeak` lane's member and signal options: `--keep-aux` (the counterpart of
//! `--drop-aux`), `--add-file` (a file streamed in as an `other` member), `--extract` /
//! `--extract-dir` (members written out, checked against the index's SHA-512) and `--mz` (the points
//! of each spectrum cut to an m/z range, per MS level).
//!
//! The `--mz` tests read the source and the output back through the vendored reader and check that
//! every point the range keeps comes back bit for bit, with its intensity and every other per-point
//! array (ion mobility) in lockstep, and that no point in range was lost; and that the per-spectrum
//! summaries in `spectra_metadata` describe the kept points.
//!
//! Each test converts its fixture into a scratch directory of its own. When `FILTER_EXT_VALIDATOR`
//! names an mzPeak validator executable, every archive a test writes is also run through it.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use arrow::array::{AsArray, RecordBatch};
use arrow::datatypes::{DataType, Float64Type, UInt64Type};
use mzdata::prelude::*;
use mzdata::spectrum::ArrayType;
use mzpeak_prototyping::MzPeakReader;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use sha2::Digest;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
/// timsTOF PASEF centroids through msconvert's combineIonMobilitySpectra: an ion mobility per peak.
const PASEF: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pasef_combineims_centroid.pwiz.mzML");
/// Centroids on a fixed-point m/z lattice: stored as grid chunks.
const LATTICE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/mz_lattice_1e4.mzML");
/// mzdata's 48-spectrum Thermo run: profile MS1 (numpress-linear chunks), the trailer facets.
const SMALL_RAW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW");

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-filter-ext-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn mzpc(args: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).args(args).output().expect("failed to run mzpeak-convert")
}

/// `mzpeak-convert <input> -o <output> --force <extra…>`, validated when a validator is configured.
fn convert(input: &Path, output: &Path, extra: &[&str]) -> Output {
    let mut args: Vec<&OsStr> = vec![input.as_os_str(), "-o".as_ref(), output.as_os_str(), "--force".as_ref()];
    args.extend(extra.iter().map(OsStr::new));
    let out = mzpc(&args);
    if out.status.success() {
        validate(output);
    }
    out
}

fn validate(archive: &Path) {
    let Ok(validator) = std::env::var("FILTER_EXT_VALIDATOR") else { return };
    let out = Command::new(&validator).arg(archive).output().expect("failed to run the validator");
    assert!(
        out.status.success(),
        "{validator} rejects {}:\n{}\n{}",
        archive.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn ok(r: &Output) {
    assert!(r.status.success(), "exit {:?}; stderr:\n{}", r.status.code(), String::from_utf8_lossy(&r.stderr));
}

fn refused(r: &Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(
        !r.status.success() && stderr.contains(needle),
        "expected a refusal naming {needle:?}; exit {:?}, stderr:\n{stderr}",
        r.status.code()
    );
}

fn stderr(r: &Output) -> String {
    String::from_utf8_lossy(&r.stderr).into_owned()
}

fn source(fixture: &str, dir: &Path, extra: &[&str]) -> PathBuf {
    let archive = dir.join("src.mzpeak");
    ok(&convert(Path::new(fixture), &archive, extra));
    archive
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

fn table(archive: &Path, name: &str) -> RecordBatch {
    let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(archive, name))).unwrap();
    let schema = b.schema().clone();
    let batches: Vec<_> = b.build().unwrap().map(Result::unwrap).collect();
    arrow::compute::concat_batches(&schema, &batches).unwrap()
}

fn f64_col(t: &RecordBatch, name: &str) -> Vec<Option<f64>> {
    let c = arrow::compute::cast(t.column_by_name(name).unwrap_or_else(|| panic!("no {name}")), &DataType::Float64).unwrap();
    c.as_primitive::<Float64Type>().iter().collect()
}

fn u64_col(t: &RecordBatch, name: &str) -> Vec<Option<u64>> {
    let c = arrow::compute::cast(t.column_by_name(name).unwrap_or_else(|| panic!("no {name}")), &DataType::UInt64).unwrap();
    c.as_primitive::<UInt64Type>().iter().collect()
}

/// `src` copied to `dst` with its index edited and `extra` members appended (stored).
fn rewrite_index(src: &Path, dst: &Path, edit: impl FnOnce(&mut serde_json::Value), extra: &[(&str, &[u8])]) {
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

/// An archive of TINY with two text members added: `notes/a.txt`, `notes/b.txt`.
fn with_notes(dir: &Path) -> PathBuf {
    let src = source(TINY, dir, &[]);
    let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
    std::fs::write(&a, b"note a\n").unwrap();
    std::fs::write(&b, b"note b\n").unwrap();
    let out = dir.join("notes.mzpeak");
    ok(&convert(&src, &out, &["--add-file", &format!("{}=notes/a.txt", a.display()), "--add-file", &format!("{}=notes/b.txt", b.display())]));
    out
}

// ── --keep-aux ──────────────────────────────────────────────────────────────────────────────────

/// `--keep-aux` keeps the matching auxiliary members and every core facet; `--drop-aux` wins over it.
#[test]
fn keep_aux_keeps_matching_aux_members_and_every_core_facet() {
    let dir = scratch("keep");
    let src = with_notes(&dir);
    let core: Vec<String> = members(&src).into_iter().filter(|m| m.ends_with(".parquet")).collect();
    assert!(core.len() >= 6, "{core:?}");

    let out = dir.join("keep.mzpeak");
    ok(&convert(&src, &out, &["--keep-aux", "notes/a*"]));
    let names = members(&out);
    assert!(names.contains(&"notes/a.txt".to_string()) && !names.contains(&"notes/b.txt".to_string()), "{names:?}");
    for c in &core {
        assert!(names.contains(c), "core facet {c} was dropped: {names:?}");
        assert_eq!(member(&out, c), member(&src, c), "{c} is not copied byte for byte");
    }
    let idx = index(&out);
    assert!(entry(&idx, "notes/b.txt").is_none(), "the dropped member stays in the index");
    assert_eq!(idx["metadata"]["filter"]["kept_aux"], serde_json::json!(["notes/a*"]));
    assert_eq!(idx["metadata"]["filter"]["dropped_aux"], serde_json::json!(["notes/b.txt"]));

    // A glob naming a core facet keeps nothing more and drops nothing core.
    let out = dir.join("core_glob.mzpeak");
    ok(&convert(&src, &out, &["--keep-aux", "*.parquet"]));
    let names = members(&out);
    assert!(!names.iter().any(|n| n.starts_with("notes/")), "{names:?}");
    assert!(core.iter().all(|c| names.contains(c)));

    // Precedence: a member both name is dropped.
    let out = dir.join("both.mzpeak");
    ok(&convert(&src, &out, &["--keep-aux", "notes/*", "--drop-aux", "notes/b.txt"]));
    let names = members(&out);
    assert!(names.contains(&"notes/a.txt".to_string()) && !names.contains(&"notes/b.txt".to_string()), "{names:?}");

    // A glob that matches nothing is warned about.
    let out = dir.join("none.mzpeak");
    let r = convert(&src, &out, &["--keep-aux", "nothing/*"]);
    ok(&r);
    assert!(stderr(&r).contains("matches no auxiliary member"), "{}", stderr(&r));
    assert!(!members(&out).iter().any(|n| n.starts_with("notes/")));
}

/// The vendor members of a Thermo archive are auxiliary: `--keep-aux` can keep one of them alone.
#[test]
fn keep_aux_on_vendor_members() {
    let dir = scratch("keep_vendor");
    let src = source(SMALL_RAW, &dir, &[]);
    let vendor: Vec<String> = members(&src).into_iter().filter(|m| m.starts_with("vendor")).collect();
    assert!(vendor.len() >= 2, "{vendor:?}");
    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--keep-aux", "vendor_status_log.parquet"]));
    let left: Vec<String> = members(&out).into_iter().filter(|m| m.starts_with("vendor")).collect();
    assert_eq!(left, ["vendor_status_log.parquet"]);
}

// ── --add-file ──────────────────────────────────────────────────────────────────────────────────

#[test]
fn add_file_streams_a_member_with_an_other_entry_and_its_sha512() {
    let dir = scratch("add");
    let src = source(TINY, &dir, &[]);
    let png = dir.join("photo.png");
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&png, &bytes).unwrap();
    let pdf = dir.join("report.pdf");
    std::fs::write(&pdf, b"%PDF-1.4 synthetic").unwrap();

    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--add-file", png.to_str().unwrap(), "--add-file", &format!("{}=docs/run report.pdf", pdf.display())]));
    assert_eq!(member(&out, "photo.png"), bytes);
    assert_eq!(member(&out, "docs/run report.pdf"), b"%PDF-1.4 synthetic");
    let idx = index(&out);
    for (name, content) in [("photo.png", bytes.as_slice()), ("docs/run report.pdf", b"%PDF-1.4 synthetic".as_slice())] {
        let e = entry(&idx, name).unwrap_or_else(|| panic!("{name} is not in the index"));
        assert_eq!(e["entity_type"], "other");
        assert_eq!(e["data_kind"], "other");
        assert_eq!(e["parameters"], serde_json::json!([]));
        assert_eq!(e["checksum"], sha512(content), "{name}");
    }
    assert_eq!(idx["metadata"]["filter"]["added_files"], serde_json::json!(["photo.png", "docs/run report.pdf"]));
    assert_eq!(idx["metadata"]["filter"]["injected_aux"], serde_json::json!(["photo.png", "docs/run report.pdf"]));
    // The spectra are copied, not rewritten.
    assert_eq!(member(&out, "spectra_data.parquet"), member(&src, "spectra_data.parquet"));

    // A member of that name already there: refused, unless it is dropped in the same run.
    let again = dir.join("again.mzpeak");
    refused(&convert(&out, &again, &["--add-file", png.to_str().unwrap()]), "is already a member of the archive");
    ok(&convert(&out, &again, &["--add-file", pdf.to_str().unwrap(), "--add-file", &format!("{}=photo.png", pdf.display()), "--drop-aux", "photo.png"]));
    assert_eq!(member(&again, "photo.png"), b"%PDF-1.4 synthetic");
    assert_eq!(entry(&index(&again), "photo.png").unwrap()["checksum"], sha512(b"%PDF-1.4 synthetic"));
    assert_eq!(members(&again).iter().filter(|m| *m == "photo.png").count(), 1);
}

#[test]
fn add_file_refuses_reserved_and_unsafe_names() {
    let dir = scratch("add_refused");
    let src = source(TINY, &dir, &[]);
    let file = dir.join("x.txt");
    std::fs::write(&file, b"x").unwrap();
    let f = file.display().to_string();
    let out = dir.join("out.mzpeak");
    for (name, why) in [
        ("mzpeak_index.json", "the archive index"),
        ("spectra_data.parquet", "core facet"),
        ("extra/chromatograms_metadata.parquet", "core facet"),
        ("provenance.parquet", "provenance"),
        ("/etc/passwd", "absolute"),
        ("C:/x.txt", "absolute"),
        ("../x.txt", "segment"),
        ("a/../../x.txt", "segment"),
        ("a//x.txt", "segment"),
        ("a/./x.txt", "segment"),
        ("dir/", "segment"),
        ("a\\x.txt", "backslash"),
        ("", "empty member name"),
    ] {
        refused(&convert(&src, &out, &["--add-file", &format!("{f}={name}")]), why);
        assert!(!out.exists(), "{name}: an output was written");
    }
    // Two files under one name.
    refused(&convert(&src, &out, &["--add-file", &f, "--add-file", &f]), "another --add-file member");
    // The name --mzqc embeds under.
    let mzqc = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mzqc/tiny.mzQC");
    refused(&convert(&src, &out, &["--mzqc", mzqc, "--add-file", &format!("{f}=run.mzQC")]), "the --mzqc member");
    // A missing file.
    refused(&convert(&src, &out, &["--add-file", &dir.join("missing.bin").display().to_string()]), "cannot read it");
    // Not on a raw input, nor on the mzML export.
    refused(&convert(Path::new(TINY), &dir.join("raw.mzpeak"), &["--add-file", &f]), "--add-file apply only to a `.mzpeak` input");
    refused(&convert(&src, &dir.join("out.mzML"), &["--add-file", &f]), "--add-file");
    // A file that a dedicated option embeds is pointed there.
    let qc = dir.join("run.mzQC");
    std::fs::copy(mzqc, &qc).unwrap();
    let r = convert(&src, &out, &["--add-file", qc.to_str().unwrap()]);
    ok(&r);
    assert!(stderr(&r).contains("by --mzqc"), "{}", stderr(&r));
}

#[test]
fn add_file_refuses_a_signed_archive() {
    let dir = scratch("add_signed");
    let src = source(TINY, &dir, &[]);
    let signed = dir.join("signed.mzpeak");
    rewrite_index(&src, &signed, |index| {
        index["files"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "provenance.parquet", "entity_type": "provenance", "data_kind": "signature"
        }));
    }, &[("provenance.parquet", b"PAR1 synthetic, never read")]);
    let file = dir.join("x.txt");
    std::fs::write(&file, b"x").unwrap();
    let out = dir.join("out.mzpeak");
    refused(&convert(&signed, &out, &["--add-file", file.to_str().unwrap()]), "is signed (provenance member provenance.parquet)");
    assert!(!out.exists());
}

// ── --extract ───────────────────────────────────────────────────────────────────────────────────

fn extract(archive: &Path, dir: &Path, globs: &[&str], extra: &[&str]) -> Output {
    let mut args: Vec<&OsStr> = vec![archive.as_os_str()];
    for g in globs {
        args.push("--extract".as_ref());
        args.push(OsStr::new(g));
    }
    args.push("--extract-dir".as_ref());
    args.push(dir.as_os_str());
    args.extend(extra.iter().map(OsStr::new));
    mzpc(&args)
}

#[test]
fn extract_writes_checked_members_below_the_directory() {
    let dir = scratch("extract");
    let src = with_notes(&dir);
    let to = dir.join("out");
    let r = extract(&src, &to, &["notes/*", "spectra_peaks.parquet"], &[]);
    ok(&r);
    assert_eq!(std::fs::read(to.join("notes/a.txt")).unwrap(), b"note a\n");
    assert_eq!(std::fs::read(to.join("notes/b.txt")).unwrap(), b"note b\n");
    assert_eq!(std::fs::read(to.join("spectra_peaks.parquet")).unwrap(), member(&src, "spectra_peaks.parquet"));
    assert!(String::from_utf8_lossy(&r.stdout).contains("SHA-512 checked"));
    assert!(!to.join("notes/a.txt.tmp").exists());

    // An existing file needs --force; nothing is written before the check.
    std::fs::write(to.join("notes/a.txt"), b"changed").unwrap();
    std::fs::remove_file(to.join("notes/b.txt")).unwrap();
    refused(&extract(&src, &to, &["notes/*"], &[]), "exists (use --force to overwrite)");
    assert_eq!(std::fs::read(to.join("notes/a.txt")).unwrap(), b"changed");
    assert!(!to.join("notes/b.txt").exists(), "a file was extracted before the refusal");
    ok(&extract(&src, &to, &["notes/*"], &["--force"]));
    assert_eq!(std::fs::read(to.join("notes/a.txt")).unwrap(), b"note a\n");

    // The index has no checksum of its own: extracted, with a warning.
    let r = extract(&src, &to, &["mzpeak_index.json"], &[]);
    ok(&r);
    assert!(stderr(&r).contains("no SHA-512 in the archive index"), "{}", stderr(&r));
    assert_eq!(std::fs::read(to.join("mzpeak_index.json")).unwrap(), member(&src, "mzpeak_index.json"));

    // No match, -o, a lone --extract-dir: refused.
    refused(&extract(&src, &to, &["nothing*"], &[]), "no member of");
    refused(&mzpc(&[src.as_os_str(), "--extract".as_ref(), "notes/*".as_ref(), "-o".as_ref(), dir.join("x.mzpeak").as_os_str()]), "no -o");
    refused(&mzpc(&[src.as_os_str(), "--extract-dir".as_ref(), to.as_os_str()]), "give --extract GLOB too");
    refused(&mzpc(&[OsStr::new(TINY), "--extract".as_ref(), "*".as_ref()]), "give it a .mzpeak");

    // --extract-mzqc still works beside it.
    let mzqc = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mzqc/tiny.mzQC");
    let qc_archive = dir.join("qc.mzpeak");
    ok(&convert(&src, &qc_archive, &["--mzqc", mzqc]));
    let qc_out = dir.join("qc/back.mzQC");
    ok(&mzpc(&[qc_archive.as_os_str(), "--extract-mzqc".as_ref(), qc_out.as_os_str()]));
    assert_eq!(std::fs::read(&qc_out).unwrap(), std::fs::read(mzqc).unwrap());
}

/// A member whose name would leave the directory (zip slip) is refused before anything is written;
/// a member that fails its checksum is not written.
#[test]
fn extract_refuses_zip_slip_and_a_bad_checksum() {
    let dir = scratch("extract_slip");
    let src = source(TINY, &dir, &[]);
    let evil = dir.join("evil.mzpeak");
    rewrite_index(&src, &evil, |index| {
        index["files"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "../escaped.txt", "entity_type": "other", "data_kind": "other",
            "checksum": sha512(b"escaped")
        }));
    }, &[("../escaped.txt", b"escaped")]);
    let to = dir.join("deep/out");
    refused(&extract(&evil, &to, &["*"], &[]), "would be written outside");
    assert!(!dir.join("deep/escaped.txt").exists() && !to.exists(), "something was extracted");

    let bad = dir.join("bad.mzpeak");
    rewrite_index(&src, &bad, |index| {
        index["files"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "note.txt", "entity_type": "other", "data_kind": "other", "checksum": sha512(b"something else")
        }));
    }, &[("note.txt", b"the bytes")]);
    refused(&extract(&bad, &to, &["note.txt"], &[]), "does not match the SHA-512");
    assert!(!to.join("note.txt").exists() && !to.join("note.txt.tmp").exists());
}

// ── --mz ────────────────────────────────────────────────────────────────────────────────────────

/// One spectrum's signal as the reader decodes it: m/z and every array, as f64.
type Signal = Vec<(ArrayType, Vec<f64>)>;

/// The spectrum indices with rows in an archive's `spectra_data` (`peaks` false) or `spectra_peaks`.
/// The reader's array calls are only for those: a spectrum with no row inside a row group's index
/// range is not looked up there (the high-level reader gates on the metadata's point counts).
fn present(archive: &Path, peaks: bool) -> std::collections::HashSet<u64> {
    let name = if peaks { "spectra_peaks.parquet" } else { "spectra_data.parquet" };
    if !members(archive).iter().any(|m| m == name) {
        return Default::default();
    }
    let t = table(archive, name);
    let s = t.column(0).as_struct();
    let c = arrow::compute::cast(s.column(0), &DataType::UInt64).unwrap();
    c.as_primitive::<UInt64Type>().iter().flatten().collect()
}

fn signal(reader: &mut MzPeakReader, index: u64, peaks: bool) -> Option<Signal> {
    thread_local! {
        static PRESENT: std::cell::RefCell<HashMap<(PathBuf, bool, String), std::collections::HashSet<u64>>> = Default::default();
    }
    let path = reader.path()?.to_path_buf();
    // The tests write several archives under one name in turn: the cache is per file version.
    let meta = std::fs::metadata(&path).ok()?;
    let version = format!("{}-{:?}", meta.len(), meta.modified().ok());
    let has = PRESENT.with(|p| {
        p.borrow_mut().entry((path.clone(), peaks, version)).or_insert_with(|| present(&path, peaks)).contains(&index)
    });
    if !has {
        return None;
    }
    let arrays = if peaks { reader.get_spectrum_peak_arrays_for(index).ok().flatten() } else { reader.get_spectrum_arrays(index).ok().flatten() }?;
    let mut out: Signal = arrays.iter().map(|(t, a)| (t.clone(), a.to_f64().unwrap().to_vec())).collect();
    out.sort_by_key(|(t, _)| format!("{t:?}"));
    Some(out)
}

fn mz_of(s: &Signal) -> &[f64] {
    &s.iter().find(|(t, _)| *t == ArrayType::MZArray).expect("an m/z array").1
}

/// For every spectrum and both signal facets: the filtered spectrum holds exactly the source's
/// points whose m/z lies in the spectrum's range (`range_of(ms_level)`), bit for bit, every array
/// cut in lockstep. Returns (points kept, points removed).
fn assert_roundtrip(src: &Path, out: &Path, range_of: &dyn Fn(u8) -> Option<(f64, f64)>) -> (usize, usize) {
    let meta = table(src, "spectra_metadata.parquet");
    let levels: HashMap<u64, u8> = u64_col(&meta, "index").into_iter().zip(u64_col(&meta, "ms_level"))
        .map(|(i, l)| (i.unwrap(), l.unwrap() as u8)).collect();
    let mut a = MzPeakReader::new(src).unwrap();
    let mut b = MzPeakReader::new(out).unwrap();
    assert_eq!(a.len(), b.len(), "the spectrum count changed");
    // A numpress chunk compressed under another fixed point moves its m/z by at most what the
    // filter block states; every other value comes back bit for bit.
    let block = &index(out)["metadata"]["filter"]["mz"];
    let tolerance = ["spectra_data", "spectra_peaks"].iter()
        .filter_map(|f| block[f]["numpress_max_abs_mz_change"].as_f64()).fold(0.0f64, f64::max);
    let (mut kept, mut removed) = (0, 0);
    for i in 0..a.len() as u64 {
        for peaks in [false, true] {
            let before = signal(&mut a, i, peaks);
            let after = signal(&mut b, i, peaks);
            let Some(before) = before.filter(|s| !mz_of(s).is_empty()) else {
                assert!(after.as_ref().is_none_or(|s| mz_of(s).is_empty()), "spectrum {i}: points appeared");
                continue;
            };
            let range = range_of(levels[&i]);
            let keep: Vec<usize> = mz_of(&before).iter().enumerate()
                .filter(|(_, mz)| range.is_none_or(|(lo, hi)| **mz >= lo && **mz <= hi)).map(|(j, _)| j).collect();
            removed += mz_of(&before).len() - keep.len();
            kept += keep.len();
            let after = after.unwrap_or_default();
            if keep.is_empty() {
                assert!(after.is_empty() || mz_of(&after).is_empty(), "spectrum {i} ({peaks}): points outside the range survived");
                continue;
            }
            assert_eq!(
                before.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>(),
                after.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>(),
                "spectrum {i}: the arrays differ"
            );
            let n = mz_of(&before).len();
            for ((t, x), (_, y)) in before.iter().zip(&after) {
                if x.len() != n {
                    // An array of another length than the m/z pairs with no point: kept whole.
                    assert_eq!(x.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), y.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), "spectrum {i}: {t:?}");
                    continue;
                }
                if *t == ArrayType::MZArray && tolerance > 0.0 {
                    assert_eq!(y.len(), keep.len(), "spectrum {i}: m/z count");
                    for (j, v) in keep.iter().zip(y) {
                        assert!((x[*j] - v).abs() <= tolerance, "spectrum {i}: m/z {} came back as {v}, beyond {tolerance}", x[*j]);
                    }
                    continue;
                }
                let want: Vec<u64> = keep.iter().map(|&j| x[j].to_bits()).collect();
                let got: Vec<u64> = y.iter().map(|v| v.to_bits()).collect();
                assert_eq!(got, want, "spectrum {i} ({}): {t:?} is not the kept points bit for bit", if peaks { "peaks" } else { "data" });
            }
        }
    }
    (kept, removed)
}

/// The refreshed summaries of `spectra_metadata` against the arrays the reader returns: for every
/// spectrum the filter changed, the point counts, TIC, base peak and observed m/z range.
fn assert_summaries(src: &Path, out: &Path) -> usize {
    let (before, after) = (table(src, "spectra_metadata.parquet"), table(out, "spectra_metadata.parquet"));
    let mut r = MzPeakReader::new(out).unwrap();
    let mut checked = 0;
    for row in 0..after.num_rows() {
        let i = u64_col(&after, "index")[row].unwrap();
        let data = signal(&mut r, i, false).filter(|s| !mz_of(s).is_empty());
        let peaks = signal(&mut r, i, true).filter(|s| !mz_of(s).is_empty());
        let (n_data, n_peaks) = (u64_col(&after, "number_of_data_points")[row], u64_col(&after, "number_of_peaks")[row]);
        let changed = n_data != u64_col(&before, "number_of_data_points")[row] || n_peaks != u64_col(&before, "number_of_peaks")[row];
        if !changed {
            continue;
        }
        checked += 1;
        let len = |s: &Option<Signal>| s.as_ref().map_or(0, |s| mz_of(s).len() as u64);
        if let Some(n) = n_data {
            assert_eq!(n, len(&data), "spectrum {i}: number_of_data_points");
        }
        if let (Some(n), Some(_)) = (n_peaks, &peaks) {
            assert_eq!(n, len(&peaks), "spectrum {i}: number_of_peaks");
        }
        let source = if u64_col(&before, "number_of_data_points")[row].is_some_and(|n| n > 0) { data } else { peaks };
        let tic = f64_col(&after, "total_ion_current")[row].unwrap();
        let (bp_mz, bp_int) = (f64_col(&after, "base_peak_mz")[row], f64_col(&after, "base_peak_intensity")[row]);
        let (lo, hi) = (f64_col(&after, "lowest_observed_mz")[row], f64_col(&after, "highest_observed_mz")[row]);
        match source {
            None => {
                assert_eq!(tic, 0.0, "spectrum {i}: an empty spectrum's TIC");
                assert!(bp_mz.is_none() && bp_int.is_none() && lo.is_none() && hi.is_none(), "spectrum {i}: an empty spectrum keeps a base peak or m/z range");
            }
            Some(s) => {
                let mz = mz_of(&s);
                let int = &s.iter().find(|(t, _)| *t == ArrayType::IntensityArray).unwrap().1;
                let sum: f64 = int.iter().sum();
                assert!((tic - sum).abs() <= 1e-6 * sum.abs().max(1.0), "spectrum {i}: TIC {tic} against {sum}");
                let top = int.iter().enumerate().fold(0, |best, (j, v)| if *v > int[best] { j } else { best });
                assert_eq!(bp_mz, Some(mz[top]), "spectrum {i}: base peak m/z");
                assert!((bp_int.unwrap() - int[top]).abs() <= 1e-6 * int[top].abs().max(1.0), "spectrum {i}: base peak intensity");
                assert_eq!(lo, mz.iter().copied().reduce(f64::min), "spectrum {i}: lowest observed m/z");
                assert_eq!(hi, mz.iter().copied().reduce(f64::max), "spectrum {i}: highest observed m/z");
            }
        }
    }
    checked
}

fn assert_declared(out: &Path) {
    let idx = index(out);
    let meta = &idx["metadata"];
    assert!(meta["transformations"].as_array().unwrap().iter().any(|t| t == "mz-range-filter"), "{:?}", meta["transformations"]);
    assert!(meta.get("fidelity").is_none(), "the fidelity block describes the source's points");
    assert!(meta["filter"]["dropped_index_blocks"].as_array().is_some_and(|b| b.iter().any(|x| x == "fidelity")));
    assert!(meta["filter"]["mz"].is_object());
    let methods = meta["data_processing_method_list"].as_array().unwrap();
    assert!(methods.iter().any(|m| m["methods"][0]["parameters"][0]["value"].as_str().is_some_and(|v| v.contains(" mz=["))));
}

/// Delta chunks (the TINY profile), numpress-linear (the PASEF centroids), and the point layout.
#[test]
fn mz_cuts_chunked_and_point_layouts_bit_exactly() {
    let dir = scratch("mz_layouts");
    for (fixture, extra, range) in [
        (TINY, &[][..], (5.0, 12.5)),
        (TINY, &["--layout", "point"][..], (5.0, 12.5)),
        (PASEF, &[][..], (400.0, 900.0)),
        (PASEF, &["--layout", "point"][..], (400.0, 900.0)),
        (LATTICE, &[][..], (200.0, 600.0)),
    ] {
        let src = dir.join("src.mzpeak");
        ok(&convert(Path::new(fixture), &src, extra));
        let out = dir.join("out.mzpeak");
        let arg = format!("{}-{}", range.0, range.1);
        ok(&convert(&src, &out, &["--mz", &arg]));
        let (kept, removed) = assert_roundtrip(&src, &out, &|_| Some(range));
        assert!(kept > 0 && removed > 0, "{fixture} {extra:?}: kept {kept}, removed {removed}");
        assert!(assert_summaries(&src, &out) > 0, "{fixture} {extra:?}: no spectrum summary was checked");
        assert_declared(&out);
        // A second cut to a narrower range is a cut of the cut.
        let narrower = dir.join("narrower.mzpeak");
        let arg = format!("{}-{}", range.0 + 1.0, range.1 - 1.0);
        ok(&convert(&out, &narrower, &["--mz", &arg]));
        assert_roundtrip(&src, &narrower, &|_| Some((range.0 + 1.0, range.1 - 1.0)));
    }
}

/// The PASEF peaks carry an ion mobility each: it is cut with the m/z.
#[test]
fn ion_mobility_follows_the_mz_cut() {
    let dir = scratch("mz_ims");
    let src = source(PASEF, &dir, &[]);
    let mut r = MzPeakReader::new(&src).unwrap();
    let s = signal(&mut r, 0, true).unwrap();
    assert!(s.iter().any(|(t, _)| matches!(t, ArrayType::MeanInverseReducedIonMobilityArray | ArrayType::IonMobilityArray | ArrayType::RawIonMobilityArray)), "{:?}", s.iter().map(|x| &x.0).collect::<Vec<_>>());
    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--mz", "500-700"]));
    assert_roundtrip(&src, &out, &|_| Some((500.0, 700.0)));
}

/// A per-point array the schema has no column for rides in the metadata row's `auxiliary_arrays`:
/// cut with the points (its `items` count with it). One of another length than the m/z is kept whole.
#[test]
fn auxiliary_arrays_follow_the_cut() {
    use mzdata::spectrum::{BinaryDataArrayType, DataArray, SignalContinuity};
    use mzpeak_prototyping::chunk_series::ChunkingStrategy;
    let dir = scratch("mz_aux");
    let mut source = mzdata::MZReader::open_path(TINY).unwrap();
    let profile = source.get_spectrum_by_index(1).unwrap();
    let n = profile.raw_arrays().unwrap().mzs().unwrap().len();
    for (tag, encoding) in [("point", None), ("chunk", Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 })), ("delta", Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))] {
        // Spectrum 0 has no extra array, so the writer's schema has no column for it, and the
        // others carry theirs in `auxiliary_arrays`: spectrum 1 one value per point, spectrum 2 two more.
        let spectra: Vec<_> = [None, Some(n), Some(n + 2)].into_iter().enumerate().map(|(i, extra)| {
            let mut spectrum = profile.clone();
            spectrum.description.index = i;
            spectrum.description.id = format!("scan={}", i + 1);
            spectrum.description.signal_continuity = SignalContinuity::Profile;
            if let Some(len) = extra {
                let mut array = DataArray::from_name_and_type(&ArrayType::SignalToNoiseArray, BinaryDataArrayType::Float64);
                array.extend_iter((0..len).map(|j| 0.5 + j as f64)).unwrap();
                spectrum.arrays.as_mut().unwrap().add(array);
            }
            spectrum
        }).collect();
        let mut container = std::io::Cursor::new(Vec::new());
        let mut writer = mzpeak_prototyping::MzPeakWriter::<std::io::Cursor<Vec<u8>>>::builder()
            .chunked_encoding(encoding.clone())
            .sample_array_types_from_spectra(spectra.iter().take(1).cloned())
            .build(&mut container, false);
        writer.copy_metadata_from(&source);
        writer.write_all_owned(spectra.into_iter()).unwrap();
        writer.finish().unwrap();
        drop(writer);
        let src = dir.join(format!("{tag}.mzpeak"));
        std::fs::write(&src, container.into_inner()).unwrap();
        let meta = table(&src, "spectra_metadata.parquet");
        assert_eq!(u64_col(&meta, "number_of_auxiliary_arrays"), [Some(0), Some(1), Some(1)], "{tag}");

        let out = dir.join(format!("{tag}_cut.mzpeak"));
        let r = convert(&src, &out, &["--mz", "5-12"]);
        ok(&r);
        assert!(stderr(&r).contains("is not one per stored point; --mz keeps it whole"), "{tag}: {}", stderr(&r));
        let (kept, removed) = assert_roundtrip(&src, &out, &|_| Some((5.0, 12.0)));
        assert!(kept > 0 && removed > 0, "{tag}");
        let items: Vec<i64> = {
            let t = table(&out, "spectra_metadata.parquet");
            let lists = t.column_by_name("auxiliary_arrays").unwrap().as_list::<i64>().clone();
            lists.iter().flatten().flat_map(|a| {
                let a = a.as_struct().clone();
                let c = arrow::compute::cast(a.column_by_name("items").unwrap(), &DataType::Int64).unwrap();
                c.as_primitive::<arrow::datatypes::Int64Type>().values().to_vec()
            }).collect()
        };
        let per_point = signal(&mut MzPeakReader::new(&out).unwrap(), 1, false).map_or(0, |s| mz_of(&s).len() as i64);
        assert_eq!(items, [per_point, n as i64 + 2], "{tag}: the items counts");
    }
}

/// `LEVEL:MIN-MAX` overrides the general range for that level; a level with no range is untouched.
#[test]
fn a_level_range_overrides_the_general_one() {
    let dir = scratch("mz_levels");
    let src = source(SMALL_RAW, &dir, &[]);
    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--mz", "400-800", "--mz", "2:200-1000"]));
    let (kept, removed) = assert_roundtrip(&src, &out, &|l| Some(if l == 2 { (200.0, 1000.0) } else { (400.0, 800.0) }));
    assert!(kept > 0 && removed > 0);
    assert!(assert_summaries(&src, &out) > 0);
    assert_declared(&out);
    let block = &index(&out)["metadata"]["filter"]["mz"];
    assert_eq!(block["all_levels"], serde_json::json!([400.0, 800.0]));
    assert_eq!(block["levels"]["2"], serde_json::json!([200.0, 1000.0]));

    // Only MS2 cut: MS1 spectra come back whole.
    let only = dir.join("only.mzpeak");
    ok(&convert(&src, &only, &["--mz", "2:300-"]));
    assert_roundtrip(&src, &only, &|l| (l == 2).then_some((300.0, f64::INFINITY)));
    // The trailer facets and the chromatograms are copied as they are.
    for m in ["vendor_scan_trailers.parquet", "chromatograms_data.parquet"] {
        assert_eq!(member(&only, m), member(&src, m), "{m}");
    }
}

/// A range that keeps nothing leaves every spectrum, with zero points, a zero TIC and no base peak.
#[test]
fn spectra_left_empty_stay_with_zero_points() {
    let dir = scratch("mz_empty");
    let src = source(SMALL_RAW, &dir, &[]);
    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--mz", "1-2"]));
    let (kept, removed) = assert_roundtrip(&src, &out, &|_| Some((1.0, 2.0)));
    assert_eq!(kept, 0);
    assert!(removed > 0);
    let meta = table(&out, "spectra_metadata.parquet");
    assert_eq!(meta.num_rows(), table(&src, "spectra_metadata.parquet").num_rows());
    assert!(f64_col(&meta, "total_ion_current").iter().all(|t| *t == Some(0.0)));
    assert!(f64_col(&meta, "base_peak_mz").iter().all(Option::is_none));
    assert!(u64_col(&meta, "number_of_data_points").iter().all(|n| n.is_none_or(|n| n == 0)));
    assert!(u64_col(&meta, "number_of_peaks").iter().all(|n| n.is_none_or(|n| n == 0)));
    assert!(assert_summaries(&src, &out) > 0);
    // The archive reads: exported to mzML, every spectrum is there, with no points.
    let mzml = dir.join("out.mzML");
    ok(&mzpc(&[out.as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()]));
    let text = std::fs::read_to_string(&mzml).unwrap();
    assert_eq!(text.matches("<spectrum ").count(), meta.num_rows());
    assert!(text.contains("defaultArrayLength=\"0\""));
}

/// A range covering every point changes no signal member and declares nothing.
#[test]
fn a_range_covering_everything_changes_no_member() {
    let dir = scratch("mz_all");
    let src = source(SMALL_RAW, &dir, &[]);
    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--mz", "0-"]));
    for m in members(&src).into_iter().filter(|m| m != "mzpeak_index.json") {
        assert_eq!(member(&out, &m), member(&src, &m), "{m} changed");
    }
    let meta = &index(&out)["metadata"];
    assert!(!meta["transformations"].as_array().is_some_and(|t| t.iter().any(|x| x == "mz-range-filter")));
    assert!(meta.get("fidelity").is_some());
    assert_eq!(meta["filter"]["mz"]["spectra_data"]["points_removed"], 0);
}

/// `--mz` with the spectrum filters: the cut and the renumbering compose.
#[test]
fn mz_composes_with_rt_and_ms_level() {
    let dir = scratch("mz_rt");
    let src = source(SMALL_RAW, &dir, &[]);
    let out = dir.join("out.mzpeak");
    ok(&convert(&src, &out, &["--mz", "300-900", "--ms-level", "1"]));
    let ms1 = dir.join("ms1.mzpeak");
    ok(&convert(&src, &ms1, &["--ms-level", "1"]));
    assert_roundtrip(&ms1, &out, &|_| Some((300.0, 900.0)));
    assert!(assert_summaries(&ms1, &out) > 0);
}

/// An embedded mzQC describes the spectra before the cut: the run says so.
#[test]
fn an_embedded_mzqc_is_flagged_after_the_cut() {
    let dir = scratch("mz_mzqc");
    let src = source(TINY, &dir, &["--mzqc", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mzqc/tiny.mzQC")]);
    let out = dir.join("out.mzpeak");
    let r = convert(&src, &out, &["--mz", "5-12"]);
    ok(&r);
    assert!(stderr(&r).contains("describes the spectra before the m/z filter"), "{}", stderr(&r));
}

#[test]
fn mz_arguments_are_checked() {
    let dir = scratch("mz_args");
    let src = source(TINY, &dir, &[]);
    let out = dir.join("out.mzpeak");
    for (arg, why) in [("5", "MIN-MAX"), ("9-3", "exceeds"), ("0:1-2", "MS levels start at 1"), ("x:1-2", "MS level")] {
        refused(&convert(&src, &out, &["--mz", arg]), why);
    }
    refused(&convert(&src, &out, &["--mz", "1-2", "--mz", "3-4"]), "given twice");
    refused(&convert(Path::new(TINY), &out, &["--mz", "1-2"]), "--mz apply only to a `.mzpeak` input");
    refused(&convert(&src, &dir.join("out.mzML"), &["--mz", "1-2"]), "--mz");
}

/// The round-trip and summary checks on any pair of archives: `FILTER_EXT_ORIG` (the source),
/// `FILTER_EXT_OUT` (what `--mz` wrote from it) and `FILTER_EXT_MZ` (the `--mz` arguments, separated
/// by spaces, e.g. `400-1000 2:100-2000`). Run on corpus archives with `--ignored`.
#[test]
#[ignore = "needs FILTER_EXT_ORIG, FILTER_EXT_OUT and FILTER_EXT_MZ"]
fn roundtrip_of_a_given_pair() {
    let (orig, out, mz) = (std::env::var("FILTER_EXT_ORIG").unwrap(), std::env::var("FILTER_EXT_OUT").unwrap(), std::env::var("FILTER_EXT_MZ").unwrap());
    let mut all = None;
    let mut levels = HashMap::new();
    for arg in mz.split_whitespace() {
        let (level, range) = match arg.split_once(':') {
            Some((l, r)) => (Some(l.parse::<u8>().unwrap()), r),
            None => (None, arg),
        };
        let (a, b) = range.split_once('-').unwrap();
        let r = (a.parse().unwrap_or(0.0), b.parse().unwrap_or(f64::INFINITY));
        match level {
            Some(l) => {
                levels.insert(l, r);
            }
            None => all = Some(r),
        }
    }
    let (kept, removed) = assert_roundtrip(Path::new(&orig), Path::new(&out), &|l| levels.get(&l).copied().or(all));
    let checked = assert_summaries(Path::new(&orig), Path::new(&out));
    println!("roundtrip: {kept} points kept bit for bit, {removed} removed, summaries of {checked} changed spectra checked");
}
