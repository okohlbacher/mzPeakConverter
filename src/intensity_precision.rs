//! `--intensity-rel-error`: floating-point intensities rounded to the fewest mantissa bits that keep
//! every value within a relative error bound.
//!
//! LOSSY, opt-in. A value keeps its sign, its exponent and the top `bits` bits of its mantissa,
//! rounded to nearest: it moves by at most half a unit in its last kept place, `2^-(bits+1)` of
//! itself. The stored type is unchanged (float32 stays float32), so any mzPeak reader decodes it;
//! the zeroed low mantissa bytes are what byte-stream-split + zstd then compress away. Zero, the
//! integers below `2^(bits+1)`, infinities and NaN are unchanged, and so is an integer array.

use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
use mzdata::prelude::*;
use mzdata::spectrum::MultiLayerSpectrum;

/// The `transformations` entry prefix: `intensity-rel:<REL>`.
pub const PREFIX: &str = "intensity-rel:";

/// The mantissa bits that keep the relative error at or below `rel`: the smallest `k` with
/// `2^-(k+1) ≤ rel`. `None` outside (0, 0.5).
pub fn mantissa_bits(rel: f64) -> Option<u32> {
    (rel > 0.0 && rel < 0.5).then(|| ((1.0 / rel).log2() - 1.0).ceil().max(0.0) as u32)
}

pub fn round_f32(x: f32, bits: u32) -> f32 {
    if bits >= 23 || !x.is_finite() || x == 0.0 {
        return x;
    }
    let drop = 23 - bits;
    let b = x.to_bits();
    let rounded = b.wrapping_add(1 << (drop - 1)) & !((1u32 << drop) - 1);
    let y = f32::from_bits(rounded);
    // Rounding up into the exponent of infinity: keep the largest value of the precision instead.
    if y.is_finite() { y } else { f32::from_bits(b & !((1u32 << drop) - 1)) }
}

pub fn round_f64(x: f64, bits: u32) -> f64 {
    if bits >= 52 || !x.is_finite() || x == 0.0 {
        return x;
    }
    let drop = 52 - bits;
    let b = x.to_bits();
    let rounded = b.wrapping_add(1 << (drop - 1)) & !((1u64 << drop) - 1);
    let y = f64::from_bits(rounded);
    if y.is_finite() { y } else { f64::from_bits(b & !((1u64 << drop) - 1)) }
}

fn round_array(arrays: &mut BinaryArrayMap, bits: u32) {
    let Some(old) = arrays.get(&ArrayType::IntensityArray) else { return };
    let mut new = DataArray::wrap(&ArrayType::IntensityArray, old.dtype, Default::default());
    new.unit = old.unit;
    new.params = old.params.clone();
    let ok = match old.dtype {
        BinaryDataArrayType::Float32 => old
            .to_f32()
            .ok()
            .map(|v| v.iter().map(|x| round_f32(*x, bits)).collect::<Vec<_>>())
            .is_some_and(|v: Vec<_>| new.update_buffer(&v).is_ok()),
        BinaryDataArrayType::Float64 => old
            .to_f64()
            .ok()
            .map(|v| v.iter().map(|x| round_f64(*x, bits)).collect::<Vec<_>>())
            .is_some_and(|v: Vec<_>| new.update_buffer(&v).is_ok()),
        _ => false,
    };
    if ok {
        arrays.add(new);
    }
}

/// Round every floating-point intensity of `spec`: its profile array and its peak list.
pub fn apply(spec: &mut MultiLayerSpectrum, bits: u32) {
    if let Some(arrays) = spec.arrays.as_mut() {
        round_array(arrays, bits);
    }
    if let Some(peaks) = spec.peaks.as_mut() {
        for p in peaks.iter_mut() {
            p.intensity = round_f32(p.intensity, bits);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bound_holds_and_zero_stays() {
        let bits = mantissa_bits(1e-3).unwrap();
        assert_eq!(bits, 9);
        let mut worst = 0.0f64;
        for i in 1..200_000u32 {
            let x = (i as f32) * 1.37 + (i as f32).powi(2) * 0.11;
            let y = round_f32(x, bits);
            worst = worst.max(((y - x) / x).abs() as f64);
        }
        assert!(worst <= 1e-3, "{worst}");
        assert_eq!(round_f32(0.0, bits), 0.0);
        assert_eq!(round_f32(1000.0, bits), 1000.0, "an integer below 2^10 is kept");
        assert_eq!(round_f32(f32::MAX, bits), round_f32(f32::MAX, bits).min(f32::MAX));
        assert!(round_f32(f32::MAX, bits).is_finite());
        assert_eq!(mantissa_bits(0.0), None);
    }
}
