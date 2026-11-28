//! Draft 6 chromatogram conformance (`docs/schemas/chromatograms.md`), through the converter binary,
//! the archive's Parquet members, the vendored reader and the mzML export:
//!
//! * an SRM transition's Q3 window is the `chromatograms_metadata_products` facet, and comes back;
//! * a chromatogram precursor's `precursor_id` is a chromatogram id: an mzML `spectrumRef` is kept as
//!   a parameter and written back as the export's `spectrumRef`;
//! * a synthesized TIC / base-peak chromatogram never takes a source chromatogram's id;
//! * an intensity in counts per second is stored in a column the array index declares in counts per
//!   second (not the detector-counts `intensity`), and reads back in that unit.
//!
//! The sources are `tiny_centroid_only.mzML` edited the way the archive audit's fixtures are:
//! `chrom-transition` (the `sic` trace an SRM chromatogram whose precursor names `scan=19`) and
//! `chrom-duplicate` (the `sic` trace named `BPC`).

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use arrow::array::{Array, AsArray, Float64Array, StructArray, UInt64Array};
use arrow::datatypes::DataType;
use mzdata::params::Unit;
use mzdata::prelude::*;
use mzdata::spectrum::ArrayType;
use mzpeak_prototyping::MzPeakReader;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

const CENTROID_ONLY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny_centroid_only.mzML");

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mzpc-d6-chrom-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn mzpc(input: &Path, output: &Path) -> String {
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).arg(input).arg("-o").arg(output).arg("--force").output().unwrap();
    let log = String::from_utf8_lossy(&r.stderr).into_owned();
    assert!(r.status.success(), "exit {:?}; stderr:\n{log}", r.status.code());
    log
}

/// `tiny_centroid_only.mzML` with each `(from, to)` replaced once in its chromatogramList.
fn edited(dir: &Path, name: &str, edits: &[(&str, &str)]) -> PathBuf {
    let src = std::fs::read_to_string(CENTROID_ONLY).unwrap();
    let at = src.find("<chromatogramList").unwrap();
    let mut tail = src[at..].to_string();
    for (from, to) in edits {
        assert!(tail.contains(from), "{from:?} is not in the chromatogramList");
        tail = tail.replacen(from, to, 1);
    }
    let path = dir.join(name);
    std::fs::write(&path, format!("{}{tail}", &src[..at])).unwrap();
    path
}

const TRANSITION: &[(&str, &str)] = &[
    (
        r#"accession="MS:1000627" name="selected ion current chromatogram""#,
        r#"accession="MS:1001473" name="selected reaction monitoring chromatogram""#,
    ),
    ("<precursor>", r#"<precursor spectrumRef="scan=19">"#),
];

/// One member of the archive as record batches.
fn member(archive: &Path, name: &str, dir: &Path) -> Option<Vec<arrow::array::RecordBatch>> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut entry = zip.by_name(name).ok()?;
    let path = dir.join(format!("{}-{name}", archive.file_stem().unwrap().to_string_lossy()));
    std::io::copy(&mut entry, &mut File::create(&path).unwrap()).unwrap();
    let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&path).unwrap()).unwrap().build().unwrap();
    Some(reader.map(|b| b.unwrap()).collect())
}

/// Each `<chromatogram id="…">` of an mzML, in order.
fn mzml_chromatogram_ids(text: &str) -> Vec<String> {
    text.match_indices("<chromatogram ")
        .map(|(at, _)| {
            let tag = &text[at..at + text[at..].find('>').unwrap()];
            let from = tag.find(" id=\"").unwrap() + 5;
            tag[from..from + tag[from..].find('"').unwrap()].to_string()
        })
        .collect()
}

/// The SRM trace's Q3 window is the products facet — `source_index` the chromatogram, the target
/// 678.9 — reads back as the chromatogram's product, and the mzML export writes it as `<product>`.
/// Its precursor's `spectrumRef="scan=19"` names a spectrum: the precursors facet's `precursor_id`
/// and `precursor_index` are null (they name chromatograms), the chromatogram's parameter keeps the
/// reference, and the export writes it back as the precursor's `spectrumRef`.
#[test]
fn an_srm_transition_keeps_its_q3_window_and_its_precursor_spectrum() {
    let dir = scratch("transition");
    let source = edited(&dir, "chrom-transition.mzML", TRANSITION);
    let mut text = std::fs::read_to_string(&source).unwrap();
    let mut groups = String::new();
    for (id, value) in [("srm-q1", "456.69999999999999"), ("srm-q3", "678.89999999999998")] {
        let target = text.find(&format!("value=\"{value}\"")).unwrap();
        let start = text[..target].rfind("<cvParam ").unwrap();
        let end = target + text[target..].find("/>").unwrap() + 2;
        groups.push_str(&format!("<referenceableParamGroup id=\"{id}\">{}</referenceableParamGroup>", &text[start..end]));
        text.replace_range(start..end, &format!("<referenceableParamGroupRef ref=\"{id}\"/>"));
    }
    text = text.replace(r#"<referenceableParamGroupList count="2">"#, r#"<referenceableParamGroupList count="4">"#);
    text = text.replace("</referenceableParamGroupList>", &format!("{groups}</referenceableParamGroupList>"));
    std::fs::write(&source, text).unwrap();
    let archive = dir.join("chrom-transition.mzpeak");
    mzpc(&source, &archive);

    let mut reader = MzPeakReader::new(&archive).unwrap();
    let chroms: Vec<_> = (0..reader.len_chromatograms()).map(|i| reader.get_chromatogram(i).unwrap()).collect();
    let (sic_at, sic) = chroms.iter().enumerate().find(|(_, c)| c.id() == "sic").expect("the sic trace");

    let products = member(&archive, "chromatograms_metadata_products.parquet", &dir).expect("a products facet");
    assert_eq!(products.iter().map(|b| b.num_rows()).sum::<usize>(), 1);
    let b = &products[0];
    let u64s = |name: &str| b.column_by_name(name).unwrap().as_any().downcast_ref::<UInt64Array>().unwrap().iter().collect::<Vec<_>>();
    assert_eq!(u64s("source_index"), [Some(sic_at as u64)]);
    assert_eq!(u64s("product_index"), [Some(0)]);
    assert_eq!(u64s("precursor_index"), [None]);
    let window = b.column_by_name("isolation_window").unwrap().as_struct();
    let target = window
        .columns()
        .iter()
        .zip(window.fields())
        .find(|(_, f)| f.name().contains("target"))
        .map(|(c, _)| arrow::compute::cast(c, &DataType::Float64).unwrap().as_any().downcast_ref::<Float64Array>().unwrap().value(0))
        .expect("a target column");
    assert!(target == f64::from(678.9_f32), "{target}");

    let precursors = member(&archive, "chromatograms_metadata_precursors.parquet", &dir).unwrap();
    let p = &precursors[0];
    assert_eq!(p.num_rows(), 1);
    for column in ["precursor_id", "precursor_index"] {
        assert!(p.column_by_name(column).unwrap().is_null(0), "{column} names no chromatogram");
    }

    assert_eq!(sic.description().products.len(), 1, "the reader returns the product");
    assert!(sic.description().products[0].isolation_window.target == 678.9_f32);
    assert!(sic.precursor().unwrap().isolation_window.target == 456.7_f32);
    assert_eq!(sic.precursor().unwrap().precursor_id, None);
    assert!(sic.params().iter().any(|p| p.name == "mzML chromatogram precursor spectrum references" && p.value.to_string() == r#"["scan=19"]"#));

    let export = dir.join("export.mzML");
    mzpc(&archive, &export);
    let text = std::fs::read_to_string(&export).unwrap();
    let at = text.find(r#"id="sic""#).unwrap();
    let sic_xml = &text[at..at + text[at..].find("</chromatogram>").unwrap()];
    assert!(sic_xml.contains(r#"spectrumRef="scan=19""#), "{sic_xml}");
    let product = &sic_xml[sic_xml.find("<product>").expect("a <product>")..];
    assert!(product.contains(r#"accession="MS:1000827""#) && product.contains("678.9"), "{product}");
    assert!(!sic_xml.contains("mzML chromatogram precursor spectrum references"), "the parameter is not exported: {sic_xml}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A source whose selected-ion trace is named `BPC` gains a synthesized base-peak chromatogram of
/// another id, in the archive and in both mzML exports.
#[test]
fn synthesized_chromatograms_take_free_ids() {
    let dir = scratch("duplicate");
    let source = edited(&dir, "chrom-duplicate.mzML", &[(r#"id="sic""#, r#"id="BPC""#)]);
    let archive = dir.join("chrom-duplicate.mzpeak");
    mzpc(&source, &archive);
    let mut reader = MzPeakReader::new(&archive).unwrap();
    let chroms: Vec<_> = (0..reader.len_chromatograms()).map(|i| reader.get_chromatogram(i).unwrap()).collect();
    let ids: Vec<&str> = chroms.iter().map(|c| c.id()).collect();
    assert_eq!(ids, ["BPC 2", "tic", "BPC"], "the synthesized base-peak trace leads, under a free id");
    assert_eq!(chroms[0].chromatogram_type(), mzdata::spectrum::ChromatogramType::BasePeakChromatogram);
    assert_eq!(chroms[2].chromatogram_type(), mzdata::spectrum::ChromatogramType::SelectedIonCurrentChromatogram);

    for (route, input) in [("export", &archive), ("direct", &source)] {
        let out = dir.join(format!("{route}.mzML"));
        mzpc(input, &out);
        let ids = mzml_chromatogram_ids(&std::fs::read_to_string(&out).unwrap());
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "{route}: {ids:?}");
        assert!(ids.iter().any(|id| id == "BPC") && ids.iter().any(|id| id == "BPC 2"), "{route}: {ids:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The data facet's columns by name: `(array accession, unit, values by chromatogram index)`.
type Columns = BTreeMap<String, (String, String, BTreeMap<u64, Vec<f64>>)>;

fn data_columns(archive: &Path, dir: &Path) -> Columns {
    let mut out = Columns::new();
    for batch in member(archive, "chromatograms_data.parquet", dir).unwrap() {
        let point = batch.column_by_name("point").unwrap().as_any().downcast_ref::<StructArray>().unwrap();
        let index = point.column_by_name("chromatogram_index").unwrap().as_any().downcast_ref::<UInt64Array>().unwrap();
        for (field, column) in point.fields().iter().zip(point.columns()) {
            let (Some(accession), Some(unit)) = (field.metadata().get("array_accession"), field.metadata().get("unit")) else { continue };
            let values = arrow::compute::cast(column, &DataType::Float64).unwrap();
            let values = values.as_any().downcast_ref::<Float64Array>().unwrap();
            let entry = out.entry(field.name().clone()).or_insert_with(|| (accession.clone(), unit.clone(), BTreeMap::new()));
            for r in (0..values.len()).filter(|&r| values.is_valid(r)) {
                entry.2.entry(index.value(r)).or_default().push(values.value(r));
            }
        }
    }
    out
}

/// A TIC in counts per second (MS:1000814) is stored in an intensity column of its own that the
/// archive declares in counts per second, beside the detector-counts `intensity` the other traces
/// use, with no `intensity array unit` parameter; it reads back in counts per second, the export
/// states the unit, and the export converted back stores it in counts per second again.
#[test]
fn a_counts_per_second_intensity_keeps_its_indexed_unit() {
    let dir = scratch("cps");
    let source = edited(
        &dir,
        "cps.mzML",
        &[(r#"unitAccession="MS:1000131" unitName="number of counts""#, r#"unitAccession="MS:1000814" unitName="counts per second""#)],
    );
    let tic: Vec<f64> = (1..=15).rev().map(f64::from).collect();
    let check = |archive: &Path, hop: &str| {
        let mut reader = MzPeakReader::new(archive).unwrap();
        let chroms: Vec<_> = (0..reader.len_chromatograms()).map(|i| reader.get_chromatogram(i).unwrap()).collect();
        let at = chroms.iter().position(|c| c.id() == "tic").unwrap() as u64;
        let columns = data_columns(archive, &dir);
        // (column, unit) of each intensity column that holds a value of the tic.
        let holding: Vec<(&String, &String)> = columns
            .iter()
            .filter(|(_, (accession, _, values))| accession == "MS:1000515" && values.contains_key(&at))
            .map(|(name, (_, unit, _))| (name, unit))
            .collect();
        assert_eq!(holding.len(), 1, "{hop}: one intensity column holds the tic: {holding:?}");
        assert_eq!(holding[0].1, "MS:1000814", "{hop}: the column is declared in counts per second");
        assert_eq!(columns[holding[0].0].2[&at], tic, "{hop}: the stored values");
        let counts = columns.get("intensity").expect("the counts column stays");
        assert_eq!(counts.1, "MS:1000131");
        assert!(counts.2.keys().any(|&c| c != at), "{hop}: the sic stays in counts");

        let c = &chroms[at as usize];
        let a = c.arrays.get(&ArrayType::IntensityArray).unwrap();
        assert_eq!(a.unit, Unit::CountsPerSecond, "{hop}: read back in its unit");
        assert_eq!(a.to_f64().unwrap().to_vec(), tic, "{hop}");
        assert!(!c.params().iter().any(|p| p.name == "intensity array unit"), "{hop}: no parameter in the archive");
        let sic = chroms.iter().find(|c| c.id() == "sic").unwrap();
        assert_eq!(sic.arrays.get(&ArrayType::IntensityArray).unwrap().unit, Unit::DetectorCounts, "{hop}");
    };
    let archive = dir.join("cps.mzpeak");
    mzpc(&source, &archive);
    check(&archive, "mzML → archive");

    let export = dir.join("export.mzML");
    mzpc(&archive, &export);
    let text = std::fs::read_to_string(&export).unwrap();
    let at = text.find(r#"id="tic""#).unwrap();
    let tic_xml = &text[at..at + text[at..].find("</chromatogram>").unwrap()];
    assert!(tic_xml.contains("intensity array unit") && tic_xml.contains("MS:1000814"), "{tic_xml}");

    let again = dir.join("again.mzpeak");
    mzpc(&export, &again);
    check(&again, "archive → mzML → archive");
    let _ = std::fs::remove_dir_all(&dir);
}
