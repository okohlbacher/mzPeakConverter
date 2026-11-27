//! Audit #4: a run without a chromatogram is stored with its chromatogram facets present and
//! EMPTY, not with a placeholder row. Through 0.18.x the converter wrote one id-less row (a
//! `placeholder chromatogram` userParam, `chromatogram_count` 1) and the vendored reader served a
//! TIC/BPC pair at indices 0/1 for a facet that was absent or empty: any other reader counted a
//! chromatogram that does not exist. Counted here from the Parquet files themselves (row counts,
//! footers), through the reader, and through the CLI (inspect, filter rewrite, mzML export).
//! TIC/BPC synthesis that is asked for is kept, and an old archive's placeholder still reads as
//! no chromatogram.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use parquet::file::reader::{FileReader, SerializedFileReader};

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");

fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-empty-chrom-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn mzpc(args: &[&std::ffi::OsStr]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert")).args(args).output().expect("failed to run mzpeak-convert");
    assert!(out.status.success(), "exit {:?}; stderr:\n{}", out.status.code(), String::from_utf8_lossy(&out.stderr));
    out
}

fn convert(input: &Path, output: &Path, extra: &[&str]) {
    let mut args = vec![input.as_os_str(), "-o".as_ref(), output.as_os_str(), "--force".as_ref()];
    args.extend(extra.iter().map(|s| std::ffi::OsStr::new(*s)));
    mzpc(&args);
}

/// The tiny fixture with its `<chromatogramList>` cut out: a run whose source has no chromatogram.
fn chromatogram_less_source(dir: &Path) -> PathBuf {
    let src = std::fs::read_to_string(TINY).unwrap();
    let start = src.find("<mzML ").unwrap();
    let end = src.find("</mzML>").unwrap() + "</mzML>".len();
    let src = &src[start..end];
    let from = src.find("<chromatogramList").unwrap();
    let to = src.find("</chromatogramList>").unwrap() + "</chromatogramList>".len();
    let path = dir.join("nochrom.mzML");
    std::fs::write(&path, format!("{}{}", &src[..from], &src[to..])).unwrap();
    path
}

/// `(rows, chromatogram_count footer, ids)` of one chromatogram facet, read with the parquet crate.
fn facet(archive: &Path, member: &str) -> (i64, Option<String>, Vec<String>) {
    let mut bytes = Vec::new();
    zip::ZipArchive::new(File::open(archive).unwrap())
        .unwrap()
        .by_name(member)
        .unwrap_or_else(|_| panic!("{member} missing from {}", archive.display()))
        .read_to_end(&mut bytes)
        .unwrap();
    let bytes = bytes::Bytes::from(bytes);
    let reader = SerializedFileReader::new(bytes.clone()).unwrap();
    let meta = reader.metadata().file_metadata();
    let count = meta.key_value_metadata().and_then(|kv| kv.iter().find(|k| k.key == "chromatogram_count")).and_then(|k| k.value.clone());
    let mut ids = Vec::new();
    if member == "chromatograms_metadata.parquet" {
        use arrow::array::{Array, AsArray};
        for batch in parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes).unwrap().build().unwrap() {
            let batch = batch.unwrap();
            let root = batch.column_by_name("chromatogram").map(|c| c.as_struct().clone());
            let col = root.as_ref().and_then(|r| r.column_by_name("id")).or_else(|| batch.column_by_name("id")).expect("an id column").clone();
            let col = arrow::compute::cast(&col, &arrow::datatypes::DataType::Utf8).unwrap();
            let s = col.as_string::<i32>();
            ids.extend((0..s.len()).map(|i| s.value(i).to_string()));
        }
    }
    (meta.num_rows(), count, ids)
}

fn mzml_chromatogram_ids(mzml: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(mzml).unwrap();
    text.match_indices("<chromatogram ")
        .map(|(at, _)| {
            let tag = &text[at..at + text[at..].find('>').unwrap()];
            let id = &tag[tag.find(" id=\"").expect("an id attribute") + 5..];
            id[..id.find('"').unwrap()].to_string()
        })
        .collect()
}

#[test]
fn a_run_without_chromatograms_stores_an_empty_facet_and_reads_as_none() {
    let dir = scratch("none");
    let source = chromatogram_less_source(&dir);
    let archive = dir.join("a.mzpeak");
    convert(&source, &archive, &["--no-chromatograms"]);

    // The Parquet files themselves: present, zero rows, footers 0.
    assert_eq!(facet(&archive, "chromatograms_metadata.parquet"), (0, Some("0".into()), vec![]));
    assert_eq!(facet(&archive, "chromatograms_data.parquet").0, 0);
    assert_eq!(facet(&archive, "chromatograms_data.parquet").1.as_deref(), Some("0"));

    // The reader invents nothing; the spectrum-table TIC stays available on request.
    {
        use mzdata::prelude::{ChromatogramLike, ChromatogramSource};
        let mut r = mzpeak_prototyping::MzPeakReader::new(&archive).unwrap();
        assert_eq!(ChromatogramSource::count_chromatograms(&r), 0);
        assert!(ChromatogramSource::get_chromatogram_by_index(&mut r, 0).is_none());
        assert!(ChromatogramSource::get_chromatogram_by_index(&mut r, 1).is_none());
        assert!(ChromatogramSource::get_chromatogram_by_id(&mut r, "TIC").is_none());
        assert_eq!(r.encoded_tic().unwrap().id(), "TIC", "the surrogate TIC, asked for by name");
    }

    // CLI: inspection, a rewrite and an mzML export.
    let stdout = String::from_utf8_lossy(&mzpc(&[archive.as_os_str()]).stdout).into_owned();
    assert!(stdout.contains("chromatograms: 0\n") && !stdout.contains("placeholder"), "{stdout}");
    let rewritten = dir.join("b.mzpeak");
    convert(&archive, &rewritten, &["--ms-level", "1"]);
    assert_eq!(facet(&rewritten, "chromatograms_metadata.parquet"), (0, Some("0".into()), vec![]));
    let mzml = dir.join("a.mzML");
    convert(&archive, &mzml, &[]);
    let ids = mzml_chromatogram_ids(&mzml);
    assert!(ids.iter().all(|id| !id.is_empty()), "no id-less chromatogram on export: {ids:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn requested_synthesis_still_stores_tic_and_bpc() {
    let dir = scratch("synth");
    let source = chromatogram_less_source(&dir);
    let archive = dir.join("a.mzpeak");
    convert(&source, &archive, &[]);
    let (rows, count, ids) = facet(&archive, "chromatograms_metadata.parquet");
    assert_eq!((rows, count.as_deref(), ids), (2, Some("2"), vec!["TIC".to_string(), "BPC".to_string()]));
    let mzml = dir.join("a.mzML");
    convert(&archive, &mzml, &[]);
    assert_eq!(mzml_chromatogram_ids(&mzml), ["TIC", "BPC"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An archive as 0.17.0–0.18.x wrote it for a run without a chromatogram: one spectrum and the
/// marked, id-less, point-less placeholder row.
fn write_old_placeholder_archive(path: &Path) {
    use mzdata::params::{Param, ParamDescribed};
    use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
    use mzdata::spectrum::{Chromatogram, ChromatogramDescription, MultiLayerSpectrum, SignalContinuity, SpectrumDescription};
    use mzpeak_prototyping::writer::{AbstractMzPeakWriter, MzPeakWriterType};

    let mut arrays = BinaryArrayMap::new();
    let mut mz = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
    mz.update_buffer(&[100.0f64, 200.0]).unwrap();
    arrays.add(mz);
    let mut intensity = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
    intensity.update_buffer(&[1.0f32, 2.0]).unwrap();
    arrays.add(intensity);
    let descr = SpectrumDescription { id: "scan=1".into(), index: 0, ms_level: 1, signal_continuity: SignalContinuity::Centroid, ..Default::default() };
    let spectrum: MultiLayerSpectrum = MultiLayerSpectrum::new(descr, Some(arrays), None, None);
    let mut writer = MzPeakWriterType::<File>::builder()
        .chromatogram_chunked_encoding(None)
        .sample_array_types_from_spectra(std::iter::once(spectrum.clone()))
        .sample_array_types_for_peaks_from_spectra(std::iter::once(spectrum.clone()))
        .build(File::create(path).unwrap(), false);
    writer.write_spectrum(&spectrum).unwrap();
    let mut arrays = BinaryArrayMap::new();
    arrays.add(DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, Vec::new()));
    arrays.add(DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float64, Vec::new()));
    let mut description = ChromatogramDescription::default();
    description.add_param(Param::new_key_value("placeholder chromatogram", "the run has no chromatogram: this row holds the facet open and is not one"));
    writer.write_chromatogram(&Chromatogram::new(description, arrays)).unwrap();
    writer.finish_parquet().unwrap().finish().unwrap();
}

#[test]
fn an_old_archive_placeholder_still_reads_as_no_chromatogram() {
    let dir = scratch("old");
    let archive = dir.join("old.mzpeak");
    write_old_placeholder_archive(&archive);
    assert_eq!(facet(&archive, "chromatograms_metadata.parquet"), (1, Some("1".into()), vec![String::new()]), "the old shape");
    let stdout = String::from_utf8_lossy(&mzpc(&[archive.as_os_str()]).stdout).into_owned();
    assert!(stdout.contains("chromatograms: 0 (one placeholder row"), "{stdout}");
    let mzml = dir.join("old.mzML");
    convert(&archive, &mzml, &[]);
    let ids = mzml_chromatogram_ids(&mzml);
    assert!(ids.iter().all(|id| !id.is_empty()), "the placeholder is not exported: {ids:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
