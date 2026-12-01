//! `--mz-ppm` / `--intensity-rel-error`: every decoded value within the stated bound of the default
//! (exact on this lane's m/z grid-free path) archive's, zeros exact, and `--lossless` refuses them.

use std::path::{Path, PathBuf};
use std::process::Command;

use mzdata::prelude::*;
use mzpeak_prototyping::MzPeakReader;

const SMALL_RAW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW");

fn convert(out: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(SMALL_RAW)
        .arg("-o")
        .arg(out)
        .args(["--force", "-q", "--no-numpress"])
        .args(args)
        .output()
        .expect("failed to run mzpeak-convert")
}

/// (m/z, intensity) of every profile point and every peak, spectrum by spectrum.
fn points(archive: &Path) -> Vec<(Vec<f64>, Vec<f64>)> {
    let mut r = MzPeakReader::new(archive).unwrap();
    let n = r.len();
    (0..n)
        .map(|i| {
            let s = r.get_spectrum(i).unwrap();
            let (mut mz, mut it) = (Vec::new(), Vec::new());
            if let Some(a) = s.arrays.as_ref() {
                mz.extend(a.mzs().map(|v| v.to_vec()).unwrap_or_default());
                it.extend(a.intensities().map(|v| v.iter().map(|x| *x as f64).collect::<Vec<_>>()).unwrap_or_default());
            }
            if let Some(p) = s.peaks.as_ref() {
                mz.extend(p.iter().map(|p| p.mz));
                it.extend(p.iter().map(|p| p.intensity as f64));
            }
            (mz, it)
        })
        .collect()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-lossy-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn every_value_is_within_the_stated_bound() {
    let dir = scratch("bound");
    let (exact, lossy) = (dir.join("exact.mzpeak"), dir.join("lossy.mzpeak"));
    assert!(convert(&exact, &[]).status.success());
    let out = convert(&lossy, &["--mz-ppm", "0.01", "--intensity-rel-error", "0.001"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (a, b) = (points(&exact), points(&lossy));
    assert_eq!(a.len(), b.len());
    let (mut worst_ppm, mut worst_rel, mut n) = (0.0f64, 0.0f64, 0usize);
    for ((am, ai), (bm, bi)) in a.iter().zip(&b) {
        assert_eq!(am.len(), bm.len(), "the same points");
        for (x, y) in am.iter().zip(bm) {
            worst_ppm = worst_ppm.max(((y - x) / x).abs() * 1e6);
        }
        for (x, y) in ai.iter().zip(bi) {
            if *x == 0.0 {
                assert_eq!(*y, 0.0, "a zero stays zero");
            } else if *x >= 1.0 {
                worst_rel = worst_rel.max(((y - x) / x).abs());
            }
            n += 1;
        }
    }
    eprintln!("{n} points: m/z ≤ {worst_ppm:.3e} ppm, intensity ≤ {worst_rel:.3e}");
    assert!(n > 100_000 && worst_ppm <= 0.01, "m/z {worst_ppm} ppm");
    assert!(worst_rel > 0.0 && worst_rel <= 1e-3, "intensity {worst_rel}");
    assert!(std::fs::metadata(&lossy).unwrap().len() < std::fs::metadata(&exact).unwrap().len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lossless_and_point_layout_refuse_them() {
    let dir = scratch("refuse");
    for args in [&["--mz-ppm", "0.01", "--lossless"][..], &["--mz-ppm", "0.01", "--layout", "point"], &["--mz-ppm", "0"], &["--intensity-rel-error", "0.6"]] {
        let out = convert(&dir.join("x.mzpeak"), args);
        assert!(!out.status.success(), "{args:?} accepted");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
