//! Draft 6 `precursor_activation_must`: a spectrum precursor's activation group holds MS:1000044
//! `dissociation method` or a child. A group that is there but states no method gets the root term,
//! never a specific method or an energy; a stated method, several, or the root itself are kept as
//! stated; an empty or null group gets the root as well (a Thermo TSQ SRM filter states no method);
//! chromatogram precursors are outside the rule. Checked
//! on `tiny.pwiz.1.1.mzML` with its activations rewritten, through the CLI: mzML → archive, archive →
//! mzML → archive, and archive → archive for an archive written before the rule was enforced.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayRef, AsArray, LargeListArray, RecordBatch, StructArray, UInt64Array, new_null_array},
    buffer::{NullBuffer, OffsetBuffer},
    datatypes::{DataType, Float32Type},
};
use mzpeak_prototyping::MzPeakReader;
use parquet::{
    arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
    file::properties::{EnabledStatistics, WriterProperties},
};
use sha2::{Digest, Sha512};

const ROOT: &str = "MS:1000044";
const CID: &str = "MS:1000133";
const ETD: &str = "MS:1000598";
const PRECURSORS: &str = "spectra_metadata_precursors.parquet";
const CHROMATOGRAM_PRECURSORS: &str = "chromatograms_metadata_precursors.parquet";

const CID_PARAM: &str = r#"<cvParam cvRef="MS" accession="MS:1000133" name="collision-induced dissociation" value=""/>"#;
const ETD_PARAM: &str = r#"<cvParam cvRef="MS" accession="MS:1000598" name="electron transfer dissociation" value=""/>"#;
const ROOT_PARAM: &str = r#"<cvParam cvRef="MS" accession="MS:1000044" name="dissociation method" value=""/>"#;
const ENERGY: &str = r#"<cvParam cvRef="MS" accession="MS:1000045" name="collision energy" value="35" unitCvRef="UO" unitAccession="UO:0000266" unitName="electronvolt"/>"#;
const UNRELATED: &str = r#"<userParam name="activation unstated"/>"#;

#[derive(Debug, Default)]
struct Row {
    null: bool,
    method: Option<String>,
    energy: Option<f32>,
    params: Vec<(Option<String>, Option<String>)>,
}

impl Row {
    /// The promoted method and every parameter's accession.
    fn accessions(&self) -> Vec<&str> {
        self.method.iter().map(String::as_str).chain(self.params.iter().filter_map(|(a, _)| a.as_deref())).collect()
    }
    fn roots(&self) -> usize {
        self.accessions().iter().filter(|a| **a == ROOT).count()
    }
    fn names(&self) -> Vec<&str> {
        self.params.iter().filter_map(|(_, n)| n.as_deref()).collect()
    }
}

fn text(a: &ArrayRef, i: usize) -> Option<String> {
    if a.is_null(i) {
        return None;
    }
    a.as_string_opt::<i32>().map(|s| s.value(i).to_owned()).or_else(|| a.as_string_opt::<i64>().map(|s| s.value(i).to_owned()))
}

fn activations(archive: &Path, facet: &str) -> Vec<Row> {
    let reader = MzPeakReader::new(archive).unwrap();
    let mut rows = Vec::new();
    for batch in reader.open_parquet(facet).unwrap().build().unwrap() {
        let batch = batch.unwrap();
        let activation = batch.column_by_name("activation").unwrap().as_struct();
        let params = activation.column_by_name("parameters").unwrap().as_list::<i64>();
        for i in 0..batch.num_rows() {
            let mut row = Row { null: activation.is_null(i), ..Default::default() };
            row.method = activation.column_by_name("dissociation_method").and_then(|c| text(c, i));
            row.energy = activation
                .column_by_name("collision_energy")
                .map(|c| c.as_primitive::<Float32Type>())
                .filter(|c| c.is_valid(i))
                .map(|c| c.value(i));
            if params.is_valid(i) {
                let entries = params.value(i);
                let entries = entries.as_struct();
                let (acc, name) = (entries.column_by_name("accession").unwrap(), entries.column_by_name("name").unwrap());
                row.params = (0..entries.len()).map(|j| (text(acc, j), text(name, j))).collect();
            }
            rows.push(row);
        }
    }
    rows
}

/// `tiny.pwiz.1.1.mzML` as a plain mzML with the spectrum's and the chromatogram's activation
/// contents replaced (the file has one of each, in that order).
fn fixture(spectrum: &str, chromatogram: &str) -> String {
    let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.pwiz.1.1.mzML")).unwrap();
    let text = &text[text.find("<mzML").unwrap()..text.rfind("</mzML>").unwrap() + "</mzML>".len()];
    let (mut out, mut rest) = (String::new(), text);
    for content in [spectrum, chromatogram] {
        let open = rest.find("<activation>").unwrap() + "<activation>".len();
        let close = open + rest[open..].find("</activation>").unwrap();
        out.push_str(&rest[..open]);
        out.push_str(content);
        rest = &rest[close..];
    }
    assert!(!rest.contains("<activation>"), "tiny has one spectrum and one chromatogram activation");
    out.push_str(rest);
    out
}

fn convert(from: &Path, to: &Path, options: &[&str]) {
    let result = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(from)
        .args(options)
        .arg("--force")
        .arg("-o")
        .arg(to)
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-activation-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn archive_of(dir: &Path, name: &str, spectrum: &str) -> PathBuf {
    let input = dir.join(format!("{name}.mzML"));
    let archive = dir.join(format!("{name}.mzpeak"));
    fs::write(&input, fixture(spectrum, UNRELATED)).unwrap();
    convert(&input, &archive, &[]);
    archive
}

/// The single spectrum precursor's activation, and the chromatogram precursors' (outside the rule).
fn spectrum_activation(archive: &Path) -> Row {
    for row in activations(archive, CHROMATOGRAM_PRECURSORS) {
        assert_eq!(row.roots(), 0, "a chromatogram precursor gains no term: {row:?}");
    }
    let mut rows = activations(archive, PRECURSORS);
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.pop().unwrap()
}

/// What each stated activation becomes: the number of root terms, the methods, the energy and the
/// other parameters' names.
const CASES: [(&str, &str, usize, &[&str], Option<f32>, &[&str]); 7] = [
    ("empty", "", 1, &[ROOT], None, &[]),
    ("unrelated", UNRELATED, 1, &[ROOT], None, &["activation unstated"]),
    ("energy-only", ENERGY, 1, &[ROOT], Some(35.0), &[]),
    ("cid", concat!(r#"<cvParam cvRef="MS" accession="MS:1000133" name="collision-induced dissociation" value=""/>"#, r#"<cvParam cvRef="MS" accession="MS:1000045" name="collision energy" value="35" unitCvRef="UO" unitAccession="UO:0000266" unitName="electronvolt"/>"#), 0, &[CID], Some(35.0), &[]),
    ("cid-unrelated", concat!(r#"<cvParam cvRef="MS" accession="MS:1000133" name="collision-induced dissociation" value=""/>"#, r#"<userParam name="activation unstated"/>"#), 0, &[CID], None, &["activation unstated"]),
    ("cid-etd", concat!(r#"<cvParam cvRef="MS" accession="MS:1000133" name="collision-induced dissociation" value=""/>"#, r#"<cvParam cvRef="MS" accession="MS:1000598" name="electron transfer dissociation" value=""/>"#), 0, &[CID, ETD], None, &[]),
    ("root-stated", concat!(r#"<cvParam cvRef="MS" accession="MS:1000044" name="dissociation method" value=""/>"#, r#"<userParam name="activation unstated"/>"#), 1, &[ROOT], None, &["activation unstated"]),
];

fn check(case: &str, row: &Row, roots: usize, methods: &[&str], energy: Option<f32>, names: &[&str]) {
    assert!(!row.null, "{case}: {row:?}");
    assert_eq!(row.roots(), roots, "{case}: {row:?}");
    for m in methods {
        assert!(row.accessions().contains(m), "{case}: {m} missing: {row:?}");
    }
    if roots > 0 {
        assert!(row.method.as_deref().is_none_or(|m| m == ROOT), "{case}: no specific method invented: {row:?}");
    }
    assert_eq!(row.energy, energy, "{case}: {row:?}");
    for n in names {
        assert!(row.names().contains(n), "{case}: {n} lost: {row:?}");
    }
}

#[test]
fn spectrum_activation_states_a_dissociation_method_from_mzml_and_through_export() {
    // The constants above spell the parameters out; keep them the ones the cases use.
    assert!(CASES[3].1.starts_with(CID_PARAM) && CASES[5].1.ends_with(ETD_PARAM) && CASES[6].1.starts_with(ROOT_PARAM));
    let dir = scratch("mzml");
    for (case, spectrum, roots, methods, energy, names) in CASES {
        let archive = archive_of(&dir, case, spectrum);
        check(case, &spectrum_activation(&archive), roots, methods, energy, names);

        // The decoded spectrum states the root as a method; an mzML export writes it, and its
        // re-import neither loses nor repeats it. Rewriting the archive keeps it as it is.
        let exported = dir.join(format!("{case}.export.mzML"));
        convert(&archive, &exported, &["--to", "mzml"]);
        let mzml = fs::read_to_string(&exported).unwrap();
        assert_eq!(mzml.contains(&format!("accession=\"{ROOT}\"")), roots > 0, "{case}");
        let reimported = dir.join(format!("{case}.reimport.mzpeak"));
        convert(&exported, &reimported, &[]);
        check(case, &spectrum_activation(&reimported), roots, methods, energy, names);
        let rewritten = dir.join(format!("{case}.rewrite.mzpeak"));
        convert(&archive, &rewritten, &[]);
        check(case, &spectrum_activation(&rewritten), roots, methods, energy, names);
    }
    fs::remove_dir_all(dir).unwrap();
}

/// `parameters` without the root term: the precursor facet an archive written before the rule was
/// enforced has.
fn strip_root(a: &StructArray) -> StructArray {
    let at = a.fields().iter().position(|f| f.name() == "parameters").unwrap();
    let list = a.column(at).as_list::<i64>();
    let values = list.values().as_struct();
    let accessions = values.column_by_name("accession").unwrap();
    let (mut picks, mut offsets) = (Vec::new(), vec![0i64]);
    for row in 0..list.len() {
        let o = list.value_offsets();
        picks.extend((o[row] as usize..o[row + 1] as usize).filter(|&j| text(accessions, j).as_deref() != Some(ROOT)).map(|j| j as u64));
        offsets.push(picks.len() as i64);
    }
    let values = arrow::compute::take(values, &UInt64Array::from(picks), None).unwrap();
    let DataType::LargeList(field) = list.data_type() else { panic!("parameters is a large list") };
    let mut columns = a.columns().to_vec();
    columns[at] = Arc::new(LargeListArray::new(field.clone(), OffsetBuffer::new(offsets.into()), values, list.nulls().cloned()));
    StructArray::new(a.fields().clone(), columns, a.nulls().cloned())
}

/// A null activation group (the struct and every member null): valid, and stating nothing.
fn null_group(a: &StructArray) -> StructArray {
    let columns = a.fields().iter().map(|f| new_null_array(f.data_type(), a.len())).collect();
    StructArray::new(a.fields().clone(), columns, Some(NullBuffer::new_null(a.len())))
}

/// `archive` with its spectrum precursor facet's activation column mapped by `f`, written to
/// `target`, the index's checksum of the facet updated.
fn legacy(archive: &Path, target: &Path, f: fn(&StructArray) -> StructArray) {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let mut facet = Vec::new();
    zip.by_name(PRECURSORS).unwrap().read_to_end(&mut facet).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(facet)).unwrap();
    let props = WriterProperties::builder()
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_key_value_metadata(builder.metadata().file_metadata().key_value_metadata().cloned())
        .build();
    let mut writer = ArrowWriter::try_new(Vec::new(), builder.schema().clone(), Some(props)).unwrap();
    for batch in builder.build().unwrap() {
        let batch = batch.unwrap();
        let i = batch.schema().index_of("activation").unwrap();
        let mut columns = batch.columns().to_vec();
        columns[i] = Arc::new(f(columns[i].as_struct()));
        writer.write(&RecordBatch::try_new(batch.schema(), columns).unwrap()).unwrap();
    }
    let facet = writer.into_inner().unwrap();

    let mut out = zip::ZipWriter::new(fs::File::create(target).unwrap());
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        if entry.name() == PRECURSORS {
            data = facet.clone();
        } else if entry.name() == "mzpeak_index.json" {
            let mut index: serde_json::Value = serde_json::from_slice(&data).unwrap();
            for file in index["files"].as_array_mut().unwrap() {
                if file["name"] == PRECURSORS && file.get("checksum").is_some() {
                    file["checksum"] = hex::encode(Sha512::digest(&facet)).into();
                }
            }
            data = serde_json::to_vec(&index).unwrap();
        }
        out.start_file(entry.name(), zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored))
            .unwrap();
        out.write_all(&data).unwrap();
    }
    out.finish().unwrap();
}

#[test]
fn archive_rewrite_classifies_a_legacy_activation_and_gives_a_null_group_the_root() {
    let dir = scratch("legacy");
    for (case, spectrum, roots, methods, energy, names) in CASES {
        let modern = archive_of(&dir, case, spectrum);
        let old = dir.join(format!("{case}.legacy.mzpeak"));
        legacy(&modern, &old, strip_root);
        let before = spectrum_activation(&old);
        assert_eq!(before.roots(), 0, "{case}: the legacy archive states no root: {before:?}");
        let rewritten = dir.join(format!("{case}.legacy-rewrite.mzpeak"));
        convert(&old, &rewritten, &[]);
        check(case, &spectrum_activation(&rewritten), roots, methods, energy, names);
    }

    // An archive whose precursor has a null activation group gains the root on rewrite: Draft 6
    // requires a dissociation method on every spectrum precursor, and the root is the honest one.
    let modern = archive_of(&dir, "null", UNRELATED);
    let old = dir.join("null.legacy.mzpeak");
    legacy(&modern, &old, null_group);
    let rewritten = dir.join("null.legacy-rewrite.mzpeak");
    convert(&old, &rewritten, &[]);
    let row = spectrum_activation(&rewritten);
    assert!(row.roots() == 1 && row.method.as_deref().is_none_or(|m| m == ROOT) && row.energy.is_none(), "{row:?}");
    let exported = dir.join("null.export.mzML");
    convert(&rewritten, &exported, &["--to", "mzml"]);
    assert!(fs::read_to_string(&exported).unwrap().contains(&format!("accession=\"{ROOT}\"")));
    fs::remove_dir_all(dir).unwrap();
}
