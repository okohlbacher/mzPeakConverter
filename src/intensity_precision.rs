//! Opt-in intensity precision reduction, with lossless storage of the rounded values.

use anyhow::{Result, bail};
use mzdata::spectrum::MultiLayerSpectrum;
use mzdata::spectrum::bindata::{ArrayType, BinaryDataArrayType};
use mzpeak_prototyping::peak_series::{BufferContext, BufferName, INTENSITY_UNITS};
use mzpeak_prototyping::writer::MzPeakWriterBuilder;

pub const PREFIX: &str = "intensity-rel:";

#[derive(Clone, Copy)]
pub struct Precision {
    pub relative: f64,
    pub bits: u32,
}

impl Precision {
    pub fn new(relative: f64) -> Option<Self> {
        if !(relative > 0.0 && relative < 0.5) {
            return None;
        }
        // At a normal value x, half a retained step is at most x × 2^-(bits+1).
        // Find the first guaranteed bound exactly, including representable powers of two.
        let bits = (1..52)
            .find(|&bits| 0.5f64.powi(bits + 1) <= relative)
            .unwrap_or(52);
        Some(Self {
            relative,
            bits: bits as u32,
        })
    }

    pub fn transformation(self) -> String {
        format!("{PREFIX}{}", self.relative)
    }

    pub fn bound(self) -> f64 {
        if self.bits == 52 {
            0.0
        } else {
            0.5f64.powi(self.bits as i32 + 1)
        }
    }

    pub fn apply(self, spectrum: &mut MultiLayerSpectrum) -> Result<bool> {
        let mut changed = false;
        if let Some(array) = spectrum
            .arrays
            .as_mut()
            .filter(|arrays| arrays.get(&ArrayType::MZArray).is_some())
            .and_then(|arrays| arrays.get_mut(&ArrayType::IntensityArray))
        {
            if matches!(
                array.dtype,
                BinaryDataArrayType::Float32 | BinaryDataArrayType::Float64
            ) {
                array.decode_and_store()?;
                if !array.data.len().is_multiple_of(array.dtype.size_of()) {
                    bail!("intensity array ends with an incomplete value");
                }
            }
            match array.dtype {
                BinaryDataArrayType::Float32 if self.bits < 23 => {
                    for bytes in array.data.chunks_exact_mut(4) {
                        let value = u32::from_le_bytes((&*bytes).try_into().unwrap());
                        let rounded = round(value as u64, self.bits, 23, 8) as u32;
                        changed |= value != rounded;
                        bytes.copy_from_slice(&rounded.to_le_bytes());
                    }
                }
                BinaryDataArrayType::Float64 if self.bits < 52 => {
                    for bytes in array.data.chunks_exact_mut(8) {
                        let value = u64::from_le_bytes((&*bytes).try_into().unwrap());
                        let rounded = round(value, self.bits, 52, 11);
                        changed |= value != rounded;
                        bytes.copy_from_slice(&rounded.to_le_bytes());
                    }
                }
                _ => {}
            }
        }
        if let Some(peaks) = spectrum.peaks.as_mut() {
            for peak in peaks.iter_mut() {
                changed |= self.round_peak(&mut peak.intensity);
            }
        }
        if let Some(peaks) = spectrum.deconvoluted_peaks.as_mut() {
            for peak in peaks.iter_mut() {
                changed |= self.round_peak(&mut peak.intensity);
            }
        }
        Ok(changed)
    }

    fn round_peak(self, intensity: &mut f32) -> bool {
        let bits = intensity.to_bits();
        let rounded = round(bits as u64, self.bits, 23, 8) as u32;
        *intensity = f32::from_bits(rounded);
        bits != rounded
    }
}

/// Float32 arrays widen exactly. Reserving Float64 for either sampled width also covers a
/// Float64 intensity array that first occurs after the writer's schema sample.
pub fn preserve_float_width(mut builder: MzPeakWriterBuilder) -> MzPeakWriterBuilder {
    for unit in INTENSITY_UNITS {
        let source = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
        )
        .with_unit(unit);
        let destination = source.clone().with_dtype(BinaryDataArrayType::Float64);
        builder = builder
            .add_spectrum_array_override(source.clone(), destination.clone())
            .add_spectrum_peak_array_override(source, destination);
    }
    builder
}

/// Round to nearest, ties to even. Keep subnormals (a fixed-bit rounding has no relative bound
/// there), non-finite values and any finite value whose rounded candidate would overflow.
fn round(value: u64, bits: u32, width: u32, exponent_width: u32) -> u64 {
    let exponent_mask = ((1 << exponent_width) - 1) << width;
    let exponent = value & exponent_mask;
    if bits >= width || exponent == 0 || exponent == exponent_mask {
        return value;
    }
    let drop = width - bits;
    let mask = (1 << drop) - 1;
    let half = 1 << (drop - 1);
    let low = value & mask;
    let high = value & !mask;
    let candidate = if low > half || (low == half && value & (1 << drop) != 0) {
        high + (1 << drop)
    } else {
        high
    };
    if candidate & exponent_mask == exponent_mask {
        value
    } else {
        candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_rounding_includes_ties_and_signed_special_values() {
        let p = Precision::new(1e-3).unwrap();
        assert_eq!(p.bits, 9);
        assert_eq!(p.bound(), 1.0 / 1024.0);
        for value in [
            0.0,
            -0.0,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::MAX,
            -f64::MAX,
            f64::INFINITY,
            f64::NAN,
        ] {
            assert_eq!(round(value.to_bits(), p.bits, 52, 11), value.to_bits());
        }
        for value in [
            0.0f32,
            -0.0,
            f32::from_bits(1),
            -f32::from_bits(1),
            f32::MAX,
            -f32::MAX,
            f32::NEG_INFINITY,
            f32::NAN,
        ] {
            assert_eq!(
                round(value.to_bits() as u64, p.bits, 23, 8),
                value.to_bits() as u64
            );
        }
        let half = 1.0 / 1024.0;
        for (value, expected) in [(1.0 + half, 1.0f64), (1.0 + 3.0 * half, 1.0 + 4.0 * half)] {
            for sign in [-1.0, 1.0] {
                assert_eq!(
                    f64::from_bits(round((value * sign).to_bits(), p.bits, 52, 11)),
                    expected * sign
                );
            }
        }
        for i in 1..20_000 {
            let x = i as f64 * 0.137 - (i as f64).powi(2) * 0.0011;
            let y = f64::from_bits(round(x.to_bits(), p.bits, 52, 11));
            assert!(((y - x) / x).abs() <= p.bound(), "{x} became {y}");
        }
        assert!(Precision::new(0.0).is_none());
        assert!(Precision::new(0.5).is_none());
        assert!(Precision::new(f64::NAN).is_none());
        assert_eq!(Precision::new(f64::from_bits(1)).unwrap().bound(), 0.0);
    }
}
