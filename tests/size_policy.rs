//! The size policy of 2026-12-04 (owner decision; lossless, Parquet layout only): every table is
//! Parquet format 1.0 (DataPage V1); a chunk facet's pages are 1 MiB, a column that keeps a
//! dictionary 256 KiB; metadata index columns are delta-packed and metadata floats byte-stream
//! split, both without the dictionary; the Thermo trailer facet's `ordinal` is delta-packed; and the
//! mzML/imzML/Thermo lanes choose the intensity encoding per file on the encoding sample.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use bytes::Bytes;
use parquet::basic::Encoding;
use parquet::column::page::Page;
use parquet::file::metadata::ParquetMetaData;
use parquet::file::reader::{FileReader, SerializedFileReader};

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const RAW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW");

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-size-policy-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn convert(input: &Path, output: &Path, extra: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .args(["--force", "-q"])
        .args(extra)
        .output()
        .expect("failed to run mzpeak-convert");
    assert!(out.status.success(), "conversion failed: {}", String::from_utf8_lossy(&out.stderr));
}

fn members(archive: &Path) -> BTreeMap<String, Bytes> {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let name = entry.name().to_string();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        out.insert(name, Bytes::from(buf));
    }
    out
}

fn metadata(bytes: &Bytes) -> ParquetMetaData {
    SerializedFileReader::new(bytes.clone()).unwrap().metadata().clone()
}

/// The encodings each column of a facet declares, over all row groups.
fn encodings(md: &ParquetMetaData) -> BTreeMap<String, Vec<Encoding>> {
    let mut out: BTreeMap<String, Vec<Encoding>> = BTreeMap::new();
    for rg in md.row_groups() {
        for c in rg.columns() {
            let e = out.entry(c.column_path().string()).or_default();
            for x in c.encodings() {
                if !e.contains(&x) {
                    e.push(x);
                }
            }
        }
    }
    out
}

fn dictionary(e: &[Encoding]) -> bool {
    e.iter().any(|e| matches!(e, Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY))
}

/// The largest data page (uncompressed bytes) of each column of a facet.
fn largest_pages(bytes: &Bytes) -> BTreeMap<String, usize> {
    let reader = SerializedFileReader::new(bytes.clone()).unwrap();
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for g in 0..reader.num_row_groups() {
        let group = reader.get_row_group(g).unwrap();
        for c in 0..group.num_columns() {
            let column = group.metadata().column(c).column_path().string();
            let mut pages = group.get_column_page_reader(c).unwrap();
            while let Some(page) = pages.get_next_page().unwrap() {
                if let Page::DataPage { buf, .. } | Page::DataPageV2 { buf, .. } = page {
                    let largest = out.entry(column.clone()).or_default();
                    *largest = (*largest).max(buf.len());
                }
            }
        }
    }
    out
}

/// Every Parquet table is format 1.0; the metadata tables' integer index columns are delta-packed
/// and their float columns byte-stream split, none of them dictionary-encoded.
#[test]
fn tables_are_format_1_and_metadata_indices_delta_and_floats_byte_stream_split() {
    let dir = scratch("metadata");
    let out = dir.join("tiny.mzpeak");
    convert(Path::new(TINY), &out, &[]);
    let members = members(&out);
    let mut checked = 0;
    for (name, bytes) in &members {
        if !name.ends_with(".parquet") {
            continue;
        }
        let md = metadata(bytes);
        assert_eq!(md.file_metadata().version(), 1, "{name}: written as format {}", md.file_metadata().version());
        if !name.contains("_metadata") || md.num_row_groups() == 0 {
            continue;
        }
        let schema = md.file_metadata().schema_descr();
        for (path, enc) in encodings(&md) {
            let column = schema.columns().iter().find(|c| c.path().string() == path).unwrap();
            let integer = matches!(column.physical_type(), parquet::basic::Type::INT32 | parquet::basic::Type::INT64);
            let float = matches!(column.physical_type(), parquet::basic::Type::FLOAT | parquet::basic::Type::DOUBLE);
            if integer && column.name().ends_with("index") {
                assert!(enc.contains(&Encoding::DELTA_BINARY_PACKED) && !dictionary(&enc), "{name} {path}: {enc:?}");
                checked += 1;
            }
            if float {
                assert!(enc.contains(&Encoding::BYTE_STREAM_SPLIT) && !dictionary(&enc), "{name} {path}: {enc:?}");
                checked += 1;
            }
        }
    }
    assert!(checked >= 6, "too few metadata columns checked ({checked})");
    let _ = std::fs::remove_dir_all(dir);
}

/// A profile run whose intensities repeat a few values: the encoding sample measures the dictionary
/// smaller, the archive's intensity column is dictionary-encoded, the block records both arms, and
/// the dictionary column keeps the quarter page while byte-stream-split columns of the same chunk
/// facet are not held to it.
#[test]
fn repeated_intensities_take_the_dictionary_on_quarter_pages() {
    use mzdata::io::mzml::MzMLWriter;
    use mzdata::prelude::SpectrumWriter;
    use mzdata::params::Unit;
    use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
    use mzdata::spectrum::{MultiLayerSpectrum, SignalContinuity, SpectrumDescription};

    let dir = scratch("dictionary");
    let source = dir.join("repeated.mzML");
    let n = 120;
    let points = 6000;
    {
        let mut writer = MzMLWriter::new(File::create(&source).unwrap());
        writer.set_spectrum_count(n as u64);
        let mut state: u32 = 12345;
        for i in 0..n {
            let mut mz = DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float32);
            mz.unit = Unit::MZ;
            mz.extend_iter((0..points).map(|j| (200.0 + j as f64 * 0.125) as f32)).unwrap();
            let mut intensity = DataArray::from_name_and_type(&ArrayType::IntensityArray, BinaryDataArrayType::Float32);
            intensity.unit = Unit::DetectorCounts;
            let values: Vec<f32> = (0..points)
                .map(|_| {
                    state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (1 + (state >> 16) % 12) as f32 * 37.5
                })
                .collect();
            intensity.extend_iter(values.into_iter()).unwrap();
            let mut arrays = BinaryArrayMap::new();
            arrays.add(mz);
            arrays.add(intensity);
            let description = SpectrumDescription {
                index: i,
                id: format!("scan={}", i + 1),
                ms_level: 1,
                signal_continuity: SignalContinuity::Profile,
                ..Default::default()
            };
            let spectrum: MultiLayerSpectrum = MultiLayerSpectrum::new(description, Some(arrays), None, None);
            writer.write(&spectrum).unwrap();
        }
        writer.close().unwrap();
    }
    let out = dir.join("repeated.mzpeak");
    convert(&source, &out, &[]);
    let members = members(&out);
    let index: serde_json::Value = serde_json::from_slice(&members["mzpeak_index.json"]).unwrap();
    let block = &index["metadata"]["encoding_prescan"];
    assert_eq!(block["chosen"]["intensity"], "dictionary", "{block:#}");
    let measured = &block["measured_bytes"]["intensity"];
    assert!(measured["dictionary"].as_u64().unwrap() < measured["byte-stream split"].as_u64().unwrap(), "{block:#}");

    let facet = &members["spectra_data.parquet"];
    let md = metadata(facet);
    let enc = encodings(&md);
    let intensity = enc.keys().find(|c| c.ends_with("intensity.list.item")).expect("a chunked intensity column").clone();
    assert!(dictionary(&enc[&intensity]), "{intensity}: {:?}", enc[&intensity]);
    let quarter = parquet::file::properties::DEFAULT_PAGE_SIZE / 4;
    let pages = largest_pages(facet);
    for (column, e) in &enc {
        if dictionary(e) {
            // A page ends once a write batch takes it past the limit, so it may overshoot by one batch.
            assert!(pages[column] <= quarter + 32 * 1024, "{column}: a dictionary page of {} bytes", pages[column]);
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// The Thermo trailer facet's `ordinal` is delta-packed without the dictionary; `value_float` keeps
/// the dictionary, which measured smaller there.
#[test]
fn thermo_trailer_ordinal_is_delta_packed() {
    let dir = scratch("trailers");
    let out = dir.join("small.mzpeak");
    convert(Path::new(RAW), &out, &[]);
    let members = members(&out);
    let (name, bytes) = members
        .iter()
        .find(|(name, _)| name.ends_with("vendor_scan_trailers.parquet"))
        .expect("the Thermo run has a trailer facet");
    let md = metadata(bytes);
    assert_eq!(md.file_metadata().version(), 1, "{name}");
    let enc = encodings(&md);
    assert!(enc["ordinal"].contains(&Encoding::DELTA_BINARY_PACKED) && !dictionary(&enc["ordinal"]), "{:?}", enc["ordinal"]);
    assert!(dictionary(&enc["value_float"]), "{:?}", enc["value_float"]);
    if let Some((_, wide)) = members.iter().find(|(name, _)| name.ends_with("vendor_scan_trailers_wide.parquet")) {
        let enc = encodings(&metadata(wide));
        assert!(enc["ordinal"].contains(&Encoding::DELTA_BINARY_PACKED) && !dictionary(&enc["ordinal"]), "{:?}", enc["ordinal"]);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// The filter lane re-encodes at the converter's level (9 by default; through 0.19.x a fixed 5), so
/// a keep-everything rewrite of a current archive comes out at its source's size, and an explicit
/// `--zstd-level` wins (no longer an inert flag there).
#[test]
fn the_filter_lane_writes_at_the_converter_level_and_honours_zstd_level() {
    const SWATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/swath.api-sample-centroid.mzML.gz");
    let dir = scratch("filter-level");
    let src = dir.join("src.mzpeak");
    convert(Path::new(SWATH), &src, &[]);
    let keep_all = ["--rt", "0-1000000"];
    let default = dir.join("default.mzpeak");
    convert(&src, &default, &keep_all);
    let fast = dir.join("fast.mzpeak");
    let out = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(&src)
        .arg("-o")
        .arg(&fast)
        .args(["--force", "--zstd-level", "1"])
        .args(keep_all)
        .output()
        .expect("failed to run mzpeak-convert");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("--zstd-level") || !err.contains("inert"), "--zstd-level is honoured, not inert: {err}");
    let peaks = |a: &Path| members(a)["spectra_peaks.parquet"].len() as f64;
    let (s, d, f) = (peaks(&src), peaks(&default), peaks(&fast));
    assert!((d - s).abs() / s < 0.01, "a keep-everything rewrite at the default level: {d} B against the source's {s} B");
    assert!(f > d * 1.01, "--zstd-level 1 ({f} B) must be written at level 1, larger than the default ({d} B)");
    let _ = std::fs::remove_dir_all(dir);
}
