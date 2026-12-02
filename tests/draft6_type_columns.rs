//! Draft 6, metadata-tables.md: "Writers MUST NOT write the same parameter to both the `parameters`
//! list and as a column". The full-corpus run of 0.19.0 found two cases the first port missed: a
//! spectrum type other than MS1/MSn (SRM, CNL, the generic "mass spectrum") repeated in the spectrum
//! `parameters`, and the observed wavelength range repeated in the wavelength spectrum `parameters`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use arrow::array::{Array, AsArray};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn tmp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("mzpc-typecol-{}-{name}", std::process::id()))
}

/// `src` with each `from` replaced by `to`, written next to the other temp files.
fn edited_fixture(src: &str, name: &str, from: &str, to: &str) -> PathBuf {
    let text = std::fs::read_to_string(Path::new(FIXTURES).join(src)).unwrap();
    assert!(text.contains(from), "{src} no longer holds {from:?}");
    let out = tmp(name);
    std::fs::write(&out, text.replace(from, to)).unwrap();
    out
}

fn convert(input: &Path, name: &str) -> PathBuf {
    let out = tmp(&format!("{name}.mzpeak"));
    let status = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(&out)
        .arg("--force")
        .status()
        .expect("failed to run mzpeak-convert");
    assert!(status.success(), "conversion of {} failed", input.display());
    out
}

/// Every accession in the `parameters` column of `member`, row by row.
fn parameter_accessions(archive: &Path, member: &str) -> Vec<Vec<String>> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let extracted = tmp(&format!("{}-{member}", archive.file_stem().unwrap().to_string_lossy()));
    std::io::copy(&mut zip.by_name(member).unwrap(), &mut File::create(&extracted).unwrap()).unwrap();
    let mut rows = Vec::new();
    for batch in ParquetRecordBatchReaderBuilder::try_new(File::open(&extracted).unwrap()).unwrap().build().unwrap() {
        let batch = batch.unwrap();
        let params = batch.column_by_name("parameters").expect("parameters column").as_list::<i64>();
        for row in 0..params.len() {
            let mut accs = Vec::new();
            if params.is_valid(row) {
                let items = params.value(row);
                let items = items.as_struct();
                let acc = arrow::compute::cast(items.column_by_name("accession").unwrap(), &arrow::datatypes::DataType::Utf8).unwrap();
                let acc = acc.as_string::<i32>();
                accs.extend((0..acc.len()).filter(|&i| acc.is_valid(i)).map(|i| acc.value(i).to_string()));
            }
            rows.push(accs);
        }
    }
    let _ = std::fs::remove_file(&extracted);
    rows
}

#[test]
fn an_srm_spectrum_type_is_not_repeated_in_parameters() {
    // tiny's MSn spectrum relabelled as an SRM spectrum (MS:1000583): the column holds the type.
    let input = edited_fixture(
        "tiny.pwiz.1.1.mzML",
        "srm.mzML",
        r#"accession="MS:1000580" name="MSn spectrum""#,
        r#"accession="MS:1000583" name="SRM spectrum""#,
    );
    let archive = convert(&input, "srm");
    let rows = parameter_accessions(&archive, "spectra_metadata.parquet");
    assert!(!rows.is_empty());
    for (row, accs) in rows.iter().enumerate() {
        assert!(!accs.iter().any(|a| a == "MS:1000583"), "row {row}: the SRM spectrum type is in parameters too: {accs:?}");
    }
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&archive);
}

#[test]
fn the_observed_wavelength_range_is_not_repeated_in_parameters() {
    // pda_uv's wavelength spectra gain the source-stated range terms, as Agilent DAD exports carry.
    let input = edited_fixture(
        "pda_uv.pwiz.mzML",
        "pda_range.mzML",
        r#"        <cvParam cvRef="MS" accession="MS:1000804" name="electromagnetic radiation spectrum" value=""/>"#,
        concat!(
            r#"        <cvParam cvRef="MS" accession="MS:1000804" name="electromagnetic radiation spectrum" value=""/>"#,
            "\n",
            r#"        <cvParam cvRef="MS" accession="MS:1000619" name="lowest observed wavelength" value="190" unitCvRef="UO" unitAccession="UO:0000018" unitName="nanometer"/>"#,
            "\n",
            r#"        <cvParam cvRef="MS" accession="MS:1000618" name="highest observed wavelength" value="400" unitCvRef="UO" unitAccession="UO:0000018" unitName="nanometer"/>"#,
        ),
    );
    let archive = convert(&input, "pda_range");
    let rows = parameter_accessions(&archive, "wavelength_spectra_metadata.parquet");
    assert!(!rows.is_empty(), "no wavelength spectra written");
    for (row, accs) in rows.iter().enumerate() {
        for term in ["MS:1000619", "MS:1000618", "MS:1000804"] {
            assert!(!accs.iter().any(|a| a == term), "row {row}: {term} is in parameters too: {accs:?}");
        }
    }
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&archive);
}
