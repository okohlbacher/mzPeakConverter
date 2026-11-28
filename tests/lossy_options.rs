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
    let raw = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW"));
    let result = convert(raw, &out, &["--intensity-rel-error", "0.001"]);
    assert!(!result.status.success() && !out.exists());
    std::fs::remove_dir_all(tmp).unwrap();
}
