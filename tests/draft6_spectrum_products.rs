//! Draft 6 spectrum products (`docs/schemas/spectra.md`, `spectra_metadata_products.parquet`): a
//! spectrum's SRM/MRM Q3 windows, which mzdata's mzML reader parses and drops, end to end —
//! source mzML → archive → vendored reader → subset archive → exported mzML (and the direct
//! mzML → mzML export) — with every id, window value, `product_index`, index offset and the file
//! checksum checked. Third-party extension columns are retained by archive rewrites.
//!
//! The source is `tiny_centroid_only.mzML` with product lists put into spectra 0 (one window) and 2
//! (three: offsets, target only, offsets), and spectra 1 and 2 made MS2 so `--ms-level 2` keeps 1 and
//! 2 as 0 and 1.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, LargeStringArray, RecordBatch, StructArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Float32Type, Schema};
use mzdata::prelude::*;
use mzpeak_prototyping::MzPeakReader;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

const CENTROID_ONLY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny_centroid_only.mzML");
const PRODUCTS: &str = "spectra_metadata_products.parquet";

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mzpc-d6-spectrum-products-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn mzpc(input: &Path, output: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).arg(input).arg("-o").arg(output).arg("--force").args(extra).output().unwrap()
}

fn ok(r: &Output) -> String {
    let log = String::from_utf8_lossy(&r.stderr).into_owned();
    assert!(r.status.success(), "exit {:?}; stderr:\n{log}", r.status.code());
    log
}

/// `(target, Some((lower, upper)))` as the source states them.
type W = (&'static str, Option<(&'static str, &'static str)>);

const SPECTRUM_0: &[W] = &[("301.15", Some(("0.35", "0.35")))];
const SPECTRUM_2: &[W] = &[("445.12", Some(("0.5", "0.75"))), ("512.3", None), ("1022.4567", Some(("1.25", "0.125")))];

fn product_list(windows: &[W]) -> String {
    let p = |acc: &str, name: &str, v: &str| {
        format!(r#"<cvParam cvRef="MS" accession="{acc}" name="{name}" value="{v}" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>"#)
    };
    let mut s = format!("<productList count=\"{}\">", windows.len());
    for (t, o) in windows {
        s.push_str("<product><isolationWindow>");
        s.push_str(&p("MS:1000827", "isolation window target m/z", t));
        if let Some((l, u)) = o {
            s.push_str(&p("MS:1000828", "isolation window lower offset", l));
            s.push_str(&p("MS:1000829", "isolation window upper offset", u));
        }
        s.push_str("</isolationWindow></product>");
    }
    s.push_str("</productList>\n          ");
    s
}

/// The source mzML: products on spectra 0 and 2, spectra 1 and 2 at MS level 2.
fn source(dir: &Path) -> PathBuf {
    let src = std::fs::read_to_string(CENTROID_ONLY).unwrap();
    let mut parts: Vec<String> = Vec::new();
    let mut rest = src.as_str();
    for k in 0..3 {
        let at = rest.find("<spectrum ").unwrap();
        let end = rest.find("</spectrum>").unwrap() + "</spectrum>".len();
        parts.push(rest[..at].to_string());
        let mut s = rest[at..end].to_string();
        if k > 0 {
            s = s
                .replacen(r#"name="ms level" value="1""#, r#"name="ms level" value="2""#, 1)
                .replacen(r#"accession="MS:1000579" name="MS1 spectrum""#, r#"accession="MS:1000580" name="MSn spectrum""#, 1);
        }
        let list = match k { 0 => Some(SPECTRUM_0), 2 => Some(SPECTRUM_2), _ => None };
        if let Some(w) = list {
            let b = s.find("<binaryDataArrayList").unwrap();
            s.insert_str(b, &product_list(w));
        }
        parts.push(s);
        rest = &rest[end..];
    }
    parts.push(rest.to_string());
    let text = parts.concat();
    // The fixture's mzML index (if any) is stale after the edit; the plain document is the source.
    let text = match (text.find("<mzML"), text.find("</mzML>")) {
        (Some(a), Some(b)) if text.contains("<indexedmzML") => format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{}</mzML>\n", &text[a..b]),
        _ => text,
    };
    let path = dir.join("products.mzML");
    std::fs::write(&path, text).unwrap();
    path
}

fn member(archive: &Path, name: &str) -> Option<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut entry = zip.by_name(name).ok()?;
    let mut v = Vec::new();
    entry.read_to_end(&mut v).unwrap();
    Some(v)
}

fn table(archive: &Path, name: &str) -> Option<RecordBatch> {
    let b = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(member(archive, name)?)).unwrap();
    let schema = b.schema().clone();
    let batches: Vec<_> = b.build().unwrap().map(Result::unwrap).collect();
    Some(arrow::compute::concat_batches(&schema, &batches).unwrap())
}

fn u64s(t: &RecordBatch, name: &str) -> Vec<Option<u64>> {
    let c = arrow::compute::cast(t.column_by_name(name).unwrap(), &DataType::UInt64).unwrap();
    c.as_primitive::<arrow::datatypes::UInt64Type>().iter().collect()
}

fn f32s(t: &RecordBatch, child: &str) -> Vec<Option<f32>> {
    let w = t.column_by_name("isolation_window").unwrap().as_struct();
    w.column_by_name(child).unwrap().as_primitive::<Float32Type>().iter().collect()
}

/// The archive's products as `(source_index, product_index, precursor_index, target, lower, upper)`.
type Row = (u64, u64, Option<u64>, Option<f32>, Option<f32>, Option<f32>);
fn rows(archive: &Path) -> Vec<Row> {
    let t = table(archive, PRODUCTS).unwrap_or_else(|| panic!("{PRODUCTS} missing from {}", archive.display()));
    let (s, k, p) = (u64s(&t, "source_index"), u64s(&t, "product_index"), u64s(&t, "precursor_index"));
    let (a, l, u) = (f32s(&t, "isolation_window_target"), f32s(&t, "isolation_window_lower_offset"), f32s(&t, "isolation_window_upper_offset"));
    (0..t.num_rows()).map(|r| (s[r].unwrap(), k[r].unwrap(), p[r], a[r], l[r], u[r])).collect()
}

fn expect(windows: &[W], source: u64, first: u64) -> Vec<Row> {
    let f = |v: &str| Some(v.parse::<f32>().unwrap());
    windows
        .iter()
        .enumerate()
        .map(|(i, (t, o))| (source, first + i as u64, None, f(t), o.and_then(|o| f(o.0)), o.and_then(|o| f(o.1))))
        .collect()
}

/// Each spectrum of an mzML: `(id, its <productList> windows as text)`.
fn mzml_products(text: &str) -> Vec<(String, Vec<(String, Option<(String, String)>)>)> {
    let attr = |tag: &str, key: &str| -> Option<String> {
        let at = tag.find(&format!(" {key}=\""))? + key.len() + 3;
        Some(tag[at..at + tag[at..].find('"').unwrap()].to_string())
    };
    let mut out = Vec::new();
    for (at, _) in text.match_indices("<spectrum ") {
        let el = &text[at..at + text[at..].find("</spectrum>").unwrap()];
        let id = attr(&el[..el.find('>').unwrap()], "id").unwrap();
        let mut windows = Vec::new();
        if let Some(pl) = el.find("<productList") {
            let pl = &el[pl..el.find("</productList>").unwrap()];
            assert!(el.find("<productList").unwrap() < el.find("<binaryDataArrayList").unwrap_or(usize::MAX), "{id}: productList after the arrays");
            let count: usize = attr(pl, "count").unwrap().parse().unwrap();
            for product in pl.split("<product>").skip(1) {
                let v = |acc: &str| {
                    product.find(&format!("accession=\"{acc}\"")).map(|i| {
                        let tag = &product[i..i + product[i..].find("/>").unwrap()];
                        attr(&format!(" {tag}"), "value").unwrap()
                    })
                };
                let offsets = match (v("MS:1000828"), v("MS:1000829")) {
                    (Some(l), Some(u)) => Some((l, u)),
                    (None, None) => None,
                    other => panic!("{id}: {other:?}"),
                };
                windows.push((v("MS:1000827").unwrap(), offsets));
            }
            assert_eq!(windows.len(), count, "{id}: productList count");
        }
        out.push((id, windows));
    }
    out
}

fn stated(windows: &[W]) -> Vec<(String, Option<(String, String)>)> {
    windows.iter().map(|(t, o)| (t.to_string(), o.map(|(l, u)| (l.to_string(), u.to_string())))).collect()
}

/// Every `<offset>` points at its element, one per element, and `<fileChecksum>` is the SHA-1 of
/// the file up to and including its start tag.
fn assert_index_and_checksum(what: &str, mzml: &str) {
    let mut indexed = 0;
    for (at, open) in mzml.match_indices("<offset idRef=\"") {
        let rest = &mzml[at + open.len()..];
        let (id, rest) = rest.split_once("\">").unwrap();
        let offset: usize = rest[..rest.find('<').unwrap()].parse().unwrap();
        let element = &mzml[offset..];
        assert!(element.starts_with("<spectrum ") || element.starts_with("<chromatogram "), "{what}: {id} at {offset}: {:?}", &element[..20]);
        assert!(element[..element.find('>').unwrap()].contains(&format!("id=\"{id}\"")), "{what}: {id} at {offset}");
        indexed += 1;
    }
    assert_eq!(indexed, mzml.matches("<spectrum ").count() + mzml.matches("<chromatogram ").count(), "{what}: an offset per element");
    let list: usize = mzml.split_once("<indexListOffset>").unwrap().1.split_once('<').unwrap().0.parse().unwrap();
    assert!(mzml[list..].starts_with("<indexList "), "{what}");
    let checked = mzml.find("<fileChecksum>").unwrap() + "<fileChecksum>".len();
    let sha1: String = <sha1::Sha1 as sha1::Digest>::digest(&mzml.as_bytes()[..checked]).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(&mzml[checked..checked + 40], sha1, "{what}: fileChecksum");
}

const IDS: [&str; 3] = ["scan=19", "scan=21", "sample=1 period=1 cycle=22 experiment=1"];

#[test]
fn spectrum_products_survive_archive_subset_and_mzml_exports() {
    let dir = scratch("e2e");
    let src = source(&dir);

    // mzML → archive: one row per window, product_index 0.., precursor_index null.
    let archive = dir.join("full.mzpeak");
    ok(&mzpc(&src, &archive, &[]));
    let full = [expect(SPECTRUM_0, 0, 0), expect(SPECTRUM_2, 2, 1)].concat();
    assert_eq!(rows(&archive), full);
    let index: serde_json::Value = serde_json::from_slice(&member(&archive, "mzpeak_index.json").unwrap()).unwrap();
    let entry = index["files"].as_array().unwrap().iter().find(|f| f["name"] == PRODUCTS).expect("listed in files[]");
    assert_eq!((entry["entity_type"].as_str(), entry["data_kind"].as_str()), (Some("spectrum"), Some("products")), "{entry}");

    // The vendored reader: the same rows, the spectra the same ids.
    let mut reader = MzPeakReader::new(&archive).unwrap();
    let read = reader.spectrum_products().unwrap();
    assert!(read.uninterpreted.is_empty(), "{:?}", read.uninterpreted);
    let got: Vec<Row> = read
        .rows
        .iter()
        .map(|r| (r.source_index, r.product_index.unwrap(), r.precursor_index, r.target.map(|v| v as f32), r.lower_offset.map(|v| v as f32), r.upper_offset.map(|v| v as f32)))
        .collect();
    assert_eq!(got, full);
    let ids: Vec<String> = reader.get_index().iter().map(|(id, _)| id.to_string()).collect();
    assert_eq!(ids, IDS);

    // archive → mzML, and the direct mzML → mzML: each spectrum's product list as the source states it.
    let want = vec![
        (IDS[0].to_string(), stated(SPECTRUM_0)),
        (IDS[1].to_string(), Vec::new()),
        (IDS[2].to_string(), stated(SPECTRUM_2)),
    ];
    for (what, from) in [("archive export", &archive), ("direct export", &src)] {
        let out = dir.join(format!("{}.mzML", what.replace(' ', "-")));
        ok(&mzpc(from, &out, &["--to", "mzml"]));
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(mzml_products(&text), want, "{what}");
        assert_index_and_checksum(what, &text);
        // The export converts back to the same rows.
        let again = dir.join(format!("{}.mzpeak", what.replace(' ', "-")));
        ok(&mzpc(&out, &again, &[]));
        assert_eq!(rows(&again), full, "{what} → archive");
    }

    // Subset: `--ms-level 2` keeps spectra 1 and 2 as 0 and 1; spectrum 2's three windows become
    // spectrum 1's, numbered 0..3; spectrum 0's is gone with it.
    let subset = dir.join("subset.mzpeak");
    ok(&mzpc(&archive, &subset, &["--ms-level", "2"]));
    assert_eq!(rows(&subset), expect(SPECTRUM_2, 1, 0));
    let mut sub = MzPeakReader::new(&subset).unwrap();
    let ids: Vec<String> = sub.get_index().iter().map(|(id, _)| id.to_string()).collect();
    assert_eq!(ids, IDS[1..]);
    let out = dir.join("subset.mzML");
    ok(&mzpc(&subset, &out, &["--to", "mzml"]));
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(mzml_products(&text), want[1..].to_vec());
    assert_index_and_checksum("subset export", &text);
    // The filtered archive → mzML lane on the full archive states the same.
    let out = dir.join("filtered.mzML");
    ok(&mzpc(&archive, &out, &["--ms-level", "2"]));
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(mzml_products(&text), want[1..].to_vec());
    assert_index_and_checksum("filtered export", &text);

    // A run without products writes no products member, and the archive is otherwise the one it was.
    let plain = dir.join("plain.mzpeak");
    ok(&mzpc(Path::new(CENTROID_ONLY), &plain, &[]));
    assert!(member(&plain, PRODUCTS).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `archive` with the products member replaced by `table`, as `dst`.
fn with_products(archive: &Path, dst: &Path, table: &RecordBatch) {
    let mut bytes = Vec::new();
    let mut w = parquet::arrow::ArrowWriter::try_new(&mut bytes, table.schema(), None).unwrap();
    w.write(table).unwrap();
    w.close().unwrap();
    let mut zin = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut zout = zip::ZipWriter::new(File::create(dst).unwrap());
    for i in 0..zin.len() {
        let entry = zin.by_index(i).unwrap();
        if entry.name() == PRODUCTS {
            zout.start_file(PRODUCTS, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            zout.write_all(&bytes).unwrap();
        } else {
            zout.raw_copy_file(entry).unwrap();
        }
    }
    zout.finish().unwrap();
}

/// Third-party rows: a `precursor_index` naming a spectrum and a column this build does not know.
/// A subset rewrite keeps both, the reference and `source_index` renumbered with the spectra, the
/// product_index renumbered over the kept rows. mzML uses a reversible precursor reference.
#[test]
fn third_party_rows_are_kept_by_a_rewrite_and_projected_by_an_mzml_export() {
    let dir = scratch("third-party");
    let src = source(&dir);
    let archive = dir.join("full.mzpeak");
    ok(&mzpc(&src, &archive, &[]));
    let t = table(&archive, PRODUCTS).unwrap();
    let n = t.num_rows();
    let schema = t.schema();
    let mut cols: Vec<ArrayRef> = t.columns().to_vec();
    // Spectrum 2's windows name spectrum 1 as their precursor.
    let parent: UInt64Array = u64s(&t, "source_index").iter().map(|s| (*s == Some(2)).then_some(1)).collect();
    cols[schema.index_of("precursor_index").unwrap()] = Arc::new(parent);
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    fields.push(Arc::new(Field::new("transition_name", DataType::LargeUtf8, true)));
    cols.push(Arc::new(LargeStringArray::from((0..n).map(|i| Some(format!("t{i}"))).collect::<Vec<_>>())));
    let edited_table = RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).unwrap();
    let edited = dir.join("third-party.mzpeak");
    with_products(&archive, &edited, &edited_table);

    let subset = dir.join("subset.mzpeak");
    ok(&mzpc(&edited, &subset, &["--ms-level", "2"]));
    let out = table(&subset, PRODUCTS).unwrap();
    assert_eq!(u64s(&out, "source_index"), [Some(1); 3]);
    assert_eq!(u64s(&out, "product_index"), [Some(0), Some(1), Some(2)]);
    assert_eq!(u64s(&out, "precursor_index"), [Some(0); 3], "the parent, spectrum 1, is spectrum 0 now");
    let names: Vec<_> = out.column_by_name("transition_name").unwrap().as_string::<i64>().iter().map(|s| s.unwrap().to_string()).collect();
    assert_eq!(names, ["t1", "t2", "t3"]);
    let w = out.column_by_name("isolation_window").unwrap().as_any().downcast_ref::<StructArray>().unwrap().clone();
    assert_eq!(w.len(), 3);

    for (i, from) in [&edited, &subset].into_iter().enumerate() {
        let xml = dir.join(format!("export-{i}.mzML"));
        ok(&mzpc(from, &xml, &["--to", "mzml"]));
        let text = std::fs::read_to_string(&xml).unwrap();
        assert!(text.contains("mzPeak product metadata") && text.contains(IDS[1]));
        assert!(!text.contains("transition_name"));
        assert_index_and_checksum("third-party export", &text);
        let restored = dir.join(format!("restored-{i}.mzpeak"));
        ok(&mzpc(&xml, &restored, &[]));
        assert_eq!(rows(&restored), rows(from));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sparse product windows and literal parameters survive both mzML lanes and archive rewrite.
#[test]
fn sparse_windows_and_literal_parameters_survive_the_cli() {
    let dir = scratch("sparse");
    let src = source(&dir);
    let text = std::fs::read_to_string(&src).unwrap();
    let text = text
        .replacen(r#"<productList count="1">"#, r#"<productList count="3">"#, 1)
        .replacen(r#"<cvParam cvRef="MS" accession="MS:1000829" name="isolation window upper offset" value="0.35" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>"#, "", 1)
        .replacen("</isolationWindow>", r#"<cvParam cvRef="CHMO" accession="CHMO:0000470" name="mass spectrometry" value="label &amp; 1"/><userParam name="Q3 note" value="013 &amp; 1"/></isolationWindow>"#, 1)
        .replacen("</productList>", "<product/><product><isolationWindow/></product></productList>", 1);
    let (start, _) = text.split_once("<cvList").unwrap();
    let cv_list = &text[start.len()..];
    let end = cv_list.find('>').unwrap();
    let count_at = cv_list.find(r#"count=""#).unwrap() + 7;
    let count_end = cv_list[count_at..end].find('"').unwrap() + count_at;
    let count: usize = cv_list[count_at..count_end].parse().unwrap();
    let text = text.replacen(&format!("count=\"{count}\""), &format!("count=\"{}\"", count + 1), 1)
        .replacen("</cvList>", r#"<cv id="CHMO" fullName="Chemical Methods Ontology" version="2026-05-28" URI="https://purl.obolibrary.org/obo/chmo/releases/2026-05-28/chmo.owl"/></cvList>"#, 1);
    std::fs::write(&src, text).unwrap();
    let archive = dir.join("archive.mzpeak");
    ok(&mzpc(&src, &archive, &[]));
    let sparse = |path: &Path| MzPeakReader::new(path).unwrap().spectrum_products().unwrap().rows;
    let expected = sparse(&archive);
    assert_eq!((expected[0].lower_offset, expected[0].upper_offset), (Some(0.35f32 as f64), None));
    assert_eq!(expected[0].window_parameters[0].accession.as_deref(), Some("CHMO:0000470"));
    assert_eq!(expected[0].window_parameters[0].value, "label & 1");
    assert_eq!(expected[0].window_parameters[1].name, "Q3 note");
    assert_eq!(expected[0].window_parameters[1].value, "013 & 1");
    assert!(!expected[1].window_present && expected[2].window_present);
    assert_eq!(expected[2].target, None);

    for (i, from) in [&src, &archive].into_iter().enumerate() {
        let output = dir.join(format!("export-{i}.mzML"));
        ok(&mzpc(from, &output, &["--to", "mzml"]));
        let reimport = dir.join(format!("reimport-{i}.mzpeak"));
        ok(&mzpc(&output, &reimport, &[]));
        assert_eq!(sparse(&reimport), expected);
    }
    let rewrite = dir.join("rewrite.mzpeak");
    ok(&mzpc(&archive, &rewrite, &["--ms-level", "1,2"]));
    assert_eq!(sparse(&rewrite), expected);
    let _ = std::fs::remove_dir_all(&dir);
}
