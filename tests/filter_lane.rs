//! The mzPeak-input lane: `.mzpeak → .mzpeak` (src/filter.rs) and `.mzpeak → .mzML`
//! (`filter_mzpeak_to_mzml`). The rewrite lane shipped without a single test, and four defects sat
//! in it:
//!
//!   * every filter, even a pure `--sdrf` inject, refused an archive holding wavelength (UV/PDA)
//!     spectra with exit 1;
//!   * `--drop-aux` could delete a core facet and exit 0;
//!   * `--ms-level` / `--rt` defaulted a missing or retyped column (level 0 / NaN) and kept nothing;
//!   * `--rt` never refreshed `number_of_data_points` in the flat `chromatograms_metadata`;
//!   * an archive it wrote with `--ms-level` / `--rt` could not be read back;
//!   * the survivors kept their sparse original indices, where the spec numbers spectra 0..n-1 (the
//!     HUPO reference reader raised KeyError on such an archive).
//!
//! Each test converts its fixture into a scratch directory that belongs to that test alone.

use arrow::array::{Array, ArrayRef, BooleanArray, Float64Array, LargeStringArray, RecordBatch, StructArray, UInt8Array, UInt64Array};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const PDA_UV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pda_uv.pwiz.mzML");
/// mzdata's 48-spectrum Thermo run (tests/fixtures/README.md): MS1 survey scans, each followed by its
/// MS2 spectra, which name it as their precursor; the Thermo lane adds the trailer facets.
const SMALL_RAW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW");

/// A fresh directory for ONE test. The tests in a binary run in parallel under a single process id,
/// so a pid-only name let one test's cleanup delete another test's archive mid-run.
fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-filter-lane-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `mzpeak-convert <input> -o <output> --force <extra…>`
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

/// Convert `fixture` into `dir/src.mzpeak`.
fn convert(fixture: &str, dir: &Path) -> PathBuf {
    let archive = dir.join("src.mzpeak");
    ok(&mzpc(Path::new(fixture), &archive, &[]));
    archive
}

fn member(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut v = Vec::new();
    zip.by_name(name)
        .unwrap_or_else(|_| panic!("{name} missing from {}", archive.display()))
        .read_to_end(&mut v)
        .unwrap();
    v
}

fn table(archive: &Path, name: &str) -> RecordBatch {
    let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(archive, name))).unwrap();
    let schema = b.schema().clone();
    let batches: Vec<_> = b.build().unwrap().map(Result::unwrap).collect();
    arrow::compute::concat_batches(&schema, &batches).unwrap()
}

fn footer(archive: &Path, name: &str, key: &str) -> Option<String> {
    let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(archive, name))).unwrap();
    b.metadata().file_metadata().key_value_metadata()?.iter().find(|kv| kv.key == key)?.value.clone()
}

fn column<T: From<arrow::array::ArrayData>>(t: &RecordBatch, name: &str) -> T {
    T::from(t.column_by_name(name).unwrap_or_else(|| panic!("no `{name}` in {:?}", t.schema())).to_data())
}

/// A top-level column, or a struct's child as `struct.child`.
fn leaf(t: &RecordBatch, path: &str) -> ArrayRef {
    match path.split_once('.') {
        Some((top, child)) => column::<StructArray>(t, top).column_by_name(child).unwrap_or_else(|| panic!("no `{path}`")).clone(),
        None => t.column_by_name(path).unwrap_or_else(|| panic!("no `{path}` in {:?}", t.schema())).clone(),
    }
}

/// An integer index column ([`leaf`]), whatever its width.
fn indices(t: &RecordBatch, path: &str) -> Vec<Option<u64>> {
    let values = arrow::compute::cast(&leaf(t, path), &arrow::datatypes::DataType::UInt64).unwrap();
    UInt64Array::from(values.to_data()).iter().collect()
}

/// Every leaf of `t` but the `skip` ones, a data facet's struct children as `struct.child`.
fn leaves_but(t: &RecordBatch, skip: &[&str]) -> Vec<(String, ArrayRef)> {
    let mut out = Vec::new();
    for (field, c) in t.schema().fields().iter().zip(t.columns()) {
        match c.as_any().downcast_ref::<StructArray>() {
            Some(s) if matches!(field.name().as_str(), "point" | "chunk") => {
                for (child, values) in s.fields().iter().zip(s.columns()) {
                    out.push((format!("{}.{}", field.name(), child.name()), values.clone()));
                }
            }
            _ => out.push((field.name().clone(), c.clone())),
        }
    }
    out.retain(|(name, _)| !skip.contains(&name.as_str()));
    out
}

/// The `renumbered` list of the index's `filter` block.
fn renumbered(archive: &Path) -> serde_json::Value {
    serde_json::from_slice::<serde_json::Value>(&member(archive, "mzpeak_index.json")).unwrap()["metadata"]["filter"]["renumbered"].clone()
}

/// (a) `--ms-level 2` keeps the one MS2 spectrum, numbers it 0, and nulls its reference to the MS1 it
/// came from.
#[test]
fn ms_level_keeps_matching_spectra_and_nulls_dropped_parent_refs() {
    let dir = scratch("ms_level");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzpeak");
    ok(&mzpc(&src, &out, &["--ms-level", "2"]));

    let meta = table(&out, "spectra_metadata.parquet");
    assert_eq!(meta.num_rows(), 1);
    assert_eq!(column::<UInt8Array>(&meta, "ms_level").value(0), 2);
    assert_eq!((indices(&meta, "index"), column::<LargeStringArray>(&meta, "id").value(0)), (vec![Some(0)], "scan=20"), "tiny's index 1, renumbered");

    let precursors = table(&out, "spectra_metadata_precursors.parquet");
    assert_eq!(precursors.num_rows(), 1);
    assert_eq!(indices(&precursors, "source_index"), [Some(0)]);
    assert!(column::<UInt64Array>(&precursors, "precursor_index").is_null(0), "the MS1 parent was filtered out");
    assert!(column::<LargeStringArray>(&precursors, "precursor_id").is_null(0), "and its id with it");
    assert_eq!(renumbered(&out), serde_json::json!(["spectrum"]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A rewrite numbers what it keeps 0..n-1, as the spec's `index` requires, in every facet holding a
/// spectrum index: the metadata, the scans (their own `scan_index` too), the precursors and selected
/// ions (`source_index`, and `precursor_index` to a kept parent), both data facets in the chunk and in
/// the point layout, and the Thermo trailer facets (`ordinal`). A precursor whose parent was filtered
/// out loses its reference. Everything else is the source's kept rows, row for row. The survivors
/// used to keep their sparse original indices, on which the HUPO reference reader, reading spectrum i
/// for every i below the row count, raised KeyError. On small.RAW `--rt 0.03-0.2` keeps indices
/// 4-19: three MS2 spectra of the dropped MS1 at index 1, then the MS1 at 8 and 15 with theirs.
#[test]
fn a_rewrite_numbers_what_it_keeps_from_zero_in_every_facet() {
    let dir = scratch("renumber");
    for layout in ["chunked", "point"] {
        let src = dir.join(format!("{layout}.mzpeak"));
        ok(&mzpc(Path::new(SMALL_RAW), &src, &["--layout", layout]));
        let out = dir.join(format!("{layout}.rt.mzpeak"));
        ok(&mzpc(&src, &out, &["--rt", "0.03-0.2"]));

        let meta = table(&src, "spectra_metadata.parquet");
        let (time, index) = (column::<Float64Array>(&meta, "time"), indices(&meta, "index"));
        let kept: Vec<u64> = (0..meta.num_rows()).filter(|&r| (0.03..=0.2).contains(&time.value(r))).map(|r| index[r].unwrap()).collect();
        assert_eq!(kept, (4..20).collect::<Vec<u64>>(), "{layout}: the window");
        let new = |old: u64| kept.iter().position(|&k| k == old).map(|at| at as u64);

        let data_key = if layout == "point" { "point.spectrum_index" } else { "chunk.spectrum_index" };
        for (facet, key) in [
            ("spectra_metadata.parquet", "index"),
            ("spectra_metadata_scans.parquet", "source_index"),
            ("spectra_metadata_precursors.parquet", "source_index"),
            ("spectra_metadata_selected_ions.parquet", "source_index"),
            ("spectra_data.parquet", data_key),
            ("spectra_peaks.parquet", data_key),
            ("vendor_scan_trailers.parquet", "ordinal"),
            ("vendor_scan_trailers_wide.parquet", "ordinal"),
        ] {
            let (s, o) = (table(&src, facet), table(&out, facet));
            let keep: BooleanArray = indices(&s, key).iter().map(|v| Some(v.is_some_and(|v| new(v).is_some()))).collect();
            let s = arrow::compute::filter_record_batch(&s, &keep).unwrap();
            assert!(o.num_rows() > 0, "{layout}: {facet} kept nothing");
            let want: Vec<Option<u64>> = indices(&s, key).into_iter().map(|v| v.and_then(new)).collect();
            assert_eq!(indices(&o, key), want, "{layout}: {facet} `{key}` is not the kept rows' renumbered");
            let moved = [key, "scan_index", "precursor_index", "precursor_id"];
            assert!(leaves_but(&o, &moved) == leaves_but(&s, &moved), "{layout}: {facet} holds other rows than the source's kept ones");
        }

        let scans = table(&out, "spectra_metadata_scans.parquet");
        assert_eq!(indices(&scans, "scan_index"), (0..16).map(Some).collect::<Vec<_>>(), "{layout}: scan_index");
        let ids = column::<LargeStringArray>(&table(&out, "spectra_metadata.parquet"), "id");
        for facet in ["spectra_metadata_precursors.parquet", "spectra_metadata_selected_ions.parquet"] {
            let parents = indices(&table(&out, facet), "precursor_index");
            let want: Vec<Option<u64>> = [None; 3].into_iter().chain([Some(4); 5]).chain([Some(11); 4]).collect();
            assert_eq!(parents, want, "{layout}: {facet} precursor_index (the MS1 at 8 and 15 are now 4 and 11)");
        }
        let precursors = table(&out, "spectra_metadata_precursors.parquet");
        let (parents, parent_ids) = (indices(&precursors, "precursor_index"), column::<LargeStringArray>(&precursors, "precursor_id"));
        for (r, parent) in parents.iter().enumerate() {
            match parent {
                Some(p) => assert_eq!(parent_ids.value(r), ids.value(*p as usize), "{layout}: precursor {r} and its id disagree"),
                None => assert!(parent_ids.is_null(r), "{layout}: precursor {r} names a spectrum that is gone"),
            }
        }
        // One past the largest index left: the MS1 profile spectra end at 11, the MS2 peak lists at 15.
        assert_eq!(footer(&out, "spectra_data.parquet", "spectrum_count").as_deref(), Some("12"), "{layout}");
        assert_eq!(footer(&out, "spectra_peaks.parquet", "spectrum_count").as_deref(), Some("16"), "{layout}");
        assert_eq!(footer(&out, "spectra_metadata.parquet", "spectrum_count").as_deref(), Some("16"), "{layout}");
        assert_eq!(renumbered(&out), serde_json::json!(["spectrum"]), "{layout}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A window from the first spectrum moves no index, and the archive says it renumbered nothing.
#[test]
fn a_leading_window_renumbers_nothing() {
    let dir = scratch("leading");
    let src = dir.join("small.mzpeak");
    ok(&mzpc(Path::new(SMALL_RAW), &src, &[]));
    let out = dir.join("f.mzpeak");
    ok(&mzpc(&src, &out, &["--rt", "0-0.1"]));
    assert_eq!(indices(&table(&out, "spectra_metadata.parquet"), "index"), (0..11).map(Some).collect::<Vec<_>>());
    assert_eq!(renumbered(&out), serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A filtered export writes no `spectrumRef` to a spectrum it leaves out. Under `--ms-level 2` each of
/// small.RAW's 34 MS2 spectra named its MS1 survey scan, none of them in the file (`scan=9` was the
/// example of the 2026-09-11 review), where the rewrite route nulled the reference. A reference to a
/// spectrum the export keeps stays, and the direct export and the rewrite-then-export agree.
#[test]
fn a_filtered_export_refers_only_to_spectra_it_holds() {
    let refs = |mzml: &Path| -> Vec<String> {
        let xml = std::fs::read_to_string(mzml).unwrap();
        xml.split("spectrumRef=\"").skip(1).map(|s| s.split('"').next().unwrap().to_string()).collect()
    };
    let dir = scratch("spectrum-ref");
    let src = dir.join("small.mzpeak");
    ok(&mzpc(Path::new(SMALL_RAW), &src, &[]));
    for (tag, args, kept) in [("ms2", ["--ms-level", "2"], 0), ("rt", ["--rt", "0.03-0.2"], 9)] {
        let direct = dir.join(format!("{tag}.mzML"));
        ok(&mzpc(&src, &direct, &args));
        let held: HashSet<String> = spectrum_ids(&direct).into_iter().collect();
        let direct_refs = refs(&direct);
        assert_eq!(direct_refs.len(), kept, "{tag}: {direct_refs:?}");
        assert!(direct_refs.iter().all(|r| held.contains(r)), "{tag}: a spectrumRef to a spectrum the file does not hold: {direct_refs:?}");
        let archive = dir.join(format!("{tag}.mzpeak"));
        ok(&mzpc(&src, &archive, &args));
        let two_step = dir.join(format!("{tag}.two-step.mzML"));
        ok(&mzpc(&archive, &two_step, &[]));
        assert_eq!(refs(&two_step), direct_refs, "{tag}: the two routes disagree");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The filtered export warns about the archive's index once: its reader's parse is the only one. It
/// opened the archive a second time to find the survivors, and every warning of that parse came twice:
/// one per `vendor/` member of a timsTOF archive (21 became 42 on PXD059079's 2485), here the one the
/// SDRF entity type `sample-metadata` of an archive written through 0.19.2 draws (later ones write `other`,
/// which draws none; the old value is still read). (The per-scan-delta check parsed the index a third
/// time, silently; it reads the reader's now, [`a_per_scan_delta_archive_is_refused_on_both_lanes`].)
#[test]
fn a_filtered_export_warns_about_the_index_once() {
    let dir = scratch("parse-once");
    let sdrf = dir.join("s.tsv");
    std::fs::write(&sdrf, "source name\tassay name\nS1\tA1\n").unwrap();
    let current = dir.join("current.mzpeak");
    ok(&mzpc(Path::new(TINY), &current, &["--sdrf", sdrf.to_str().unwrap()]));
    let src = dir.join("src.mzpeak");
    with_index(&current, &src, |index| {
        let entry = index["files"].as_array_mut().unwrap().iter_mut().find(|f| f["data_kind"] == "sdrf").unwrap();
        assert_eq!(entry["entity_type"], "other");
        entry["entity_type"] = "sample-metadata".into();
    });
    let r = mzpc(&src, &dir.join("f.mzML"), &["--ms-level", "2"]);
    ok(&r);
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert_eq!(stderr.matches("Found entity type sample-metadata").count(), 1, "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `archive` with `mzpeak_index.json` replaced by `edit` applied to it, as `dst`.
fn with_index(archive: &Path, dst: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    use std::io::Write;
    let mut index: serde_json::Value = serde_json::from_slice(&member(archive, "mzpeak_index.json")).unwrap();
    edit(&mut index);
    let mut zin = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(File::create(dst).unwrap());
    for i in 0..zin.len() {
        let entry = zin.by_index(i).unwrap();
        if entry.name() == "mzpeak_index.json" {
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zout.start_file("mzpeak_index.json", opts).unwrap();
            zout.write_all(&serde_json::to_vec(&index).unwrap()).unwrap();
        } else {
            zout.raw_copy_file(entry).unwrap();
        }
    }
    zout.finish().unwrap();
}

#[test]
fn provenance_is_copied_only_when_its_signed_members_are_unchanged() {
    use std::io::Write;

    let dir = scratch("signed-scope");
    let input = convert(TINY, &dir);
    let signed = dir.join("signed.mzpeak");
    let proof_name = "provenance.parquet";
    let enclosing_proof = "provenance_enclosing.parquet";
    let missing_proof = "provenance_missing.parquet";
    let target = "spectra_metadata.parquet";
    let scopes = [
        (proof_name, target),
        (enclosing_proof, proof_name),
        (missing_proof, "images/image_0000.tiff"),
    ];
    with_index(&input, &signed, |index| {
        for (name, _) in scopes {
            index["files"].as_array_mut().unwrap().push(serde_json::json!({
                "name": name,
                "entity_type": "provenance",
                "data_kind": "signature"
            }));
        }
    });
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&signed).unwrap();
    let mut zip = zip::ZipWriter::new_append(file).unwrap();
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, target) in scopes {
        // Scope inspection only needs filenames. These synthetic proofs make no cryptographic claim.
        let batch = RecordBatch::try_from_iter([(
            "filename",
            std::sync::Arc::new(LargeStringArray::from(vec![target, "*"])) as ArrayRef,
        )]).unwrap();
        let mut proof = Vec::new();
        let mut parquet = parquet::arrow::ArrowWriter::try_new(&mut proof, batch.schema(), None).unwrap();
        parquet.write(&batch).unwrap();
        parquet.close().unwrap();
        zip.start_file(name, stored).unwrap();
        zip.write_all(&proof).unwrap();
    }
    zip.finish().unwrap();

    let unchanged = dir.join("unchanged.mzpeak");
    let result = mzpc(&signed, &unchanged, &[]);
    ok(&result);
    assert_eq!(member(&unchanged, target), member(&signed, target));
    for name in [proof_name, enclosing_proof] {
        assert_eq!(member(&unchanged, name), member(&signed, name));
    }
    let mut zip = zip::ZipArchive::new(File::open(&unchanged).unwrap()).unwrap();
    assert!(zip.by_name(missing_proof).is_err());
    assert!(String::from_utf8_lossy(&result.stderr).contains("signed member images/image_0000.tiff is absent"));

    let filtered = dir.join("filtered.mzpeak");
    let result = mzpc(&signed, &filtered, &["--ms-level", "2"]);
    ok(&result);
    assert_ne!(member(&filtered, target), member(&signed, target));
    let mut zip = zip::ZipArchive::new(File::open(&filtered).unwrap()).unwrap();
    let index: serde_json::Value = serde_json::from_slice(&member(&filtered, "mzpeak_index.json")).unwrap();
    for (name, _) in scopes {
        assert!(zip.by_name(name).is_err());
        assert!(!index["files"].as_array().unwrap().iter().any(|entry| entry["name"] == name));
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("because signed member spectra_metadata.parquet changed"));
    assert!(stderr.contains("because signed member provenance.parquet changed"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `metadata.imaging.mz_range` is the stored m/z range over the positioned MS1 spectra of the
/// archive it is in, as the object `{"min": …, "max": …}`. The rewrite copied the marker as found,
/// so an `--ms-level 2` output kept the MS1 range of spectra it no longer held (the profile: absent
/// when there are none), and a 0.17.0 archive kept its array `[min, max]` under a 0.17.1 software
/// entry (the profile's schema rejects it, and its numbers are over every spectrum). Neither is
/// carried now: the key is left out, listed in `filter.dropped_index_blocks` and warned about. A
/// rewrite that keeps every spectrum of an archive holding the object carries it unchanged.
#[test]
fn the_rewrite_does_not_carry_an_mz_range_that_is_not_its_archives() {
    const IMZML: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid");
    let dir = scratch("mz-range");
    // The fixture's nine MS1 pixels, pixels 1 and 9 (the run's 201.1 and 208.3) as MS2 spectra.
    let base = std::fs::read_to_string(format!("{IMZML}.imzML")).unwrap();
    let group = r#"<referenceableParamGroup id="spectrum1">"#;
    let ms2_group = concat!(
        r#"<referenceableParamGroup id="spectrum2"><cvParam cvRef="MS" accession="MS:1000580" name="MSn spectrum"/>"#,
        r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="2"/>"#,
        r#"<cvParam cvRef="MS" accession="MS:1000127" name="centroid spectrum"/></referenceableParamGroup>"#
    );
    let mut spectra: Vec<String> = base.split("<spectrum ").map(str::to_string).collect();
    assert_eq!(spectra.len(), 10);
    for k in [1, 9] {
        spectra[k] = spectra[k].replacen(r#"ref="spectrum1""#, r#"ref="spectrum2""#, 1);
    }
    let mixed = spectra.join("<spectrum ").replace(group, &format!("{ms2_group}\n    {group}")).replace(r#"<referenceableParamGroupList count="3">"#, r#"<referenceableParamGroupList count="4">"#);
    std::fs::write(dir.join("mixed.imzML"), mixed).unwrap();
    std::fs::copy(format!("{IMZML}.ibd"), dir.join("mixed.ibd")).unwrap();
    let src = dir.join("mixed.mzpeak");
    ok(&mzpc(&dir.join("mixed.imzML"), &src, &[]));
    let metadata = |a: &Path| serde_json::from_slice::<serde_json::Value>(&member(a, "mzpeak_index.json")).unwrap()["metadata"].clone();
    let range = serde_json::json!({"min": 201.2, "max": 206.8});
    assert_eq!(metadata(&src)["imaging"]["mz_range"], range);
    const NOT_CARRIED: &str = "metadata.imaging.mz_range is not carried";

    // Every spectrum kept: the object as it is, nothing listed, no warning.
    let all = dir.join("all.mzpeak");
    let r = mzpc(&src, &all, &[]);
    ok(&r);
    let m = metadata(&all);
    assert_eq!(m["imaging"]["mz_range"], range, "{:#}", m["imaging"]);
    assert!(m["filter"].get("dropped_index_blocks").is_none(), "{}", m["filter"]);
    assert!(!String::from_utf8_lossy(&r.stderr).contains(NOT_CARRIED), "{}", String::from_utf8_lossy(&r.stderr));

    // A filter that removes no spectrum keeps it too.
    let both = dir.join("both.mzpeak");
    ok(&mzpc(&src, &both, &["--ms-level", "1,2"]));
    let m = metadata(&both);
    assert_eq!(m["imaging"]["mz_range"], range, "{:#}", m["imaging"]);
    assert!(m["filter"].get("dropped_index_blocks").is_none(), "{}", m["filter"]);

    // Carried exactly: the rewrite parses the index and writes it again, and without exact float
    // parsing (serde_json's `float_roundtrip`) the bladder archive's max 999.9986769379625 came
    // out as 999.9986769379624, below its largest stored m/z.
    let precise = dir.join("precise.mzpeak");
    with_index(&src, &precise, |index| index["metadata"]["imaging"]["mz_range"] = serde_json::json!({"min": 400.0000275735195, "max": 999.9986769379625}));
    let carried = dir.join("carried.mzpeak");
    ok(&mzpc(&precise, &carried, &[]));
    let index = member(&carried, "mzpeak_index.json");
    assert_eq!(String::from_utf8_lossy(&index).matches("999.9986769379625").count(), 1);

    // The MS1 pixels alone: spectra were removed, so the key goes although every MS1 pixel stayed
    // (the range is not recomputed).
    let ms1 = dir.join("ms1.mzpeak");
    ok(&mzpc(&src, &ms1, &["--ms-level", "1"]));
    let m = metadata(&ms1);
    assert!(m["imaging"].get("mz_range").is_none(), "{:#}", m["imaging"]);

    // The two MS2 pixels alone: no MS1 spectrum, no `mz_range`; the rest of the marker stays.
    let ms2 = dir.join("ms2.mzpeak");
    let r = mzpc(&src, &ms2, &["--ms-level", "2"]);
    ok(&r);
    let m = metadata(&ms2);
    assert_eq!(table(&ms2, "spectra_metadata.parquet").num_rows(), 2);
    assert!(m["imaging"].get("mz_range").is_none(), "{:#}", m["imaging"]);
    assert_eq!((&m["imaging"]["is_imaging"], &m["imaging"]["pixel_count"]), (&serde_json::json!(true), &serde_json::json!({"x": 3, "y": 3})), "{:#}", m["imaging"]);
    assert!(m["filter"]["dropped_index_blocks"].as_array().unwrap().contains(&serde_json::json!("imaging.mz_range")), "{}", m["filter"]);
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains(&format!("{NOT_CARRIED}: spectra were filtered out")), "{stderr}");

    let empty = dir.join("empty.mzpeak");
    ok(&mzpc(&src, &empty, &["--ms-level", "3"]));
    assert!(metadata(&empty).get("imaging").is_none());

    // A 0.17.0 archive: the array over every spectrum of the run. It is not reshaped.
    let legacy = dir.join("legacy.mzpeak");
    with_index(&src, &legacy, |index| index["metadata"]["imaging"]["mz_range"] = serde_json::json!([201.1, 208.3]));
    let rewritten = dir.join("rewritten.mzpeak");
    let r = mzpc(&legacy, &rewritten, &[]);
    ok(&r);
    let m = metadata(&rewritten);
    assert!(m["imaging"].get("mz_range").is_none(), "{:#}", m["imaging"]);
    assert_eq!(m["filter"]["dropped_index_blocks"], serde_json::json!(["imaging.mz_range"]));
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains(&format!("{NOT_CARRIED}: it is not the object")), "{stderr}");

    // The converter's marker states the profile's declaration, `enabled`, beside `is_imaging`; an
    // archive written through 0.19.5 (`is_imaging` alone) is an imaging archive to the rewrite, which
    // keeps its pixel grid and states `enabled` too.
    let m = metadata(&src);
    assert_eq!((&m["imaging"]["enabled"], &m["imaging"]["is_imaging"]), (&serde_json::json!(true), &serde_json::json!(true)), "{:#}", m["imaging"]);
    let old = dir.join("old-marker.mzpeak");
    with_index(&src, &old, |index| {
        index["metadata"]["imaging"].as_object_mut().unwrap().remove("enabled");
    });
    let migrated = dir.join("migrated.mzpeak");
    ok(&mzpc(&old, &migrated, &["--ms-level", "2"]));
    let m = metadata(&migrated);
    assert_eq!((&m["imaging"]["enabled"], &m["imaging"]["is_imaging"]), (&serde_json::json!(true), &serde_json::json!(true)), "{:#}", m["imaging"]);
    assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 3, "y": 3}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn manifest_resolves_unpacked_members_and_preserves_extensions() {
    let dir = scratch("manifest");
    let archive = convert(PDA_UV, &dir);
    let unpacked = dir.join("unpacked");
    std::fs::create_dir_all(unpacked.join("extensions")).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_slice(&member(&archive, "mzpeak_index.json")).unwrap();
    let files = manifest["files"].as_array_mut().unwrap();
    for entry in files.iter_mut() {
        let name = entry["name"].as_str().unwrap();
        let renamed = match name {
            "spectra_metadata.parquet" => "chromatogram-shaped-name",
            "chromatograms_data.parquet" => "trace",
            "wavelength_spectra_metadata.parquet" => "uv",
            "wavelength_spectra_metadata_scans.parquet" => "uv-scans",
            "wavelength_spectra_data.parquet" => "uv-signal",
            _ => name,
        };
        std::fs::write(unpacked.join(renamed), member(&archive, name)).unwrap();
        entry["name"] = renamed.into();
    }
    let extension = "extensions/example.parquet";
    std::fs::write(unpacked.join(extension), b"opaque").unwrap();
    files.push(serde_json::json!({"name": extension, "entity_type": "future_entity", "data_kind": "future_kind", "custom": [1, 2],
        "parameters": [{"name": "extension data", "accession": "EXT:archive-parameter"}]
    }));
    let extension_cv = serde_json::json!({
        "id": "EXT", "full_name": "Fixture extension vocabulary",
        "uri": "https://example.org/archive-extension/1.0/extension.obo", "version": "1.0"
    });
    manifest["metadata"]["cv_list"].as_array_mut().unwrap().push(extension_cv.clone());
    manifest["top_extension"] = serde_json::json!({"preserved": true});
    manifest["metadata"]["meta_extension"] = serde_json::json!([1, 2, 3]);
    let index_path = unpacked.join("mzpeak_index.json");
    std::fs::write(&index_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let inspected = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).arg(&unpacked).output().unwrap();
    ok(&inspected);
    assert!(String::from_utf8_lossy(&inspected.stdout).contains("spectra:       2"));
    let output = dir.join("filtered.mzpeak");
    ok(&mzpc(&unpacked, &output, &["--rt", "0.003-0.0055"]));
    assert_eq!(table(&output, "uv").num_rows(), 3);
    assert_eq!(table(&output, "chromatogram-shaped-name").num_rows(), 1);
    let chromatogram_counts = column::<UInt64Array>(&table(&output, "chromatograms_metadata.parquet"), "number_of_data_points");
    assert_eq!(chromatogram_counts.iter().flatten().sum::<u64>(), table(&output, "trace").num_rows() as u64);
    assert_eq!(member(&output, extension), b"opaque");
    let result: serde_json::Value = serde_json::from_slice(&member(&output, "mzpeak_index.json")).unwrap();
    assert_eq!(result["top_extension"], manifest["top_extension"]);
    assert_eq!(result["metadata"]["meta_extension"], manifest["metadata"]["meta_extension"]);
    assert!(result["metadata"]["cv_list"].as_array().unwrap().contains(&extension_cv));
    let entry = result["files"].as_array().unwrap().iter().find(|e| e["name"] == extension).unwrap();
    assert_eq!(entry["entity_type"], "future_entity");
    assert_eq!(entry["data_kind"], "future_kind");
    assert_eq!(entry["custom"], serde_json::json!([1, 2]));
    assert_eq!(entry["parameters"][0]["accession"], "EXT:archive-parameter");

    let mzml = dir.join("filtered.mzML");
    ok(&mzpc(&unpacked, &mzml, &["--rt", "0.003-0.0055"]));
    assert_eq!(spectrum_ids(&mzml).len(), 4);
    manifest = serde_json::json!({"files": [], "metadata": {"version": "0.9.0"}});
    std::fs::write(index_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    ok(&mzpc(&unpacked, &output, &["--ms-level", "1"]));
    ok(&mzpc(&unpacked, &mzml, &["--ms-level", "1"]));
    assert!(spectrum_ids(&mzml).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// An archive written with the removed per-scan TOF delta encoding is refused by the rewrite and by
/// the mzML export, each reading the index it has parsed for itself.
#[test]
fn a_per_scan_delta_archive_is_refused_on_both_lanes() {
    let dir = scratch("per-scan-delta");
    let src = convert(TINY, &dir);
    let legacy = dir.join("legacy.mzpeak");
    with_index(&src, &legacy, |index| index["metadata"]["ims_calibration"] = serde_json::json!({"tof_encoding": "per-scan-delta"}));
    for out in ["f.mzpeak", "f.mzML"] {
        let r = mzpc(&legacy, &dir.join(out), &["--ms-level", "2"]);
        assert!(!r.status.success(), "{out}: a per-scan-delta archive was read");
        assert!(String::from_utf8_lossy(&r.stderr).contains("per-scan-delta"), "{out}: {}", String::from_utf8_lossy(&r.stderr));
        assert!(!dir.join(out).exists(), "{out} was written");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Draft 6 chromatogram precursor points to another chromatogram.
#[test]
fn a_chromatogram_precursor_keeps_its_chromatogram_reference() {
    use std::io::Write;
    let dir = scratch("chromatogram-ref");
    let source = convert(TINY, &dir);
    let chroms = column::<LargeStringArray>(&table(&source, "chromatograms_metadata.parquet"), "id");
    let parent = chroms.value(1);
    let name = "chromatograms_metadata_precursors.parquet";
    let original = table(&source, name);
    assert_eq!(original.num_rows(), 1);
    let schema = original.schema();
    let mut columns = original.columns().to_vec();
    columns[schema.index_of("source_index").unwrap()] = std::sync::Arc::new(UInt64Array::from(vec![0u64]));
    columns[schema.index_of("precursor_index").unwrap()] = std::sync::Arc::new(UInt64Array::from(vec![1u64]));
    columns[schema.index_of("precursor_id").unwrap()] = std::sync::Arc::new(LargeStringArray::from(vec![parent]));
    let replacement = RecordBatch::try_new(schema.clone(), columns).unwrap();
    let mut bytes = Vec::new();
    let mut parquet = parquet::arrow::ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
    parquet.write(&replacement).unwrap();
    parquet.close().unwrap();

    let edited = dir.join("chrom-refs.mzpeak");
    let mut input = zip::ZipArchive::new(File::open(source).unwrap()).unwrap();
    let mut output = zip::ZipWriter::new(File::create(&edited).unwrap());
    for i in 0..input.len() {
        let entry = input.by_index(i).unwrap();
        if entry.name() == name {
            output.start_file(name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            output.write_all(&bytes).unwrap();
        } else {
            output.raw_copy_file(entry).unwrap();
        }
    }
    output.finish().unwrap();

    let filtered = dir.join("filtered.mzpeak");
    ok(&mzpc(&edited, &filtered, &["--ms-level", "1"]));
    assert_ne!(spectra_ids(&edited), spectra_ids(&filtered));
    let result = table(&filtered, name);
    assert_eq!(indices(&result, "source_index"), [Some(0)]);
    assert_eq!(indices(&result, "precursor_index"), [Some(1)]);
    assert_eq!(column::<LargeStringArray>(&result, "precursor_id").value(0), parent);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `encoding_prescan` index block names the spectrum that ended the converter's int32 intensities
/// by index, and a rewrite renumbers it with the spectra: carried verbatim, it named whichever
/// spectrum took the old number. `--ms-level 1` keeps tiny's spectra 0, 2 and 3.
#[test]
fn the_prescan_note_names_its_spectrum_by_the_new_index() {
    let dir = scratch("prescan-note");
    let src = convert(TINY, &dir);
    for (old, new) in [(2u64, serde_json::json!(1)), (1, serde_json::Value::Null)] {
        let noted = dir.join(format!("noted-{old}.mzpeak"));
        with_index(&src, &noted, |index| {
            index["metadata"]["encoding_prescan"] = serde_json::json!({"int32_fallback": {"spectrum_index": old, "intensity": "float32"}});
        });
        let out = dir.join(format!("f-{old}.mzpeak"));
        ok(&mzpc(&noted, &out, &["--ms-level", "1"]));
        let index: serde_json::Value = serde_json::from_slice(&member(&out, "mzpeak_index.json")).unwrap();
        assert_eq!(index["metadata"]["encoding_prescan"]["int32_fallback"]["spectrum_index"], new, "spectrum {old}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `id` column of an archive's spectrum metadata.
fn spectra_ids(archive: &Path) -> Vec<String> {
    let t = table(archive, "spectra_metadata.parquet");
    column::<LargeStringArray>(&t, "id").iter().map(|v| v.unwrap().to_string()).collect()
}

/// (b) `--rt` keeps the spectra in the window, truncates the chromatogram traces to it, and rewrites
/// each chromatogram's `number_of_data_points` to what is left.
#[test]
fn rt_window_truncates_chromatograms_and_refreshes_point_counts() {
    let dir = scratch("rt_window");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzpeak");
    // The window holds one spectrum, `sample=1 … cycle=22` at 0.7008 min, and the BPC point it
    // gives. (It was 0-0.0001 around `scan=21`, which states no time and is in no window now.)
    ok(&mzpc(&src, &out, &["--rt", "0.7-0.71"]));

    assert_eq!(table(&out, "spectra_metadata.parquet").num_rows(), 1);

    // What the window must leave, counted in the source archive rather than written down: which
    // traces start at t = 0 depends on what the converter carries (tiny's own `sic` came back with
    // the Latin-1 transcode fix).
    let src_point: StructArray = column(&table(&src, "chromatograms_data.parquet"), "point");
    let time = arrow::compute::cast(src_point.column_by_name("time").unwrap(), &arrow::datatypes::DataType::Float64).unwrap();
    let time = time.as_any().downcast_ref::<arrow::array::Float64Array>().unwrap();
    let want = (0..time.len()).filter(|&r| (0.7..=0.71).contains(&time.value(r))).count() as u64;
    assert!(want > 0, "the source holds no chromatogram point inside the window");

    let data = table(&out, "chromatograms_data.parquet");
    let point: StructArray = column(&data, "point");
    let idx = UInt64Array::from(point.column_by_name("chromatogram_index").unwrap().to_data());
    let mut left: HashMap<u64, u64> = HashMap::new();
    for r in 0..idx.len() {
        *left.entry(idx.value(r)).or_default() += 1;
    }
    assert_eq!(left.values().sum::<u64>(), want, "points left in the window: {left:?}");

    let meta = table(&out, "chromatograms_metadata.parquet");
    let (index, n) = (column::<UInt64Array>(&meta, "index"), column::<UInt64Array>(&meta, "number_of_data_points"));
    for r in 0..meta.num_rows() {
        let c = index.value(r);
        assert_eq!(n.value(r), left.get(&c).copied().unwrap_or(0), "chromatogram {c}: stale number_of_data_points");
    }
    let total = footer(&out, "chromatograms_metadata.parquet", "chromatogram_data_point_count");
    assert_eq!(total, Some(want.to_string()), "the metadata footer total follows the truncation");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--rt` cuts a chromatogram whose times are stored as 32-bit floats — the mzML lane keeps a PDA or
/// DAD run's float32 time arrays as they are — and the column keeps its type. Only a 64-bit time
/// axis used to be recognized: such chromatograms were copied whole, their point counts with them,
/// with a warning that there was no time axis.
#[test]
fn rt_window_cuts_a_float32_time_axis() {
    let dir = scratch("rt_float32");
    let src = convert(PDA_UV, &dir);
    let (lo, hi) = (0.003, 0.0055);
    let src_point: StructArray = column(&table(&src, "chromatograms_data.parquet"), "point");
    let time = src_point.column_by_name("time").unwrap();
    assert_eq!(time.data_type(), &arrow::datatypes::DataType::Float32, "the fixture's chromatogram times are float32");
    let time = arrow::compute::cast(time, &arrow::datatypes::DataType::Float64).unwrap();
    let time = time.as_any().downcast_ref::<Float64Array>().unwrap();
    let want = (0..time.len()).filter(|&r| (lo..=hi).contains(&time.value(r))).count() as u64;
    assert!(want > 0 && (want as usize) < time.len(), "the window must cut the traces: {want} of {} points inside", time.len());

    let out = dir.join("f.mzpeak");
    let r = mzpc(&src, &out, &["--rt", &format!("{lo}-{hi}")]);
    ok(&r);
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(!stderr.contains("no recognizable time axis"), "{stderr}");
    let point: StructArray = column(&table(&out, "chromatograms_data.parquet"), "point");
    let time = point.column_by_name("time").unwrap();
    assert_eq!(time.data_type(), &arrow::datatypes::DataType::Float32, "the time column keeps its type");
    let time = arrow::compute::cast(time, &arrow::datatypes::DataType::Float64).unwrap();
    let time = time.as_any().downcast_ref::<Float64Array>().unwrap();
    assert_eq!(time.len() as u64, want, "points left in the window");
    assert!(time.iter().all(|t| t.is_some_and(|t| (lo..=hi).contains(&t))), "a point outside the window: {time:?}");

    let idx = UInt64Array::from(point.column_by_name("chromatogram_index").unwrap().to_data());
    let mut left: HashMap<u64, u64> = HashMap::new();
    for r in 0..idx.len() {
        *left.entry(idx.value(r)).or_default() += 1;
    }
    let meta = table(&out, "chromatograms_metadata.parquet");
    let index = indices(&meta, "index");
    let n = indices(&meta, "number_of_data_points");
    for (c, n) in index.iter().zip(&n) {
        let c = c.unwrap();
        assert_eq!(n.unwrap(), left.get(&c).copied().unwrap_or(0), "chromatogram {c}: number_of_data_points");
    }
    let total = footer(&out, "chromatograms_metadata.parquet", "chromatogram_data_point_count");
    assert_eq!(total, Some(want.to_string()), "the metadata footer total follows the truncation");
    let _ = std::fs::remove_dir_all(&dir);
}

/// (c) The same two filters through `-o f.mzML`.
#[test]
fn mzml_output_applies_the_same_filters() {
    let dir = scratch("mzml");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzML");
    for args in [["--ms-level", "2"], ["--rt", "0.7-0.71"]] {
        ok(&mzpc(&src, &out, &args));
        let xml = std::fs::read_to_string(&out).unwrap();
        assert_eq!(xml.matches("<spectrum ").count(), 1, "{args:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A filtered archive reads back and exports exactly the spectra it holds. When a rewrite kept each
/// survivor's original, sparse `index`, reading one back aborted (the reader sized its per-spectrum
/// tables by row count), and the export walked `0..len`, which asked for spectra that were gone.
#[test]
fn filtered_archives_read_back() {
    let dir = scratch("read_back");
    let src = convert(TINY, &dir);
    let (out, mzml) = (dir.join("f.mzpeak"), dir.join("f.mzML"));
    for args in [["--ms-level", "1"], ["--ms-level", "2"], ["--rt", "0-1"], ["--rt", "0-0.0001"]] {
        ok(&mzpc(&src, &out, &args));
        let meta = table(&out, "spectra_metadata.parquet");
        let (index, id) = (column::<UInt64Array>(&meta, "index"), column::<LargeStringArray>(&meta, "id"));
        let mut want: Vec<(u64, String)> = (0..meta.num_rows()).map(|r| (index.value(r), id.value(r).to_string())).collect();
        want.sort();
        let want: Vec<String> = want.into_iter().map(|(_, id)| id).collect();

        ok(&mzpc(&out, &mzml, &[]));
        let xml = std::fs::read_to_string(&mzml).unwrap();
        let got: Vec<&str> = xml.split("<spectrum id=\"").skip(1).map(|s| s.split('"').next().unwrap()).collect();
        assert_eq!(got, want, "{args:?}: the export must hold exactly the archive's spectra");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A rewritten data facet's `spectrum_count` is one past the largest (renumbered) index left in it,
/// the bound a reader iterates to (issue #1, D1), not the number of spectra it holds: a data facet
/// holds only the spectra with points in it. On tiny, spectrum 1 is the profile spectrum in
/// spectra_data, and spectra_peaks holds 0 and 3 (2 is an empty centroid spectrum). `--ms-level 1`
/// keeps 0, 2 and 3 as 0, 1 and 2; `--rt 0-1` keeps 3 as 0 (2 states no time, and no window holds
/// it; through 0.19 it was stored at 0 and kept as 0, with 3 as 1); `--ms-level 2` keeps 1 as 0.
/// With the sparse indices a rewrite used to keep, these were 4, 4 and 2.
#[test]
fn rewritten_data_facets_declare_an_index_bound() {
    let dir = scratch("count_bound");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzpeak");
    for (args, data, peaks) in [(["--ms-level", "1"], "0", "3"), (["--rt", "0-1"], "0", "1"), (["--ms-level", "2"], "1", "0")] {
        ok(&mzpc(&src, &out, &args));
        assert_eq!(footer(&out, "spectra_data.parquet", "spectrum_count").as_deref(), Some(data), "{args:?}: spectra_data");
        assert_eq!(footer(&out, "spectra_peaks.parquet", "spectrum_count").as_deref(), Some(peaks), "{args:?}: spectra_peaks");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A rewritten facet must not embed the pre-filter counts in `ARROW:schema`. arrow-rs folds the source
/// footer into the schema it reads, the rewrite's writer serialised that schema, and Arrow C++ and
/// pyarrow return the embedded metadata: after `--ms-level 1`, `spectra_data` said `spectrum_count=1`
/// on 0 rows.
#[test]
fn rewrite_embeds_no_stale_counts_in_the_arrow_schema() {
    let dir = scratch("arrow_schema");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzpeak");
    ok(&mzpc(&src, &out, &["--ms-level", "1"]));
    let names: Vec<String> = zip::ZipArchive::new(File::open(&out).unwrap())
        .unwrap()
        .file_names()
        .filter(|n| n.ends_with(".parquet"))
        .map(str::to_string)
        .collect();
    for name in names {
        let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(&out, &name))).unwrap();
        let meta = b.metadata().file_metadata();
        let Some(embedded) = meta.key_value_metadata().and_then(|kvs| kvs.iter().find(|kv| kv.key == "ARROW:schema")).cloned() else {
            continue;
        };
        // Given only the ARROW:schema entry, the schema's metadata is exactly what that entry embeds.
        let schema = parquet::arrow::parquet_to_arrow_schema(meta.schema_descr(), Some(&vec![embedded])).unwrap();
        let counts: Vec<&String> = schema.metadata().keys().filter(|k| k.ends_with("_count")).collect();
        assert!(counts.is_empty(), "{name} embeds {counts:?} in ARROW:schema");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// (d) `--rt` parsing, driven through the CLI (the crate has no library target to call into): an
/// omitted bound is open, and a reversed or non-numeric range exits 1 without writing anything. The
/// bounds are read back from the filter's data-processing entry. `--rt=` because clap reads a bare
/// `-30` as a flag.
#[test]
fn rt_parses_open_bounds_and_refuses_bad_ranges() {
    let dir = scratch("parse_rt");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzpeak");
    // tiny's spectra sit at 0.70, 5.89 and 5.99 min; `scan=21` states no time, which no window holds,
    // an open one neither.
    for (arg, recorded, kept) in [("10-", "rt=10-inf", 0), ("-30", "rt=-inf-30", 3)] {
        ok(&mzpc(&src, &out, &[&format!("--rt={arg}")]));
        let index = String::from_utf8(member(&out, "mzpeak_index.json")).unwrap();
        assert!(index.contains(recorded), "--rt {arg}: expected `{recorded}` in the index:\n{index}");
        assert_eq!(table(&out, "spectra_metadata.parquet").num_rows(), kept, "--rt {arg}");
    }
    for arg in ["5-1", "a-b"] {
        let _ = std::fs::remove_file(&out);
        let r = mzpc(&src, &out, &[&format!("--rt={arg}")]);
        let stderr = String::from_utf8_lossy(&r.stderr);
        assert_eq!(r.status.code(), Some(1), "--rt {arg}; stderr:\n{stderr}");
        assert!(stderr.contains("--rt"), "--rt {arg}: the error must name the flag; stderr:\n{stderr}");
        assert!(!out.exists(), "--rt {arg} wrote output");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Item 1: an archive with wavelength spectra filters by MS level and takes an SDRF. `--ms-level`
/// leaves the wavelength (UV/PDA) spectra out, facets and all, as the mzML export does: they have no
/// MS level. Their facets used to fail classification and abort every filter.
#[test]
fn wavelength_archive_filters_by_ms_level_and_takes_an_sdrf() {
    let dir = scratch("wavelength");
    let src = convert(PDA_UV, &dir);
    assert_eq!(table(&src, "wavelength_spectra_metadata.parquet").num_rows(), 8, "the fixture holds 8 UV spectra");

    let sdrf = dir.join("s.tsv");
    std::fs::write(&sdrf, "source name\tcomment[data file]\nsample 1\tpda_uv.raw\n").unwrap();
    let out = dir.join("f.mzpeak");
    let r = mzpc(&src, &out, &["--ms-level", "1", "--sdrf", sdrf.to_str().unwrap()]);
    ok(&r);

    let meta = table(&out, "spectra_metadata.parquet");
    assert_eq!(meta.num_rows(), 1);
    assert_eq!(column::<UInt8Array>(&meta, "ms_level").value(0), 1);
    let names: Vec<String> = zip::ZipArchive::new(File::open(&out).unwrap()).unwrap().file_names().map(str::to_string).collect();
    assert!(names.iter().all(|n| !n.starts_with("wavelength_spectra")), "UV facets survived --ms-level: {names:?}");
    assert!(String::from_utf8_lossy(&r.stderr).contains("leaves out the 8 wavelength"), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(member(&out, "sample_metadata/sdrf.tsv"), std::fs::read(&sdrf).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--rt` keeps the wavelength spectra inside the window in all three of their facets, numbered 0..n-1
/// as the mass spectra are, and their footer counts follow: the entity count one past the largest
/// index left (it said 7 while indices 4-6 were kept as they were).
#[test]
fn an_rt_archive_filter_keeps_the_wavelength_spectra_in_the_window() {
    let dir = scratch("wavelength-rt");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzpeak");
    ok(&mzpc(&src, &out, &["--rt", "0.003-0.0055"]));
    let meta = table(&out, "wavelength_spectra_metadata.parquet");
    assert_eq!(column::<UInt64Array>(&meta, "index").values().as_ref(), &[0u64, 1, 2], "scans 5, 6 and 7 lie in the window");
    let ids: Vec<String> = column::<LargeStringArray>(&meta, "id").iter().map(|id| id.unwrap().to_string()).collect();
    assert_eq!(ids, ["function=3 process=0 scan=5", "function=3 process=0 scan=6", "function=3 process=0 scan=7"]);
    let scans = table(&out, "wavelength_spectra_metadata_scans.parquet");
    assert_eq!(indices(&scans, "source_index"), [Some(0), Some(1), Some(2)]);
    let data = table(&out, "wavelength_spectra_data.parquet");
    assert_eq!(data.num_rows(), 3 * 191);
    let data_key = leaves_but(&data, &[]).into_iter().find(|(name, _)| name.ends_with(".wavelength_spectrum_index")).unwrap().0;
    assert_eq!(indices(&data, &data_key).into_iter().collect::<HashSet<_>>(), [Some(0), Some(1), Some(2)].into());
    let count = |name: &str, key: &str| footer(&out, name, key);
    assert_eq!(count("wavelength_spectra_metadata.parquet", "wavelength_spectrum_count").as_deref(), Some("3"));
    assert_eq!(count("wavelength_spectra_metadata.parquet", "wavelength_spectrum_data_point_count").as_deref(), Some("573"));
    assert_eq!(count("wavelength_spectra_data.parquet", "wavelength_spectrum_count").as_deref(), Some("3"));
    assert_eq!(count("wavelength_spectra_data.parquet", "wavelength_spectrum_data_point_count").as_deref(), Some("573"));
    // The mass spectra: the MS1 at index 0 lies outside the window, the MS2 at 1 inside.
    assert_eq!(renumbered(&out), serde_json::json!(["spectrum", "wavelength_spectrum"]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Item 2: `--drop-aux` must not take a core facet with it — not by name, not by a careless glob.
#[test]
fn drop_aux_refuses_to_remove_a_core_facet() {
    let dir = scratch("drop_core");
    let src = convert(TINY, &dir);
    let out = dir.join("f.mzpeak");
    for glob in ["spectra_data.parquet", "spectra_metadata_precursors.parquet", "chromatograms_data.parquet", "chromatograms_metadata.parquet", "*.parquet"] {
        let r = mzpc(&src, &out, &["--drop-aux", glob]);
        let stderr = String::from_utf8_lossy(&r.stderr);
        assert_eq!(r.status.code(), Some(1), "--drop-aux {glob} must be refused; stderr:\n{stderr}");
        assert!(!out.exists() && !dir.join("f.mzpeak.tmp").exists(), "--drop-aux {glob} wrote output");
    }
    // The refusal is about core facets, not the flag: `--no-vendor` (a `vendor*` drop) still runs.
    ok(&mzpc(&src, &out, &["--no-vendor"]));
    // Wavelength (UV/PDA) facets reference only each other: stripping all of them stays allowed.
    let uv_dir = scratch("drop_uv");
    let uv = convert(PDA_UV, &uv_dir);
    let stripped = uv_dir.join("f.mzpeak");
    ok(&mzpc(&uv, &stripped, &["--drop-aux", "wavelength_spectra*"]));
    let names: Vec<String> = zip::ZipArchive::new(File::open(&stripped).unwrap()).unwrap().file_names().map(str::to_string).collect();
    assert!(names.iter().all(|n| !n.starts_with("wavelength_spectra")), "UV facets survived: {names:?}");
    let _ = std::fs::remove_dir_all(&uv_dir);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── the wavelength (UV/PDA) spectra of an archive → mzML export ────────────────────────────────────

/// Each `<spectrum ...>` element of an mzML, up to its `</spectrum>`.
fn spectrum_blocks(xml: &str) -> Vec<&str> {
    xml.match_indices("<spectrum ").map(|(at, _)| &xml[at..at + xml[at..].find("</spectrum>").unwrap()]).collect()
}

/// The ids of an mzML's spectra, in document order.
fn spectrum_ids(mzml: &Path) -> Vec<String> {
    let xml = std::fs::read_to_string(mzml).unwrap();
    spectrum_blocks(&xml)
        .iter()
        .map(|b| b.split(" id=\"").nth(1).and_then(|v| v.split('"').next()).unwrap().to_string())
        .collect()
}

/// Each wavelength spectrum's element of an mzML, up to its arrays.
fn wavelength_heads(mzml: &Path) -> Vec<String> {
    let xml = std::fs::read_to_string(mzml).unwrap();
    spectrum_blocks(&xml)
        .into_iter()
        .filter(|b| b.contains(r#"accession="MS:1000617""#))
        .map(|b| b[..b.find("<binaryDataArrayList").unwrap()].to_string())
        .collect()
}

/// The source's spectrum ids, wavelength spectra included, in its order.
fn pda_source_ids() -> Vec<String> {
    spectrum_ids(Path::new(PDA_UV))
}

/// The export read the mass-spectrum facets only: a PDA run's archive came out without its UV spectra
/// (8 of the fixture's 10 spectra; 520 of the corpus TOFsulfas file's 732), and nothing said so. They
/// come back in time order, which for this fixture is also its source order.
#[test]
fn the_mzml_export_carries_the_wavelength_spectra_in_time_order() {
    let dir = scratch("uv-export");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzML");
    ok(&mzpc(&src, &out, &[]));
    assert_eq!(spectrum_ids(&out), pda_source_ids());
    assert!(std::fs::read_to_string(&out).unwrap().contains(r#"<spectrumList count="10""#));
    assert_eq!(wavelength_heads(&out).len(), 8);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_exported_wavelength_arrays_are_the_sources() {
    use mzdata::prelude::*;
    use mzdata::spectrum::ArrayType;
    let dir = scratch("uv-arrays");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzML");
    ok(&mzpc(&src, &out, &[]));
    type Uv = (Vec<f32>, Vec<f32>, f64);
    let read = |path: &Path| -> std::collections::BTreeMap<String, Uv> {
        mzdata::io::mzml::MzMLReader::open_path(path)
            .unwrap()
            .filter(|s| s.spectrum_type().is_some_and(|t| t.default_main_axis() == ArrayType::WavelengthArray))
            .map(|s| {
                let arrays = s.raw_arrays().unwrap();
                let wavelengths = arrays.get(&ArrayType::WavelengthArray).unwrap().to_f32().unwrap().to_vec();
                (s.id().to_string(), (wavelengths, arrays.intensities().unwrap().to_vec(), s.start_time()))
            })
            .collect()
    };
    let (source, exported) = (read(Path::new(PDA_UV)), read(&out));
    assert_eq!(source.len(), 8);
    assert_eq!(source.keys().collect::<Vec<_>>(), exported.keys().collect::<Vec<_>>());
    for (id, (wavelengths, intensities, time)) in &source {
        let (w, i, t) = &exported[id];
        assert_eq!((w, i), (wavelengths, intensities), "{id}: arrays differ");
        assert!((t - time).abs() < 1e-6, "{id}: time {t} vs {time}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// mzdata's writer sums every spectrum it writes into its TIC and base-peak chromatograms, so a PDA
/// run's absorbance, negative values included, landed in the mass spectrometer's summary: on `--to mzml`
/// from the source (10 points, -4389 among them) and on the export. The source's own TIC (2,360 points)
/// is kept as it is on both routes, so the summed one is the base-peak chromatogram alone: `BPC`, a
/// point for the one MS1 spectrum, on both routes (through 0.17.0-rc.1 the direct route's was the
/// writer's `BIC` over both mass spectra, the archive's the MS1-summed `BPC`).
#[test]
fn the_mzml_tic_sums_the_mass_spectra_only() {
    use mzdata::prelude::*;
    let dir = scratch("uv-tic");
    let src = convert(PDA_UV, &dir);
    let export = dir.join("export.mzML");
    ok(&mzpc(&src, &export, &[]));
    let direct = dir.join("direct.mzML");
    ok(&mzpc(Path::new(PDA_UV), &direct, &[]));
    for (mzml, bpc, points) in [(&export, "BPC", 1), (&direct, "BPC", 1)] {
        let mut reader = mzdata::io::mzml::MzMLReader::open_path(mzml).unwrap();
        let tic = reader.get_chromatogram_by_id("TIC").unwrap_or_else(|| panic!("{}: no TIC", mzml.display()));
        assert_eq!(tic.intensity().unwrap().len(), 2360, "{}: the source's TIC, kept as it is", mzml.display());
        let chrom = reader.get_chromatogram_by_id(bpc).unwrap_or_else(|| panic!("{}: no {bpc}", mzml.display()));
        let intensity = chrom.intensity().unwrap();
        assert_eq!(intensity.len(), points, "{}: {bpc} has a point per MS1 spectrum summed, UV excluded", mzml.display());
        assert!(intensity.iter().all(|&v| v >= 0.0), "{}: {bpc} {intensity:?}", mzml.display());
        assert!(reader.get_chromatogram_by_id("BIC").is_none(), "{}: one base-peak chromatogram", mzml.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// What mzdata's writer states for a wavelength spectrum that it does not have — `ms level` 0,
/// `positive scan`, a second type term, an `ion injection time` of 0 — is blanked, on both lanes. The
/// export also leaves out the summaries the archive computed from the arrays.
#[test]
fn an_exported_wavelength_spectrum_states_only_what_it_has() {
    let dir = scratch("uv-terms");
    let src = convert(PDA_UV, &dir);
    let export = dir.join("export.mzML");
    ok(&mzpc(&src, &export, &[]));
    let direct = dir.join("direct.mzML");
    ok(&mzpc(Path::new(PDA_UV), &direct, &[]));
    for (mzml, from_archive) in [(&export, true), (&direct, false)] {
        let heads = wavelength_heads(mzml);
        assert_eq!(heads.len(), 8, "{}", mzml.display());
        for head in heads {
            assert_eq!(head.matches(r#"accession="MS:1000804""#).count(), 1, "{head}");
            for invented in [r#"name="ms level""#, r#"name="positive scan""#, r#"name="ion injection time""#] {
                assert!(!head.contains(invented), "{}: {invented} in {head}", mzml.display());
            }
            if from_archive {
                for computed in ["MS:1000285", "MS:1000505", "MS:1000504", "MS:1003812"] {
                    assert!(!head.contains(computed), "{computed} in {head}");
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wavelength spectrum has no MS level: in a search engine's MS2 slice it would read as MS1 profile
/// data with wavelengths for m/z. The export leaves them out and says so, as filtering into an archive
/// does (`wavelength_archive_filters_by_ms_level_and_takes_an_sdrf`).
#[test]
fn an_ms_level_export_leaves_the_wavelength_spectra_out_and_says_so() {
    let dir = scratch("uv-ms-level");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzML");
    let r = mzpc(&src, &out, &["--ms-level", "2"]);
    ok(&r);
    assert_eq!(spectrum_ids(&out), ["function=2 process=0 scan=1"]);
    assert!(String::from_utf8_lossy(&r.stderr).contains("leaves out the 8 wavelength"), "{}", String::from_utf8_lossy(&r.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_rt_export_keeps_the_wavelength_spectra_in_the_window() {
    let dir = scratch("uv-rt");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzML");
    ok(&mzpc(&src, &out, &["--rt", "0.003-0.0055"]));
    assert_eq!(
        spectrum_ids(&out),
        ["function=3 process=0 scan=5", "function=3 process=0 scan=6", "function=3 process=0 scan=7", "function=2 process=0 scan=1"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `MZPC_MAX_SPECTRA` takes the first spectra of the export's order, a wavelength spectrum counting as
/// one, as it does in every import lane.
#[test]
fn the_spectrum_cap_counts_wavelength_spectra() {
    let dir = scratch("uv-cap");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzML");
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(&src)
        .arg("-o")
        .arg(&out)
        .arg("--force")
        .env("MZPC_MAX_SPECTRA", "5")
        .output()
        .unwrap();
    ok(&r);
    assert_eq!(spectrum_ids(&out), pda_source_ids()[..5]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// archive → mzML → archive keeps every wavelength spectrum, and a second export still states each
/// type term once: the duplicate the reader hands over does not grow with each round trip.
#[test]
fn the_wavelength_facet_survives_an_mzml_round_trip() {
    let dir = scratch("uv-round-trip");
    let src = convert(PDA_UV, &dir);
    let mzml = dir.join("f.mzML");
    ok(&mzpc(&src, &mzml, &[]));
    let back = dir.join("back.mzpeak");
    ok(&mzpc(&mzml, &back, &[]));
    assert_eq!(table(&back, "wavelength_spectra_metadata.parquet").num_rows(), 8);
    assert_eq!(table(&back, "wavelength_spectra_data.parquet").num_rows(), 1528);
    let again = dir.join("again.mzML");
    ok(&mzpc(&back, &again, &[]));
    assert_eq!(spectrum_ids(&again), pda_source_ids());
    for head in wavelength_heads(&again) {
        assert_eq!(head.matches(r#"accession="MS:1000804""#).count(), 1, "{head}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explicitly_dropped_wavelength_signal_is_not_parsed() {
    let dir = scratch("drop-malformed-optional");
    let archive = convert(PDA_UV, &dir);
    let unpacked = dir.join("unpacked");
    std::fs::create_dir_all(&unpacked).unwrap();
    let mut reader = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    reader.extract(&unpacked).unwrap();
    std::fs::write(unpacked.join("wavelength_spectra_data.parquet"), b"damaged optional member").unwrap();
    let output = dir.join("without-wavelength.mzpeak");
    ok(&mzpc(&unpacked, &output, &["--drop-aux", "wavelength_spectra*"]));
    let manifest: serde_json::Value = serde_json::from_slice(&member(&output, "mzpeak_index.json")).unwrap();
    assert!(manifest["files"].as_array().unwrap().iter().all(|f| f["entity_type"] != "wavelength_spectrum"));
    assert!(table(&output, "spectra_metadata.parquet").num_rows() > 0);
    let _ = std::fs::remove_dir_all(dir);
}

/// `--drop-aux` can take one wavelength member and leave the others; the reader then panicked on the
/// arrays it could not find.
#[test]
fn an_archive_without_its_wavelength_arrays_still_exports() {
    let dir = scratch("uv-no-data");
    let src = convert(PDA_UV, &dir);
    let stripped = dir.join("no-data.mzpeak");
    ok(&mzpc(&src, &stripped, &["--drop-aux", "wavelength_spectra_data.parquet"]));
    let out = dir.join("f.mzML");
    let r = mzpc(&stripped, &out, &[]);
    ok(&r);
    assert_eq!(spectrum_ids(&out).len(), 10, "wavelength metadata can be exported without signal");
    let _ = std::fs::remove_dir_all(&dir);
}

/// MS:1000789 and MS:1000790 are mass spectra, children of MS1 and MSn spectrum. mzdata's
/// `is_mass_spectrum` tests direct parents only, so a guard keyed on it would take them out of the
/// summed chromatograms — the base-peak one here, the source carrying its own TIC. The summed
/// chromatograms hold the MS1 spectra, so it is the fixture's MS1 spectrum that is retyped.
#[test]
fn mass_spectra_of_a_child_type_stay_in_the_tic() {
    use mzdata::prelude::*;
    let dir = scratch("child-types");
    let src = std::fs::read_to_string(PDA_UV).unwrap();
    let retyped = src.replacen(
        r#"accession="MS:1000579" name="MS1 spectrum""#,
        r#"accession="MS:1000789" name="enhanced multiply charged spectrum""#,
        1,
    );
    assert_ne!(retyped, src, "the fixture's MS1 spectrum term moved");
    let input = dir.join("child-types.mzML");
    std::fs::write(&input, retyped).unwrap();
    let out = dir.join("out.mzML");
    ok(&mzpc(&input, &out, &[]));
    let mut reader = mzdata::io::mzml::MzMLReader::open_path(&out).unwrap();
    assert_eq!(reader.get_chromatogram_by_id("BPC").unwrap().intensity().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Filtering straight to mzML, and filtering into an archive and exporting that, write the same
/// spectra: the two routes take the same rules for wavelength spectra.
#[test]
fn the_direct_and_the_two_step_export_agree_on_wavelength_spectra() {
    let dir = scratch("uv-two-routes");
    let src = convert(PDA_UV, &dir);
    for (tag, args) in [("ms-level", ["--ms-level", "2"]), ("rt", ["--rt", "0.003-0.0055"])] {
        let direct = dir.join(format!("{tag}.direct.mzML"));
        ok(&mzpc(&src, &direct, &args));
        let archive = dir.join(format!("{tag}.mzpeak"));
        ok(&mzpc(&src, &archive, &args));
        let two_step = dir.join(format!("{tag}.two-step.mzML"));
        ok(&mzpc(&archive, &two_step, &[]));
        assert_eq!(spectrum_ids(&direct), spectrum_ids(&two_step), "{tag}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The vendored reader never read the wavelength scans facet, so every exported UV spectrum lost what
/// its scan states: here each one's `preset scan configuration` 3.
#[test]
fn the_export_keeps_what_a_wavelength_scan_states() {
    let dir = scratch("uv-scan-values");
    let src = convert(PDA_UV, &dir);
    let out = dir.join("f.mzML");
    ok(&mzpc(&src, &out, &[]));
    let heads = wavelength_heads(&out);
    assert_eq!(heads.len(), 8);
    for head in heads {
        let scan = &head[head.find("<scan ").or_else(|| head.find("<scan>")).expect("a scan")..];
        assert!(scan.contains(r#"accession="MS:1000616""#) && scan.contains(r#"value="3""#), "{head}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without its scans facet (`--drop-aux` can take it) a wavelength spectrum keeps the time the
/// metadata facet states.
#[test]
fn a_wavelength_spectrum_without_its_scan_keeps_its_time() {
    use mzdata::prelude::*;
    let dir = scratch("uv-no-scans");
    let src = convert(PDA_UV, &dir);
    let stripped = dir.join("no-scans.mzpeak");
    ok(&mzpc(&src, &stripped, &["--drop-aux", "wavelength_spectra_metadata_scans.parquet"]));
    let out = dir.join("f.mzML");
    ok(&mzpc(&stripped, &out, &[]));
    let times = |path: &Path| -> Vec<(String, f64)> {
        mzdata::io::mzml::MzMLReader::open_path(path).unwrap().map(|s| (s.id().to_string(), s.start_time())).collect()
    };
    let (source, exported) = (times(Path::new(PDA_UV)), times(&out));
    assert_eq!(source.len(), exported.len());
    for ((id, t), (exported_id, e)) in source.iter().zip(&exported) {
        assert_eq!(id, exported_id);
        assert!((t - e).abs() < 1e-6, "{id}: {e} vs {t}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wavelength range the source states wins over the one the archive computed from the arrays, and
/// a spectrum that states none gains none.
#[test]
fn a_stated_wavelength_range_wins_over_the_computed_one() {
    let dir = scratch("uv-stated-range");
    let text = std::fs::read_to_string(PDA_UV).unwrap();
    let at = text.find(r#"id="function=3 process=0 scan=5""#).unwrap();
    let term = r#"<cvParam cvRef="MS" accession="MS:1000804" name="electromagnetic radiation spectrum" value=""/>"#;
    let end = at + text[at..].find(term).unwrap() + term.len();
    let stated = concat!(
        "\n        <cvParam cvRef=\"MS\" accession=\"MS:1000619\" name=\"lowest observed wavelength\" value=\"190\" unitCvRef=\"UO\" unitAccession=\"UO:0000018\" unitName=\"nanometer\"/>",
        "\n        <cvParam cvRef=\"MS\" accession=\"MS:1000618\" name=\"highest observed wavelength\" value=\"800\" unitCvRef=\"UO\" unitAccession=\"UO:0000018\" unitName=\"nanometer\"/>"
    );
    let input = dir.join("stated-range.mzML");
    std::fs::write(&input, format!("{}{stated}{}", &text[..end], &text[end..])).unwrap();
    let archive = dir.join("stated-range.mzpeak");
    ok(&mzpc(&input, &archive, &[]));
    let out = dir.join("f.mzML");
    ok(&mzpc(&archive, &out, &[]));
    for head in wavelength_heads(&out) {
        if head.contains(r#"id="function=3 process=0 scan=5""#) {
            assert_eq!((head.matches("MS:1000619").count(), head.matches("MS:1000618").count()), (1, 1), "{head}");
            assert!(head.contains(r#"value="190"#) && head.contains(r#"value="800"#), "the stated range was replaced: {head}");
        } else {
            assert!(!head.contains("MS:1000619") && !head.contains("MS:1000618"), "a computed range was added: {head}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every member of a rewritten archive carries the SHA-512 of the bytes actually written. The rewrite
/// re-encodes each Parquet facet, and it used to keep the source's checksum for them (9 of 12 members
/// of a filtered MALDI archive mismatched, review 2026-09-30).
#[test]
fn rewritten_members_carry_their_own_checksums() {
    let dir = scratch("checksums");
    let src = convert(TINY, &dir);
    for (tag, extra) in [("ms1", &["--ms-level", "1"][..]), ("rt", &["--rt", "0-1"][..])] {
        let out = dir.join(format!("{tag}.mzpeak"));
        ok(&mzpc(&src, &out, extra));
        let checked = checksums_match(&out, tag);
        assert!(checked >= 5, "{tag}: only {checked} members carry a checksum");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Assert every member the index gives a checksum carries the SHA-512 of its bytes; how many did.
fn checksums_match(archive: &Path, tag: &str) -> usize {
    use sha2::{Digest, Sha512};
    let index: serde_json::Value = serde_json::from_slice(&member(archive, "mzpeak_index.json")).unwrap();
    let mut checked = 0;
    for f in index["files"].as_array().unwrap() {
        let name = f["name"].as_str().unwrap();
        let Some(want) = f["checksum"]["value"].as_str().or_else(|| f["checksum"].as_str()) else { continue };
        let got: String = Sha512::digest(member(archive, name)).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, want, "{tag}: {name} carries a stale checksum");
        checked += 1;
    }
    checked
}

/// An archive's SDRF replaced (`--drop-aux 'sample_metadata/*' --sdrf new.tsv`) is referenced as
/// the new file. The source's `study` / `sample_metadata` blocks used to be carried AFTER the
/// embed, over its blocks: the new member was described by the old file's checksum and accession.
#[test]
fn a_replaced_sdrf_is_referenced_as_the_new_file() {
    use sha2::{Digest, Sha256};
    let dir = scratch("sdrf-replaced");
    let (old, new) = (dir.join("old.tsv"), dir.join("new.tsv"));
    std::fs::write(&old, "source name\tassay name\nS1\tA1\n").unwrap();
    std::fs::write(&new, "source name\tassay name\nS2\tA2\n").unwrap();
    let src = dir.join("src.mzpeak");
    ok(&mzpc(Path::new(TINY), &src, &["--sdrf", old.to_str().unwrap()]));
    let out = dir.join("out.mzpeak");
    ok(&mzpc(&src, &out, &["--drop-aux", "sample_metadata/*", "--sdrf", new.to_str().unwrap()]));
    let bytes = std::fs::read(&new).unwrap();
    assert_eq!(member(&out, "sample_metadata/sdrf.tsv"), bytes);
    let m = serde_json::from_slice::<serde_json::Value>(&member(&out, "mzpeak_index.json")).unwrap()["metadata"].clone();
    let sha: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!((&m["sample_metadata"]["sha256"], &m["study"]["dataset_accession"]), (&serde_json::json!(sha), &serde_json::json!("new")), "{m:#}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PNG header stating `w`×`h`: all the embed reads.
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&w.to_be_bytes());
    png.extend_from_slice(&h.to_be_bytes());
    png.extend_from_slice(&[8, 2, 0, 0, 0]);
    png
}

/// `--image` into an imaging archive: the image is placed on the grid of the source's
/// `metadata.imaging` marker and joins it. The marker used to be carried only after the embed, so
/// every `--image` here was refused ("no pixel positions"), and carried after it the source's block
/// would have replaced the embed's `images[]`. The archive was converted beside its sibling image,
/// as the HR2MSI corpus runs are: that image is kept, not embedded a second time, and the new one
/// takes the next member name.
#[test]
fn an_image_joins_the_marker_of_an_imaging_archive() {
    const IMZML: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid");
    let dir = scratch("image");
    for ext in ["imzML", "ibd"] {
        std::fs::copy(format!("{IMZML}.{ext}"), dir.join(format!("grid.{ext}"))).unwrap();
    }
    std::fs::write(dir.join("grid-opticalimage.png"), png(8, 4)).unwrap();
    let src = dir.join("grid.mzpeak");
    ok(&mzpc(&dir.join("grid.imzML"), &src, &[]));
    let slide = dir.join("slide.png");
    std::fs::write(&slide, png(16, 12)).unwrap();
    let out = dir.join("with.mzpeak");
    ok(&mzpc(&src, &out, &["--image", slide.to_str().unwrap()]));

    let imaging = |a: &Path| serde_json::from_slice::<serde_json::Value>(&member(a, "mzpeak_index.json")).unwrap()["metadata"]["imaging"].clone();
    let (was, is) = (imaging(&src), imaging(&out));
    for key in ["enabled", "is_imaging", "coordinate_base", "pixel_count", "pixel_count_source", "pixel_size_um", "provenance"] {
        assert_eq!(was[key], is[key], "{key}: {is:#}");
    }
    assert_eq!(was["pixel_count"], serde_json::json!({"x": 3, "y": 3}));
    let images = is["images"].as_array().unwrap();
    assert_eq!((images.len(), &images[0]), (2, &was["images"][0]), "{is:#}");
    assert_eq!(images[1]["archive_path"], "images/image_0001.png");
    assert_eq!(images[1]["source_name"], "slide.png");
    let matrix: Vec<f64> = images[1]["affine"]["matrix"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
    // The image's extent on the grid's, pixel centre to pixel centre: a = Nx/W, c = 0.5 + 0.5·Nx/W
    // (it was the corner-centre mapping, [2/15, 0, 1, 0, 2/11, 1]).
    let want = [3.0 / 16.0, 0.0, 0.5 + 1.5 / 16.0, 0.0, 3.0 / 12.0, 0.5 + 1.5 / 12.0];
    assert!(matrix.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-12), "16×12 onto 3×3: {matrix:?}");
    assert_eq!(images[1]["affine"]["registration_quality"], "assumed_full_extent");
    assert_eq!(member(&out, "images/image_0000.png"), png(8, 4));
    assert_eq!(member(&out, "images/image_0001.png"), png(16, 12));
    assert!(checksums_match(&out, "image") >= 6);

    // Replaced: the dropped image leaves `images[]` with its member (it stayed listed, beside the
    // new one under the same name).
    let replaced = dir.join("replaced.mzpeak");
    ok(&mzpc(&src, &replaced, &["--drop-aux", "images/*", "--image", slide.to_str().unwrap()]));
    let images = imaging(&replaced)["images"].as_array().unwrap().clone();
    assert_eq!(images.len(), 1, "{images:#?}");
    assert_eq!((&images[0]["archive_path"], &images[0]["source_name"]), (&serde_json::json!("images/image_0000.png"), &serde_json::json!("slide.png")));
    assert_eq!(member(&replaced, "images/image_0000.png"), png(16, 12));
    assert!(checksums_match(&replaced, "replaced") >= 6);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An archive of one MS1 spectrum (`scan=1`) and `ms2` MS2 spectra selected from it, written through
/// the writer: every MS2's precursor and selected ion name the MS1 as their parent.
fn write_parent_and_fragments(path: &Path, ms2: usize) {
    use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
    use mzdata::spectrum::{MultiLayerSpectrum, Precursor, SelectedIon, SignalContinuity, SpectrumDescription};
    use mzpeak_prototyping::writer::MzPeakWriterType;

    let spectrum = |index: usize| -> MultiLayerSpectrum {
        let mut arrays = BinaryArrayMap::new();
        let mut mz = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
        mz.update_buffer(&[100.0f64, 200.0]).unwrap();
        arrays.add(mz);
        let mut intensity = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
        intensity.update_buffer(&[1.0f32, 2.0]).unwrap();
        arrays.add(intensity);
        let mut descr = SpectrumDescription {
            id: format!("scan={}", index + 1),
            index,
            ms_level: if index == 0 { 1 } else { 2 },
            signal_continuity: SignalContinuity::Centroid,
            ..Default::default()
        };
        if index > 0 {
            descr.precursor = vec![Precursor {
                ions: vec![SelectedIon { mz: 500.0, ..Default::default() }],
                precursor_id: Some("scan=1".to_string()),
                ..Default::default()
            }];
        }
        MultiLayerSpectrum::new(descr, Some(arrays), None, None)
    };
    let probe = spectrum(1);
    let mut writer = MzPeakWriterType::<File>::builder()
        .chromatogram_chunked_encoding(None)
        .sample_array_types_from_spectra(std::iter::once(probe.clone()))
        .sample_array_types_for_peaks_from_spectra(std::iter::once(probe))
        .build(File::create(path).unwrap(), false);
    for index in 0..=ms2 {
        writer.write_spectrum(&spectrum(index)).unwrap();
    }
    writer.finish_parquet().unwrap().finish().unwrap();
}

/// The references a filter nulls are reported once per facet, with the facet's name and its total.
/// The rewrite reads a facet in batches of 1024 rows, and the warning came once per batch: a Thermo
/// run filtered to `--ms-level 2` printed it 24 times. Here 1,100 fragments lose their parent, in the
/// precursors and the selected-ions facet: two lines, not four.
#[test]
fn nulled_references_are_reported_once_per_facet() {
    let dir = scratch("warn_once");
    let src = dir.join("src.mzpeak");
    write_parent_and_fragments(&src, 1100);
    let precursors = table(&src, "spectra_metadata_precursors.parquet");
    assert_eq!(indices(&precursors, "precursor_index"), vec![Some(0); 1100], "every fragment names the MS1 as its parent");

    let out = dir.join("f.mzpeak");
    let r = mzpc(&src, &out, &["--ms-level", "2"]);
    ok(&r);
    assert_eq!(indices(&table(&out, "spectra_metadata_precursors.parquet"), "precursor_index"), vec![None; 1100]);
    let stderr = String::from_utf8_lossy(&r.stderr);
    let warnings: Vec<&str> = stderr.lines().filter(|l| l.contains("referenced a filtered-out spectrum")).collect();
    assert_eq!(warnings.len(), 2, "one warning per facet:\n{stderr}");
    for facet in ["spectra_metadata_precursors.parquet", "spectra_metadata_selected_ions.parquet"] {
        let line = warnings.iter().find(|l| l.contains(facet)).unwrap_or_else(|| panic!("no warning names {facet}:\n{stderr}"));
        assert!(line.contains("1100 rows"), "{line}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The encodings of one Parquet column, per row group.
fn column_encodings(archive: &Path, name: &str, column: &str) -> Vec<Vec<parquet::basic::Encoding>> {
    use parquet::file::reader::{FileReader, SerializedFileReader};
    let reader = SerializedFileReader::new(bytes::Bytes::from(member(archive, name))).unwrap();
    let meta = reader.metadata();
    let i = meta
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .position(|c| c.path().string() == column)
        .unwrap_or_else(|| panic!("{name} has no column {column}"));
    meta.row_groups().iter().map(|rg| rg.column(i).encodings().collect()).collect()
}

fn is_dictionary(e: &parquet::basic::Encoding) -> bool {
    matches!(e, parquet::basic::Encoding::RLE_DICTIONARY | parquet::basic::Encoding::PLAIN_DICTIONARY)
}

/// `archive` as `dst`, with the Parquet members named in `dictionary` rewritten so that the listed
/// columns are dictionary-encoded, as the facets of an archive written by 0.16.0 or earlier are
/// (the chunk bounds under parquet's global dictionary); everything else about the member — its
/// rows, schema and footer key-value metadata — stays as it was.
fn with_dictionary_columns(archive: &Path, dst: &Path, dictionary: &[(&str, &[&str])]) {
    use parquet::arrow::ArrowWriter;
    use parquet::basic::{Compression, Encoding, ZstdLevel};
    use parquet::file::properties::{WriterProperties, WriterVersion};
    use std::io::Write;
    let mut zin = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(File::create(dst).unwrap());
    for i in 0..zin.len() {
        let entry = zin.by_index(i).unwrap();
        let Some((_, columns)) = dictionary.iter().find(|(name, _)| *name == entry.name()) else {
            zout.raw_copy_file(entry).unwrap();
            continue;
        };
        let name = entry.name().to_string();
        drop(entry);
        let bytes = member(archive, &name);
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
        let schema = std::sync::Arc::new(builder.schema().as_ref().clone().with_metadata(std::collections::HashMap::new()));
        let kv: Vec<_> = builder
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .map(|v| v.iter().filter(|kv| kv.key != "ARROW:schema").cloned().collect())
            .unwrap_or_default();
        let mut props = WriterProperties::builder()
            .set_writer_version(WriterVersion::PARQUET_2_0)
            .set_compression(Compression::ZSTD(ZstdLevel::try_new(3).unwrap()))
            .set_key_value_metadata(Some(kv))
            .set_dictionary_enabled(false);
        for c in columns.iter() {
            let path: parquet::schema::types::ColumnPath = c.split('.').map(str::to_string).collect::<Vec<_>>().into();
            props = props.set_column_dictionary_enabled(path.clone(), true).set_column_encoding(path, Encoding::PLAIN);
        }
        let mut out = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut out, schema, Some(props.build())).unwrap();
        for batch in builder.build().unwrap() {
            writer.write(&batch.unwrap()).unwrap();
        }
        writer.close().unwrap();
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zout.start_file(name, opts).unwrap();
        zout.write_all(&out).unwrap();
    }
    zout.finish().unwrap();
}

/// A chunk facet's float bounds the source holds dictionary-encoded (every archive written by 0.16.0
/// or earlier) are re-encoded the converter's way — byte-stream split, dictionary off — while every
/// other column still follows the source: here an intensity column the source holds under a
/// dictionary keeps it. Followed, the bounds' dictionary was paid once per row group the byte cap
/// made (the corpus Lumos peak facet +1.19 %); re-encoded, that facet is 0.98 % smaller than its
/// source (owner decision D16, 2026-10-01). The bound values are unchanged.
#[test]
fn dictionary_chunk_bounds_of_an_older_archive_are_re_encoded_the_converters_way() {
    let dir = scratch("legacy-bounds");
    let src = convert(TINY, &dir);
    let legacy = dir.join("legacy.mzpeak");
    const BOUNDS: [&str; 2] = ["chunk.mz_chunk_start", "chunk.mz_chunk_end"];
    const INTENSITY: &str = "chunk.intensity.list.item";
    let members = ["spectra_data.parquet", "spectra_peaks.parquet"];
    with_dictionary_columns(&src, &legacy, &[(members[0], &["chunk.mz_chunk_start", "chunk.mz_chunk_end", INTENSITY]), (members[1], &["chunk.mz_chunk_start", "chunk.mz_chunk_end", INTENSITY])]);
    for m in members {
        for c in BOUNDS.iter().chain([INTENSITY].iter()) {
            assert!(column_encodings(&legacy, m, c).iter().all(|e| e.iter().any(is_dictionary)), "{m} {c}: the legacy stand-in is not dictionary-encoded");
        }
    }
    // A filter that keeps every spectrum: the facets are rewritten, nothing is dropped.
    let out = dir.join("filtered.mzpeak");
    ok(&mzpc(&legacy, &out, &["--rt", "0-100000"]));
    for m in members {
        for c in BOUNDS {
            for encodings in column_encodings(&out, m, c) {
                assert!(
                    encodings.contains(&parquet::basic::Encoding::BYTE_STREAM_SPLIT) && !encodings.iter().any(is_dictionary),
                    "{m} {c}: dictionary bounds must come out byte-stream split without a dictionary, got {encodings:?}"
                );
            }
        }
        assert!(column_encodings(&out, m, INTENSITY).iter().all(|e| e.iter().any(is_dictionary)), "{m} {INTENSITY}: every other column follows the source");
        // The bounds themselves are the source's.
        let (before, after) = (table(&legacy, m), table(&out, m));
        assert_eq!(before.num_rows(), after.num_rows(), "{m}: rows");
        let chunk = |t: &RecordBatch| t.column_by_name("chunk").unwrap().as_any().downcast_ref::<StructArray>().unwrap().clone();
        let (b, a) = (chunk(&before), chunk(&after));
        for c in ["mz_chunk_start", "mz_chunk_end"] {
            let f = |s: &StructArray| s.column_by_name(c).unwrap().as_any().downcast_ref::<Float64Array>().unwrap().values().to_vec();
            assert_eq!(f(&b), f(&a), "{m} {c}: values");
        }
    }
    // A filter of an archive this version wrote (bounds already byte-stream split) is unchanged.
    let fresh = dir.join("fresh.mzpeak");
    ok(&mzpc(&src, &fresh, &["--rt", "0-100000"]));
    for m in members {
        for c in BOUNDS {
            for encodings in column_encodings(&fresh, m, c) {
                assert!(encodings.contains(&parquet::basic::Encoding::BYTE_STREAM_SPLIT) && !encodings.iter().any(is_dictionary), "{m} {c}: {encodings:?}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_software_names_are_validated_by_accession_and_repaired_from_source_names() {
    use serde_json::{Value, json};
    let dir = scratch("legacy-software-names");
    let source = convert(TINY, &dir);

    let named = json!({"name":"software name","value":"Stated acquisition tool"});
    let custom_named = json!({"name":"An explicitly named toolkit"});
    let unrelated = json!({"accession":"MS:1000580","name":"not a software term"});
    let known = json!({"accession":"MS:1000615","name":"Non-canonical display label"});
    let new_known = json!({"accession":"MS:1004053","name":"Another advisory label"});
    let unknown = json!({"accession":"MS:1900123","name":"Future extension"});

    let scenarios = [
        ("repair-combined", json!([unrelated, named]), "4.2.18", Some("Stated acquisition tool")),
        ("repair-standalone", json!([custom_named]), "4.2.18", Some("An explicitly named toolkit")),
        ("known", json!([known, unknown]), "4.2.18", None),
        ("new-known", json!([new_known]), "4.2.18", None),
        ("future", json!([unknown]), "4.3.0", None),
    ];
    let software = |archive: &Path| {
        let index: Value = serde_json::from_slice(&member(archive, "mzpeak_index.json")).unwrap();
        index["metadata"]["software_list"].as_array().unwrap().iter()
            .find(|item| item["id"] == "pwiz").unwrap()["parameters"].clone()
    };
    let edit = |case: &str, parameters: &Value, release: &str| {
        let input = dir.join(format!("{case}.mzpeak"));
        with_index(&source, &input, |index| {
            let metadata = &mut index["metadata"];
            let tool = metadata["software_list"].as_array_mut().unwrap().iter_mut()
                .find(|item| item["id"] == "pwiz").unwrap();
            tool["parameters"] = parameters.clone();
            let cv = metadata["cv_list"].as_array_mut().unwrap().iter_mut()
                .find(|item| item["id"] == "MS").unwrap();
            cv["version"] = json!(release);
            cv["uri"] = json!(format!("https://raw.githubusercontent.com/HUPO-PSI/psi-ms-CV/v{release}/psi-ms.obo"));
        });
        input
    };
    for (case, parameters, release, fallback) in scenarios {
        let input = edit(case, &parameters, release);
        let output = dir.join(format!("{case}-rewritten.mzpeak"));
        let result = mzpc(&input, &output, &["--rt", "0-999999"]);
        ok(&result);
        let stored = software(&output);
        if let Some(name) = fallback {
            let stored = stored.as_array().unwrap();
            let input = parameters.as_array().unwrap();
            assert_eq!(&stored[..input.len()], input);
            assert_eq!(stored.len(), input.len() + 1);
            assert_eq!(stored.last().unwrap()["accession"], "MS:1000799");
            assert_eq!(stored.last().unwrap()["value"], name);
        } else {
            assert_eq!(stored, parameters);
        }
        if case == "future" {
            assert!(String::from_utf8_lossy(&result.stderr).contains("name ancestry not verified"));
        }
    }

    for (case, parameters, expected) in [
        ("multiple", json!([known, new_known]), "2 recognized PSI-MS software name terms"),
        ("missing", json!([]), "no recognized PSI-MS software name term"),
        ("unknown", json!([unknown]), "no recognized PSI-MS software name term"),
        ("unrelated", json!([unrelated]), "no recognized PSI-MS software name term"),
    ] {
        let input = edit(case, &parameters, "4.2.18");
        let output = dir.join(format!("{case}-rewritten.mzpeak"));
        let result = mzpc(&input, &output, &["--rt", "0-999999"]);
        assert!(!result.status.success(), "{case} unexpectedly succeeded");
        assert!(!output.exists());
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected), "{case}: {:?}", result);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn import_keeps_a_stated_custom_software_name_beside_unrelated_cv_params() {
    let dir = scratch("source-software-names");
    let input = dir.join("software.mzML");
    let mut xml = std::fs::read_to_string(TINY).unwrap();
    xml = xml[xml.find("<mzML").unwrap()..xml.rfind("</mzML>").unwrap() + "</mzML>".len()].to_owned();
    xml = xml.replace(
        r#"<cvParam cvRef="MS" accession="MS:1000615" name="ProteoWizard" value=""/>"#,
        r#"<cvParam cvRef="MS" accession="MS:1000580" name="not software" value=""/><userParam name="software name" value="Source tool"/>"#,
    );
    std::fs::write(&input, xml).unwrap();
    let output = dir.join("output.mzpeak");
    ok(&mzpc(&input, &output, &[]));
    let index: serde_json::Value = serde_json::from_slice(&member(&output, "mzpeak_index.json")).unwrap();
    let tool = index["metadata"]["software_list"].as_array().unwrap().iter()
        .find(|item| item["id"] == "pwiz").unwrap()["parameters"].as_array().unwrap();
    assert!(tool.iter().any(|p| p["accession"] == "MS:1000580"));
    let names: Vec<_> = tool.iter().filter(|p| p["accession"] == "MS:1000799").collect();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0]["value"], "Source tool");
    std::fs::remove_dir_all(dir).unwrap();
}
