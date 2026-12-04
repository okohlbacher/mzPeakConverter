//! `spectra_data`'s schema is sampled from the spectra the writer routes to it (BACKLOG, after the
//! wave-5 merge; the data-facet twin of the 0.17.0 peak-facet fix).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use bytes::Bytes;
use parquet::file::metadata::ParquetMetaData;
use parquet::file::reader::{FileReader, SerializedFileReader};

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-data-schema-{}-{test}", std::process::id()));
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

/// `spectra_data`'s schema comes from the spectra the writer routes to it (profile and unknown
/// continuity), not from centroid spectra, which go to `spectra_peaks` alone: a centroid spectrum's
/// 64-bit intensity and its charge array do not type or add data-facet columns (the data-facet twin
/// of the 0.17.0 peak-facet rule).
#[test]
fn centroid_spectra_do_not_type_the_data_facet() {
    use mzdata::io::mzml::MzMLWriter;
    use mzdata::prelude::SpectrumWriter;
    use mzdata::params::Unit;
    use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
    use mzdata::spectrum::{MultiLayerSpectrum, SignalContinuity, SpectrumDescription};

    let dir = scratch("data-schema");
    let source = dir.join("mixed.mzML");
    let n = 10;
    {
        let mut writer = MzMLWriter::new(File::create(&source).unwrap());
        writer.set_spectrum_count(n as u64);
        for i in 0..n {
            let centroid = i % 2 == 1;
            let points = if centroid { 40 } else { 400 };
            let mut mz = DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
            mz.unit = Unit::MZ;
            mz.extend_iter((0..points).map(|j| 300.0 + i as f64 * 0.01 + j as f64 * 0.731)).unwrap();
            let dtype = if centroid { BinaryDataArrayType::Float64 } else { BinaryDataArrayType::Float32 };
            let mut intensity = DataArray::from_name_and_type(&ArrayType::IntensityArray, dtype);
            intensity.unit = Unit::DetectorCounts;
            if centroid {
                intensity.extend_iter((0..points).map(|j| 1000.5 + j as f64)).unwrap();
            } else {
                intensity.extend_iter((0..points).map(|j| 10.0 + (j % 17) as f32)).unwrap();
            }
            let mut arrays = BinaryArrayMap::new();
            arrays.add(mz);
            arrays.add(intensity);
            if centroid {
                let mut charge = DataArray::from_name_and_type(&ArrayType::ChargeArray, BinaryDataArrayType::Int32);
                charge.extend_iter((0..points).map(|j| (j % 3 + 1) as i32)).unwrap();
                arrays.add(charge);
            }
            let description = SpectrumDescription {
                index: i,
                id: format!("scan={}", i + 1),
                ms_level: if centroid { 2 } else { 1 },
                signal_continuity: if centroid { SignalContinuity::Centroid } else { SignalContinuity::Profile },
                ..Default::default()
            };
            let spectrum: MultiLayerSpectrum = MultiLayerSpectrum::new(description, Some(arrays), None, None);
            writer.write(&spectrum).unwrap();
        }
        writer.close().unwrap();
    }
    let out = dir.join("mixed.mzpeak");
    convert(&source, &out, &["--no-numpress"]);
    let members = members(&out);
    let data = metadata(&members["spectra_data.parquet"]);
    let columns: Vec<(String, parquet::basic::Type)> = data
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .map(|c| (c.path().string(), c.physical_type()))
        .collect();
    let intensity: Vec<&(String, parquet::basic::Type)> = columns.iter().filter(|(p, _)| p.contains("intensity")).collect();
    assert!(!intensity.is_empty(), "{columns:?}");
    assert!(intensity.iter().all(|(_, t)| *t == parquet::basic::Type::FLOAT), "a centroid spectrum typed the data facet: {columns:?}");
    assert!(!columns.iter().any(|(p, _)| p.contains("charge")), "a centroid spectrum's charge array reached the data facet: {columns:?}");
    let peaks = metadata(&members["spectra_peaks.parquet"]);
    assert!(peaks.file_metadata().schema_descr().columns().iter().any(|c| c.path().string().contains("charge")), "the peak facet lost the charge array");
    let _ = std::fs::remove_dir_all(dir);
}
