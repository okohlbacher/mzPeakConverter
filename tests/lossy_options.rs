//! Round-trip bounds and CLI validation for the opt-in intensity precision path.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

use mzdata::prelude::*;
use mzdata::spectrum::bindata::ArrayType;
use mzpeak_prototyping::MzPeakReader;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/data/mixed_precision.mzML"
);

fn convert(input: &Path, output: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .args([
            "--force",
            "-q",
            "--no-numpress",
            "--no-mz-lattice",
            "--keep-zero-runs",
        ])
        .args(extra)
        .output()
        .unwrap()
}

fn metadata(path: &Path) -> serde_json::Value {
    let file = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    let mut index = String::new();
    zip.by_name("mzpeak_index.json")
        .unwrap()
        .read_to_string(&mut index)
        .unwrap();
    serde_json::from_str::<serde_json::Value>(&index).unwrap()["metadata"].clone()
}

fn check_bound(exact: &Path, lossy: &Path) {
    let (mut a, mut b) = (
        MzPeakReader::new(exact).unwrap(),
        MzPeakReader::new(lossy).unwrap(),
    );
    assert_eq!(a.len(), b.len());
    let mut changed = 0;
    let mut compared = 0;
    for i in 0..a.len() {
        let (left, right) = (a.get_spectrum(i).unwrap(), b.get_spectrum(i).unwrap());
        assert_eq!(left.id(), right.id());
        let (left_arrays, right_arrays) = (
            left.arrays
                .as_ref()
                .filter(|a| a.get(&ArrayType::MZArray).is_some()),
            right
                .arrays
                .as_ref()
                .filter(|a| a.get(&ArrayType::MZArray).is_some()),
        );
        assert_eq!(left_arrays.is_some(), right_arrays.is_some());
        assert_eq!(left.peaks.is_some(), right.peaks.is_some());
        if let (Some(left), Some(right)) = (left_arrays, right_arrays) {
            assert_eq!(left.mzs().unwrap(), right.mzs().unwrap());
            let (left, right) = (
                left.get(&ArrayType::IntensityArray).unwrap(),
                right.get(&ArrayType::IntensityArray).unwrap(),
            );
            assert_eq!(left.dtype, right.dtype);
            let (left, right) = (left.to_f64().unwrap(), right.to_f64().unwrap());
            assert_eq!(left.len(), right.len());
            compared += left.len();
            for (&x, &y) in left.iter().zip(right.iter()) {
                if x == 0.0 {
                    assert_eq!(x.to_bits(), y.to_bits());
                } else {
                    assert!(((y - x) / x).abs() <= 0.001, "{x} became {y}");
                }
                changed += usize::from(x != y);
            }
        }
        if let (Some(left), Some(right)) = (left.peaks.as_ref(), right.peaks.as_ref()) {
            assert_eq!(left.len(), right.len());
            compared += left.len();
            for (x, y) in left.iter().zip(right.iter()) {
                assert_eq!(x.mz, y.mz);
                if x.intensity == 0.0 {
                    assert_eq!(x.intensity.to_bits(), y.intensity.to_bits());
                } else {
                    assert!(((y.intensity - x.intensity) / x.intensity).abs() <= 0.001);
                }
                changed += usize::from(x.intensity != y.intensity);
            }
        }
    }
    assert!(
        compared > 0 && changed > 0,
        "the fixture must exercise actual rounding"
    );
}

#[test]
fn enabled_rounding_has_a_bounded_effect_and_metadata_in_both_layouts() {
    let tmp = std::env::temp_dir().join(format!("mzpc-lossy-bound-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let gzip = tmp.join("source.mzML.gz");
    let gzip_out = std::fs::File::create(&gzip).unwrap();
    let mut compressed = flate2::write::GzEncoder::new(gzip_out, flate2::Compression::default());
    std::io::copy(&mut std::fs::File::open(FIXTURE).unwrap(), &mut compressed).unwrap();
    compressed.finish().unwrap();
    for (input, layout) in [(Path::new(FIXTURE), "point"), (gzip.as_path(), "chunked")] {
        let baseline = tmp.join("baseline.mzpeak");
        let rounded = tmp.join("rounded.mzpeak");
        for (output, args) in [
            (&baseline, vec!["--layout", layout]),
            (
                &rounded,
                vec!["--layout", layout, "--intensity-rel-error", "0.001"],
            ),
        ] {
            let result = convert(input, output, &args);
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let baseline_meta = metadata(&baseline);
        assert!(baseline_meta["fidelity"]["intensity_error"].is_null());
        let rounded_meta = metadata(&rounded);
        assert!(
            rounded_meta["transformations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "intensity-rel:0.001")
        );
        let error = &rounded_meta["fidelity"]["intensity_error"][0];
        assert_eq!(error["mantissa_bits"], 9);
        assert_eq!(error["max_rel_error"], 1.0 / 1024.0);
        check_bound(&baseline, &rounded);
    }
    std::fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn unsupported_options_fail_before_creating_an_archive() {
    let tmp = std::env::temp_dir().join(format!("mzpc-lossy-refuse-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join("refused.mzpeak");
    for args in [
        &["--intensity-rel-error", "0.001", "--lossless"][..],
        &["--intensity-rel-error", "0.001", "--tof-grid", "auto"],
        &["--intensity-rel-error", "0.001", "--via-msconvert"],
        &["--intensity-rel-error", "0.001", "--to", "mzml"],
        &["--intensity-rel-error", "0"],
        &["--intensity-rel-error", "0.5"],
        &["--intensity-rel-error", "NaN"],
    ] {
        let result = convert(Path::new(FIXTURE), &out, args);
        assert!(!result.status.success(), "{args:?} accepted");
        assert!(!out.exists());
    }
    // Thermo RAW is accepted (since 0.19.x) and the rounding is declared like the mzML lane's.
    let raw = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW"));
    let result = convert(raw, &out, &["--intensity-rel-error", "0.001"]);
    assert!(result.status.success() && out.exists(), "{}", String::from_utf8_lossy(&result.stderr));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    let mut index = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("mzpeak_index.json").unwrap(), &mut index).unwrap();
    assert!(index.contains("intensity-rel:0.001"), "the rounding is not declared");
    std::fs::remove_dir_all(tmp).unwrap();
}

/// A smooth f64 m/z axis makes automatic chunk selection exercise Numpress. In the mixed run,
/// the writer's regular sampling indices (0, 55, 14, 28, 42) are all Float32, and both facets later
/// encounter a Float64 array. The other run is entirely Float64 centroid and uses SLOF+zlib input.
fn write_source(path: &Path, mixed: bool) {
    use mzdata::io::mzml::MzMLWriter;
    use mzdata::spectrum::bindata::BinaryCompressionType;

    use mzdata::params::Unit;
    use mzdata::spectrum::{
        BinaryArrayMap, BinaryDataArrayType, DataArray, MultiLayerSpectrum, ScanEvent,
        ScanPolarity, SignalContinuity, SpectrumDescription,
    };

    let n = if mixed { 56 } else { 3 };
    let mut writer = MzMLWriter::new(std::fs::File::create(path).unwrap());
    writer.set_spectrum_count(n as u64);
    writer.set_default_compression_method(BinaryCompressionType::Zlib);
    if !mixed {
        writer.set_compression_method(
            ArrayType::IntensityArray,
            BinaryDataArrayType::Float64,
            BinaryCompressionType::NumpressSLOFZlib,
        );
    }
    for i in 0..n {
        let mut mz =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
        mz.unit = Unit::MZ;
        mz.extend_iter((0..2048).map(|j| {
            let j = j as f64;
            450.0 + i as f64 * 0.11111 + 0.000231134113 * j + 0.000000000233413 * j * j
        }))
        .unwrap();
        let values = (0..2048).map(|j| {
            if j == 0 {
                0.0
            } else {
                350.3716548771107 + (j % 541) as f64 * 0.1383257224579022
            }
        });
        let dtype = if mixed && !matches!(i, 1 | 2) {
            BinaryDataArrayType::Float32
        } else {
            BinaryDataArrayType::Float64
        };
        let mut intensity = DataArray::from_name_and_type(&ArrayType::IntensityArray, dtype);
        intensity.unit = Unit::DetectorCounts;
        if dtype == BinaryDataArrayType::Float64 {
            intensity.extend_iter(values).unwrap();
        } else {
            intensity.extend_iter(values.map(|v| v as f32)).unwrap();
        }
        let mut arrays = BinaryArrayMap::new();
        arrays.add(mz);
        arrays.add(intensity);
        let mut description = SpectrumDescription {
            index: i,
            id: format!("scan={}", i + 1),
            ms_level: 1,
            signal_continuity: if mixed && i % 2 == 0 {
                SignalContinuity::Profile
            } else {
                SignalContinuity::Centroid
            },
            polarity: ScanPolarity::Positive,
            ..Default::default()
        };
        let mut scan = ScanEvent::default();
        scan.start_time = i as f64 + 0.5;
        description.acquisition.scans.push(scan);
        let spectrum: MultiLayerSpectrum =
            MultiLayerSpectrum::new(description, Some(arrays), None, None);
        writer.write(&spectrum).unwrap();
    }
    writer.wrote_summaries = true;
    writer.close().unwrap();
}

/// Read the actual output at full width rather than turning a centroid array into Float32 peaks.
fn check_original(input: &Path, output: &Path, relative: f64) -> usize {
    use mzdata::spectrum::SignalContinuity;

    let mut source = mzdata::MZReader::open_path(input).unwrap();
    let mut archive = MzPeakReader::new(output).unwrap();
    assert_eq!(source.len(), archive.len());
    let mut changed = 0;
    let mut computed_tic = Vec::new();
    let mut computed_bpc = Vec::new();
    for i in 0..source.len() {
        let spectrum = source.get_spectrum_by_index(i).unwrap();
        let original = spectrum
            .raw_arrays()
            .unwrap()
            .get(&ArrayType::IntensityArray)
            .unwrap()
            .to_f64()
            .unwrap();
        let arrays = if spectrum.signal_continuity() == SignalContinuity::Profile {
            archive.get_spectrum_arrays(i as u64)
        } else {
            archive.get_spectrum_peak_arrays_for(i as u64)
        }
        .unwrap()
        .unwrap();
        let stored = arrays
            .get(&ArrayType::IntensityArray)
            .unwrap()
            .to_f64()
            .unwrap();
        assert_eq!(original.len(), stored.len());
        for (&x, &y) in original.iter().zip(stored.iter()) {
            if x == 0.0 {
                assert_eq!(x.to_bits(), y.to_bits());
            } else {
                assert!(((y - x) / x).abs() <= relative, "{i}: {x} became {y}");
            }
            changed += usize::from(x != y);
        }
        computed_tic.push(stored.iter().sum::<f64>());
        computed_bpc.push(stored.iter().copied().fold(0.0, f64::max));
    }
    for (id, expected) in [("TIC", computed_tic), ("BPC", computed_bpc)] {
        let chrom = archive.get_chromatogram_by_id(id).unwrap();
        let reported = chrom.intensity().unwrap();
        assert_eq!(reported.len(), expected.len(), "{id}");
        for (&x, &y) in expected.iter().zip(&*reported) {
            // The writer's standard spectrum summaries aggregate through f32. Compare to the
            // rounded, stored signal at that precision, not to the original unrounded spectrum.
            assert!(((x - f64::from(y)) / x).abs() < 1e-6, "{id}: {x} vs {y}");
        }
    }
    changed
}

#[test]
fn bounded_conversion_preserves_late_float64_and_default_numpress() {
    let tmp = std::env::temp_dir().join(format!("mzpc-lossy-default-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let mixed = tmp.join("mixed.mzML");
    let centroid = tmp.join("centroid.mzML");
    write_source(&mixed, true);
    write_source(&centroid, false);
    let out = tmp.join("data.mzpeak");
    for (input, flags, relative) in [
        (&mixed, &["--intensity-rel-error", "1e-12"][..], 1e-12),
        (
            &mixed,
            &["--intensity-rel-error", "1e-12", "--layout", "point"],
            1e-12,
        ),
        (&mixed, &["--intensity-rel-error", "1e-20"], 1e-20),
        (&mixed, &["--intensity-rel-error", "0.001"], 1e-3),
        (&centroid, &["--intensity-rel-error", "1e-12"], 1e-12),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
            .arg(input)
            .arg("-o")
            .arg(&out)
            .args(["--force", "-q"])
            .args(flags)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let meta = metadata(&out);
        if input == &mixed && !flags.contains(&"point") {
            assert_eq!(meta["encoding_prescan"]["chosen"]["mz"], "numpress-linear");
        }
        let changed = check_original(input, &out, relative);
        if relative < f64::EPSILON {
            assert_eq!(changed, 0);
            assert!(meta["fidelity"]["intensity_error"].is_null());
        } else {
            assert!(changed > 0);
            assert!(
                meta["fidelity"]["intensity_error"][0]["max_rel_error"]
                    .as_f64()
                    .unwrap()
                    <= relative
            );
        }
    }
    std::fs::remove_dir_all(tmp).unwrap();
}
