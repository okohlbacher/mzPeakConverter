use std::sync::Arc;

use arrow::array::{
    ArrayRef, AsArray, Float32Array, Float64Array, Int32Array, Int64Array, LargeBinaryArray,
    UInt8Array, UInt64Array,
};
use arrow::datatypes::{DataType, Fields};
use mzdata::params::Unit;
use mzdata::spectrum::{BinaryArrayMap, DataArray};
use mzdata::{
    prelude::*,
    spectrum::{ArrayType, BinaryDataArrayType, bindata::ArrayRetrievalError},
};

use mzpeaks::peak::{IonMobilityAwareCentroidPeak, IonMobilityAwareDeconvolutedPeak};
use mzpeaks::{CentroidPeak, DeconvolutedPeak};

use crate::buffer_descriptors::BufferOverrideTable;
use crate::spectrum::AuxiliaryArray;

pub use crate::buffer_descriptors::{
    ArrayIndex, ArrayIndexEntry, BufferContext, BufferFormat, BufferName, SerializedArrayIndex,
    SerializedArrayIndexEntry, array_type_from_accession, array_type_ordering_ordinal,
    binary_datatype_from_accession,
};

pub fn ascii_array(data_array: &DataArray) -> LargeBinaryArray {
    let tokens = data_array.data.split(|s| *s == b'\0');
    let ba = LargeBinaryArray::from_iter_values(tokens);
    ba
}

pub fn data_array_to_arrow_array(
    buffer_name: &BufferName,
    data_array: &DataArray,
) -> Result<ArrayRef, ArrayRetrievalError> {
    let array: ArrayRef = match buffer_name.dtype {
        BinaryDataArrayType::Unknown => Arc::new(UInt8Array::from(data_array.data.clone())),
        BinaryDataArrayType::Float64 => Arc::new(Float64Array::from(data_array.to_f64()?.to_vec())),
        BinaryDataArrayType::Float32 => Arc::new(Float32Array::from(data_array.to_f32()?.to_vec())),
        BinaryDataArrayType::Int64 => Arc::new(Int64Array::from(data_array.to_i64()?.to_vec())),
        // DELIBERATE DEVIATION (not upstream): a 64-bit integer array cast into an int32 column
        // saturates, as a float cast into an integer column does (`to_i32` is an `as` cast, which
        // wraps an integer out of range into another value). The writer's schema sampler keeps the
        // case to an array of a type the sampled spectra did not show, and the converter counts the
        // values the column does not hold.
        BinaryDataArrayType::Int32 if data_array.dtype() == BinaryDataArrayType::Int64 => Arc::new(Int32Array::from(
            data_array
                .to_i64()?
                .iter()
                .map(|x| i32::try_from(*x).unwrap_or(if *x < 0 { i32::MIN } else { i32::MAX }))
                .collect::<Vec<i32>>(),
        )),
        BinaryDataArrayType::Int32 => Arc::new(Int32Array::from(data_array.to_i32()?.to_vec())),
        BinaryDataArrayType::ASCII => Arc::new(ascii_array(&data_array)),
    };
    Ok(array)
}

/// DELIBERATE DEVIATION (not upstream): cast `arr` to the column type `dt`, saturating at an
/// integer column's range. Upstream casts with arrow's safe `cast`, which stores a NULL for every
/// value the target does not hold — a 64-bit integer or a float above 2^31 into an int32 column —
/// and the reader takes an all-null intensity list as absent: the mzML export of such an archive
/// wrote spectra with an m/z array and no intensity array. The chunked layout clamps such a value
/// (`data_array_to_arrow_array` above), so the point layout does too — here, where an array is
/// matched to the facet's column, and in `ArrayBufferWriter::route_unexpected` — and the converter's
/// `intensity-type-narrowing` count, the number of stored values that differ from the file's, means
/// the same in both. A float into an integer column is truncated toward zero as before. Any other
/// pair of types takes arrow's cast.
pub(crate) fn cast_saturating(arr: &ArrayRef, dt: &DataType) -> Option<ArrayRef> {
    use arrow::datatypes::{Float32Type, Float64Type, Int32Type, Int64Type};
    let to_i32 = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let out: ArrayRef = match (arr.data_type(), dt) {
        (DataType::Int64, DataType::Int32) => Arc::new(arr.as_primitive::<Int64Type>().unary::<_, Int32Type>(to_i32)),
        (DataType::Float64, DataType::Int32) => Arc::new(arr.as_primitive::<Float64Type>().unary::<_, Int32Type>(|v| v as i32)),
        (DataType::Float32, DataType::Int32) => Arc::new(arr.as_primitive::<Float32Type>().unary::<_, Int32Type>(|v| v as i32)),
        (DataType::Float64, DataType::Int64) => Arc::new(arr.as_primitive::<Float64Type>().unary::<_, Int64Type>(|v| v as i64)),
        (DataType::Float32, DataType::Int64) => Arc::new(arr.as_primitive::<Float32Type>().unary::<_, Int64Type>(|v| v as i64)),
        _ => return arrow::compute::cast(arr, dt).ok(),
    };
    Some(out)
}

/// Convert `mzdata`'s [`BinaryDataArrayType`] to `arrow`'s [`DataType`]
pub const fn array_to_arrow_type(dtype: BinaryDataArrayType) -> DataType {
    match dtype {
        BinaryDataArrayType::Unknown => DataType::UInt8,
        BinaryDataArrayType::Float64 => DataType::Float64,
        BinaryDataArrayType::Float32 => DataType::Float32,
        BinaryDataArrayType::Int64 => DataType::Int64,
        BinaryDataArrayType::Int32 => DataType::Int32,
        BinaryDataArrayType::ASCII => DataType::LargeBinary,
    }
}

/// Convert a [`BinaryArrayMap`] to a collection of `arrow`  [`FieldRef`] and [`ArrayRef`] with
/// arrays not covered by `schema` are spilled over as [`AuxiliaryArray`] instances.
pub fn array_map_to_schema_arrays_and_excess(
    context: BufferContext,
    array_map: &BinaryArrayMap,
    primary_array_len: usize,
    source_index: u64,
    source_time: Option<f64>,
    schema: Option<&Fields>,
    overrides: &BufferOverrideTable,
) -> Result<(Fields, Vec<ArrayRef>, Vec<AuxiliaryArray>), ArrayRetrievalError> {
    let mut fields = Vec::new();
    let mut arrays = Vec::new();
    let mut auxiliary = Vec::new();

    fields.push(context.index_field());
    let index_array = Arc::new(UInt64Array::from_value(source_index, primary_array_len));
    arrays.push(index_array as ArrayRef);
    if let Some(source_time) = source_time {
        fields.push(context.time_field());
        arrays.push(Arc::new(Float64Array::from_value(
            source_time,
            primary_array_len,
        )));
    }

    for (_, v) in array_map.iter() {
        let buffer_name = BufferName::from_data_array(context, v)
            .with_sorting_rank((*v.name() == context.default_sorted_array()).then_some(1));
        let buffer_name = overrides.map(&buffer_name);

        let mut fieldref = buffer_name.to_field();
        if let Some(schema) = schema {
            // The schema's main-axis field is named by its PRIMARY variant (no dtype suffix, e.g.
            // `tof_index`), while a freshly derived BufferName carries the suffix (`tof_index_i32`).
            // Try the direct name first, then the primary-stripped name, so a nonstandard main-axis
            // column (m/z replaced by an integer `tof`/`tof_index`) matches its schema field instead
            // of spilling to auxiliary.
            let primary_name = buffer_name
                .clone()
                .with_priority(Some(crate::buffer_descriptors::BufferPriority::Primary))
                .to_string();
            // VENDORED PATCH (mzPeakConverter, Draft 6): a chromatogram array goes into a column of
            // its own unit only — the exact name, else a column of the same array type and unit (a
            // precision twin) — and to `auxiliary_arrays`, in its unit, when there is none. Matched
            // by its primary name, an intensity in counts per second was written into the detector-
            // counts `intensity` column and read back as counts.
            let matched = if matches!(context, BufferContext::Chromatogram) {
                let meta = |f: &arrow::datatypes::FieldRef, key: &str| f.metadata().get(key).cloned();
                let same_kind = |c: &&arrow::datatypes::FieldRef| {
                    ["array_accession", "unit", "buffer_format"].iter().all(|k| meta(c, k) == meta(&fieldref, k))
                };
                schema.iter().find(|c| c.name() == fieldref.name()).or_else(|| schema.iter().find(same_kind))
            } else {
                schema
                    .iter()
                    .find(|c| c.name() == fieldref.name() || *c.name() == primary_name)
            };
            match matched {
                Some(field) => {
                    // Adopt the schema field (carries the primary name + any custom metadata such as
                    // `mzpeak:transform_params`) so the written column name matches the declared one.
                    fieldref = field.clone();
                }
                None => {
                    log::trace!(
                        "{fieldref:?} |\n{buffer_name:?}\ndid not map to schema\n{schema:#?}\nwith overrides\n{overrides:#?}"
                    );
                    auxiliary.push(AuxiliaryArray::from_data_array(v)?);
                    continue;
                }
            }
        }

        if v.data_len()? != primary_array_len {
            auxiliary.push(AuxiliaryArray::from_data_array(v)?);
            continue;
        }

        fields.push(fieldref.clone());

        let mut array: ArrayRef = data_array_to_arrow_array(&buffer_name, v)?;
        // #2 (precision coercion): a source spectrum may encode a logical array at a different
        // precision than the facet's single column for that array (e.g. f64 intensity from an
        // undecoded raw-centroid spectrum, while the column is the f32 primary). Coerce the built
        // array to the adopted column's dtype so it lands in the one canonical column instead of
        // failing record-batch assembly. Widening (f32->f64 m/z) is lossless; narrowing to the
        // format's convention precision (f64->f32 intensity) matches the declared column type.
        if array.data_type() != fieldref.data_type() {
            array = cast_saturating(&array, fieldref.data_type()).unwrap_or(array);
        }

        arrays.push(array);
    }
    Ok((fields.into(), arrays, auxiliary))
}

/// Convert a [`BinaryArrayMap`] to a collection of `arrow`  [`FieldRef`] and [`ArrayRef`].
pub fn array_map_to_schema_arrays(
    context: BufferContext,
    array_map: &BinaryArrayMap,
    primary_array_len: usize,
    source_index: u64,
    source_time: Option<f64>,
    overrides: &BufferOverrideTable,
) -> Result<(Fields, Vec<ArrayRef>), ArrayRetrievalError> {
    let (fields, arrays, _aux) = array_map_to_schema_arrays_and_excess(
        context,
        array_map,
        primary_array_len,
        source_index,
        source_time,
        None,
        overrides,
    )?;
    return Ok((fields, arrays));
}

/// Convert a peak list to a collection of Arrow Arrays
///
/// An Arrow equivalent to [`mzdata::spectrum::bindata::BuildArrayMapFrom`]
pub trait ToMzPeakDataSeries: Sized + BuildArrayMapFrom {
    /// Get the definition of Arrow arrays that this will be stored as for populating
    /// the schema
    fn to_fields() -> Fields;

    /// Construct a collection of Arrow arrays from the specified peak list
    fn to_arrays(
        spectrum_index: u64,
        spectrum_time: Option<f64>,
        peaks: &[Self],
        overrides: &BufferOverrideTable,
    ) -> (Fields, Vec<ArrayRef>);
}

pub const MZ_ARRAY: BufferName = BufferName::new(
    BufferContext::Spectrum,
    ArrayType::MZArray,
    BinaryDataArrayType::Float64,
)
.with_unit(Unit::MZ)
.with_sorting_rank(Some(1));

pub const WAVELENGTH_ARRAY: BufferName = BufferName::new(
    BufferContext::WavelengthSpectrum,
    ArrayType::WavelengthArray,
    BinaryDataArrayType::Float32,
)
.with_unit(Unit::Nanometer)
.with_sorting_rank(Some(1));

pub const TIME_ARRAY: BufferName = BufferName::new(
    BufferContext::Chromatogram,
    ArrayType::TimeArray,
    BinaryDataArrayType::Float64,
)
.with_unit(Unit::Minute)
.with_sorting_rank(Some(1));

pub const INTENSITY_ARRAY: BufferName = BufferName::new(
    BufferContext::Spectrum,
    ArrayType::IntensityArray,
    BinaryDataArrayType::Float32,
)
.with_unit(Unit::DetectorCounts);

pub const CHARGE_ARRAY: BufferName = BufferName::new(
    BufferContext::Spectrum,
    ArrayType::ChargeArray,
    BinaryDataArrayType::Int32,
);

impl ToMzPeakDataSeries for CentroidPeak {
    fn to_fields() -> Fields {
        vec![
            BufferContext::Spectrum.index_field(),
            MZ_ARRAY.to_field(),
            INTENSITY_ARRAY.to_field(),
        ]
        .into()
    }

    fn to_arrays(
        spectrum_index: u64,
        spectrum_time: Option<f64>,
        peaks: &[Self],
        overrides: &BufferOverrideTable,
    ) -> (Fields, Vec<ArrayRef>) {
        let map = BuildArrayMapFrom::as_arrays(peaks);
        array_map_to_schema_arrays(
            BufferContext::Spectrum,
            &map,
            peaks.len(),
            spectrum_index,
            spectrum_time,
            overrides,
        )
        .unwrap()
    }
}

impl ToMzPeakDataSeries for IonMobilityAwareCentroidPeak {
    fn to_fields() -> Fields {
        vec![
            BufferContext::Spectrum.index_field(),
            MZ_ARRAY.to_field(),
            INTENSITY_ARRAY.to_field(),
            BufferName::new(
                BufferContext::Spectrum,
                ArrayType::IonMobilityArray,
                BinaryDataArrayType::Float64,
            )
            .to_field(),
        ]
        .into()
    }

    fn to_arrays(
        spectrum_index: u64,
        spectrum_time: Option<f64>,
        peaks: &[Self],
        overrides: &BufferOverrideTable,
    ) -> (Fields, Vec<ArrayRef>) {
        let map = BuildArrayMapFrom::as_arrays(peaks);
        array_map_to_schema_arrays(
            BufferContext::Spectrum,
            &map,
            peaks.len(),
            spectrum_index,
            spectrum_time,
            overrides,
        )
        .unwrap()
    }
}

impl ToMzPeakDataSeries for DeconvolutedPeak {
    fn to_fields() -> Fields {
        vec![
            BufferContext::Spectrum.index_field(),
            MZ_ARRAY.to_field(),
            INTENSITY_ARRAY.to_field(),
            CHARGE_ARRAY.to_field(),
        ]
        .into()
    }

    fn to_arrays(
        spectrum_index: u64,
        spectrum_time: Option<f64>,
        peaks: &[Self],
        overrides: &BufferOverrideTable,
    ) -> (Fields, Vec<ArrayRef>) {
        let map = BuildArrayMapFrom::as_arrays(peaks);
        array_map_to_schema_arrays(
            BufferContext::Spectrum,
            &map,
            peaks.len(),
            spectrum_index,
            spectrum_time,
            overrides,
        )
        .unwrap()
    }
}

impl ToMzPeakDataSeries for IonMobilityAwareDeconvolutedPeak {
    fn to_fields() -> Fields {
        vec![
            BufferContext::Spectrum.index_field(),
            MZ_ARRAY.to_field(),
            INTENSITY_ARRAY.to_field(),
            BufferName::new(
                BufferContext::Spectrum,
                ArrayType::IonMobilityArray,
                BinaryDataArrayType::Float64,
            )
            .to_field(),
            CHARGE_ARRAY.to_field(),
        ]
        .into()
    }

    fn to_arrays(
        spectrum_index: u64,
        spectrum_time: Option<f64>,
        peaks: &[Self],
        overrides: &BufferOverrideTable,
    ) -> (Fields, Vec<ArrayRef>) {
        let map = BuildArrayMapFrom::as_arrays(peaks);
        array_map_to_schema_arrays(
            BufferContext::Spectrum,
            &map,
            peaks.len(),
            spectrum_index,
            spectrum_time,
            overrides,
        )
        .unwrap()
    }
}

pub const INTENSITY_UNITS: [Unit; 12] = [
    Unit::Unknown,
    Unit::DetectorCounts,
    Unit::PercentBasePeak,
    Unit::PercentBasePeakTimes100,
    Unit::AbsorbanceUnit,
    Unit::CountsPerSecond,
    Unit::Pascal,
    Unit::Percent,
    Unit::Psi,
    Unit::Kelvin,
    Unit::MicrolitersPerMinute,
    Unit::Celsius,
];

pub const ION_MOBILITY_UNITS: [Unit; 4] = [
    Unit::Unknown,
    Unit::Millisecond,
    Unit::VoltSecondPerSquareCentimeter,
    Unit::Volt,
];

pub const ION_MOBILITY_ARRAY_TYPES: [ArrayType; 10] = [
    ArrayType::RawDriftTimeArray,
    ArrayType::RawIonMobilityArray,
    ArrayType::RawInverseReducedIonMobilityArray,
    ArrayType::MeanInverseReducedIonMobilityArray,
    ArrayType::MeanIonMobilityArray,
    ArrayType::MeanDriftTimeArray,
    ArrayType::DeconvolutedDriftTimeArray,
    ArrayType::DeconvolutedInverseReducedIonMobilityArray,
    ArrayType::DeconvolutedIonMobilityArray,
    ArrayType::IonMobilityArray,
];

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_complex_peaks() {
        assert_eq!(DeconvolutedPeak::to_fields().len(), 4);

        let (fields, arrays) = DeconvolutedPeak::to_arrays(
            0,
            Some(0.32),
            &[DeconvolutedPeak::new(602.1, 12053.67, 2, 0)],
            &BufferOverrideTable::default(),
        );

        assert_eq!(fields.len(), 5);

        for arr in arrays.iter() {
            assert_eq!(arr.len(), 1);
        }

        assert_eq!(IonMobilityAwareCentroidPeak::to_fields().len(), 4);

        let (fields, arrays) = IonMobilityAwareCentroidPeak::to_arrays(
            0,
            Some(0.32),
            &[IonMobilityAwareCentroidPeak::new(602.1, 32.0, 12053.67, 0)],
            &BufferOverrideTable::default(),
        );

        assert_eq!(fields.len(), 5);

        for arr in arrays.iter() {
            assert_eq!(arr.len(), 1);
        }

        assert_eq!(IonMobilityAwareDeconvolutedPeak::to_fields().len(), 5);

        let (fields, arrays) = IonMobilityAwareDeconvolutedPeak::to_arrays(
            0,
            Some(0.32),
            &[IonMobilityAwareDeconvolutedPeak::new(
                602.1, 32.0, 2, 12053.67, 0,
            )],
            &BufferOverrideTable::default(),
        );

        assert_eq!(fields.len(), 6);

        for arr in arrays.iter() {
            assert_eq!(arr.len(), 1);
        }
    }
}
