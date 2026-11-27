use std::io;
use std::collections::{HashMap, HashSet};
use std::ops::AddAssign;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayBuilder, ArrayRef, ArrowPrimitiveType, AsArray, Float32Array, Float32Builder,
    Float64Array, Float64Builder, Int32Array, Int32Builder, Int64Array, Int64Builder,
    LargeListBuilder, LargeStringArray, LargeStringBuilder, PrimitiveArray, StructArray,
    StructBuilder, UInt8Array, UInt8Builder, UInt16Builder, UInt32Builder,
    UInt64Array, UInt64Builder,
};
use arrow::compute::kernels::nullif;
use arrow::datatypes::{
    DataType, Field, Fields, Float32Type, Float64Type, Int32Type, Int64Type, Schema, UInt8Type,
    UInt16Type, UInt32Type,
};
use itertools::Itertools;
use mzdata::params::CURIE;
use mzdata::prelude::ByteArrayView;
use mzdata::spectrum::{
    ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray, bindata::ArrayRetrievalError,
};

use bytemuck::Pod;

use num_traits::{Float, NumCast, ToPrimitive};

use crate::buffer_descriptors::{BufferOverrideTable, BufferPriority};
use crate::filter::{delta_decode_integer, delta_encode_integer};
use crate::grid::{GridEncoding, GridModelLike, GridPolicy, GridPolicyTable};
use crate::writer::StructVisitor;
use crate::{
    buffer_descriptors::BufferTransform,
    filter::{
        _skip_zero_runs_gen, RegressionDeltaModel, fill_nulls_for, is_zero_pair_mask,
        null_chunk_every_k, null_delta_decode, null_delta_encode,
    },
    peak_series::{
        BufferContext, BufferFormat, BufferName, array_to_arrow_type, data_array_to_arrow_array,
    },
    spectrum::AuxiliaryArray,
    writer::{CURIEBuilder, VisitorBase},
};

/// Integer counterpart of [`delta_decode`], for chunked layouts whose main axis is an integer array
/// (the timsTOF `tof` axis). Kept separate because [`delta_decode`] is bound to `Float`.
///
/// Mirrors the same contract: `start_value` is the chunk's excluded first point (from `chunk_start`)
/// and the returned count includes it.
pub fn delta_decode_int(it: &[i32], start_value: i32, accumulator: &mut DataArray) -> usize {
    let mut state = start_value;
    accumulator.push(state).unwrap();
    for val in it.iter().copied() {
        state += val;
        accumulator.push(state).unwrap();
    }
    it.len() + 1
}

pub fn delta_decode<T: Float + Pod + AddAssign>(
    it: &[T],
    start_value: T,
    accumulator: &mut DataArray,
) -> usize {
    let mut state = start_value;
    accumulator.push(state).unwrap();
    for val in it.iter().copied() {
        state += val;
        accumulator.push(state).unwrap();
    }
    it.len() + 1
}

pub const NO_COMPRESSION: CURIE = mzdata::curie!(MS:1000576);
pub const DELTA_ENCODE: CURIE = mzdata::curie!(MS:1003089);
pub const NUMPRESS_LINEAR: CURIE = mzdata::curie!(MS:1002312);
pub const NUMPRESS_SLOF: CURIE = mzdata::curie!(MS:1002314);
pub const GRID_ENCODING: CURIE = crate::buffer_descriptors::GRID_ENCODING;

/// Different methods for encoding chunks along a coordinate dimension
#[derive(Clone, Debug, PartialEq)]
pub enum ChunkingStrategy {
    /// Values are encoded as-is without any transformation. While this doesn't have any compression
    /// benefits, it provides compatibility for sparse data. The start and end values are included in
    /// the encoded data.
    Basic { chunk_size: f64 },
    /// Values are stored as deltas w.r.t. previous values. The first value stored is w.r.t. to the chunk
    /// starting value, but the starting value is not encoded in the chunk values array itself. Decoding
    /// of the chunk values requires the chunk start value be read from the chunk metadata.
    Delta { chunk_size: f64 },
    /// Values are stored using MS-Numpress linear compression. The entire chunk is encoded in a byte buffer
    /// which may not align with a multi-byte value type and must be stored in a dedicated byte array. The
    /// start and end values are included in the encoded chunk as well as the chunk metadata.
    NumpressLinear { chunk_size: f64 },
    Grid {
        chunk_size: f64,
        grid: Option<GridEncoding>,
    },
}

impl ChunkingStrategy {
    /// Convert the chunking stategy to a CURIE
    pub const fn as_curie(&self) -> CURIE {
        match self {
            Self::Basic { chunk_size: _ } => NO_COMPRESSION,
            Self::Delta { chunk_size: _ } => DELTA_ENCODE,
            Self::NumpressLinear { chunk_size: _ } => NUMPRESS_LINEAR,
            Self::Grid {
                chunk_size: _,
                grid: _,
            } => GRID_ENCODING,
        }
    }

    pub const fn as_delta(&self) -> Self {
        Self::Delta {
            chunk_size: self.chunk_size(),
        }
    }

    pub const fn basic(&self) -> Self {
        Self::Basic {
            chunk_size: self.chunk_size(),
        }
    }

    pub const fn is_grid(&self) -> bool {
        matches!(
            self,
            Self::Grid {
                chunk_size: _,
                grid: _
            }
        )
    }

    pub const fn has_grid(&self) -> bool {
        match self {
            Self::Grid {
                chunk_size: _,
                grid,
            } => grid.is_some(),
            _ => false,
        }
    }

    pub const fn grid(&self) -> Option<&GridEncoding> {
        match self {
            Self::Grid {
                chunk_size: _,
                grid,
            } => grid.as_ref(),
            _ => None,
        }
    }

    pub const fn with_grid(&self, grid: Option<GridEncoding>) -> Self {
        Self::Grid {
            chunk_size: self.chunk_size(),
            grid,
        }
    }

    /// Given the name of the main axis for this chunk, generate all extra [`arrow::datatypes::Field`]
    /// instances needed to populate the schema to include this chunk type.
    pub fn extra_arrays(&self, main_axis_name: &BufferName) -> Vec<Field> {
        let name = main_axis_name.clone().with_sorting_rank(None);
        match self {
            ChunkingStrategy::Basic { chunk_size: _ } => vec![],
            ChunkingStrategy::Delta { chunk_size: _ } => vec![],
            ChunkingStrategy::NumpressLinear { chunk_size: _ } => {
                let name = name.with_format(BufferFormat::ChunkTransform)
                    .with_transform(Some(BufferTransform::NumpressLinear));

                let bytes = Field::new(
                    name.to_string(),
                    DataType::LargeList(Arc::new(Field::new("item", DataType::UInt8, false))),
                    true,
                )
                .with_metadata(name.as_field_metadata());
                vec![bytes]
            }
            ChunkingStrategy::Grid {
                chunk_size: _,
                grid: _,
            } => {
                vec![
                    BufferTransformEncoder(BufferTransform::GridEncoding, None)
                        .to_field(&name),
                ]
            }
        }
    }

    /// Encode any extra data arrays from this [`ArrowArrayChunk`] beyond the `chunk_values` array.
    ///
    /// This exists primarily to serve `Numpress` encoding right now, but future encodings might need
    /// it too.
    pub fn encode_extra_arrow(
        &self,
        main_axis_name: &BufferName,
        chunk: &ArrowArrayChunk,
        chunk_builder: &mut StructBuilder,
        schema: &Schema,
        visited: &mut HashSet<usize>,
    ) {
        match self {
            ChunkingStrategy::Basic { chunk_size: _ } => {}
            ChunkingStrategy::Delta { chunk_size: _ } => {}
            ChunkingStrategy::NumpressLinear { chunk_size: _ } => {
                let fields = self.extra_arrays(main_axis_name);
                let byte_col = &fields[0];
                let idx = schema
                    .fields()
                    .iter()
                    .position(|p| p.name() == byte_col.name())
                    .unwrap();

                if visited.contains(&idx) {
                    return;
                }
                visited.insert(idx);

                let b: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                    chunk_builder.field_builder(idx).unwrap();
                let inner = b
                    .values()
                    .as_any_mut()
                    .downcast_mut::<UInt8Builder>()
                    .unwrap();
                if matches!(chunk.chunk_encoding, Self::NumpressLinear { chunk_size: _ }) {
                    let bytes: &UInt8Array = chunk.chunk_values.as_primitive();
                    inner.extend(bytes);
                    b.append(true);
                } else {
                    b.append_null();
                }
            }
            ChunkingStrategy::Grid {
                chunk_size: _,
                grid: _,
            } => {
                let fields = self.extra_arrays(main_axis_name);
                let grid_col = &fields[0];
                let idx = schema
                    .fields()
                    .iter()
                    .position(|p| p.name() == grid_col.name())
                    .unwrap();

                if visited.contains(&idx) {
                    return;
                }
                visited.insert(idx);
                let b: &mut StructBuilder = chunk_builder.field_builder(idx).unwrap();
                if chunk.chunk_encoding.is_grid() {
                    let encoded = chunk.chunk_values.as_struct();
                    let indices_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(2).unwrap();
                    let indices_values_builder: &mut UInt32Builder = indices_builder
                        .values()
                        .as_any_mut()
                        .downcast_mut()
                        .unwrap();
                    let indices = encoded.column(2).as_list::<i64>();
                    indices_values_builder
                        .append_array(indices.value(0).as_primitive::<UInt32Type>());
                    indices_builder.append(true);

                    let parameters_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(1).unwrap();
                    let parameters_values_builder: &mut Float64Builder = parameters_builder
                        .values()
                        .as_any_mut()
                        .downcast_mut()
                        .unwrap();
                    let parameters = encoded.column(1).as_list::<i64>();
                    parameters_values_builder
                        .append_array(parameters.value(0).as_primitive::<Float64Type>());
                    parameters_builder.append(true);

                    let grid_type_builder: &mut LargeStringBuilder = b.field_builder(0).unwrap();
                    let grid_type = encoded.column(0).as_string::<i64>();
                    grid_type_builder.append_value(grid_type.value(0));

                    b.append(true);
                } else {
                    let grid_type_builder: &mut LargeStringBuilder = b.field_builder(0).unwrap();
                    grid_type_builder.append_null();

                    let parameters_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(1).unwrap();
                    parameters_builder.append_null();

                    let indices_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(2).unwrap();
                    indices_builder.append_null();

                    b.append_null();
                }
            }
        }
    }

    /// Get the step size along the main axis for the chunking strategy
    pub const fn chunk_size(&self) -> f64 {
        match self {
            ChunkingStrategy::Basic { chunk_size } => *chunk_size,
            ChunkingStrategy::Delta { chunk_size } => *chunk_size,
            ChunkingStrategy::NumpressLinear { chunk_size } => *chunk_size,
            ChunkingStrategy::Grid {
                chunk_size,
                grid: _,
            } => *chunk_size,
        }
    }

    /// Encode a chunk of an [`PrimitiveArray`] into minimal chunk start, end, and chunk values.
    ///
    /// Assumes the provided `array` has already been cut as a chunk of the desired width.
    ///
    /// # Note
    /// The array must contain at least one valid value. Numpress and grid require an
    /// array without nulls so that every coordinate retains its parallel sample.
    pub fn encode_arrow<T: ArrowPrimitiveType>(
        &self,
        array: &PrimitiveArray<T>,
    ) -> (f64, f64, ArrayRef)
    where
        T::Native: Float,
        PrimitiveArray<T>: From<Vec<Option<T::Native>>>,
    {
        // VENDORED PATCH (mzML2mzPeak backlog 999.19; W3 chunk_bounds_spectra_data + W5
        // chunk_bounds_chromatograms_data; group upstreaming with 999.1). The original computed
        // `start` and `end` from a SINGLE iterator: `it.next()` consumed the first non-null value,
        // then `it.next_back()` read the back of the REMAINING iterator. For a chunk that reduces to
        // one non-null value the iterator was already empty after `next()`, so `end` fell through to
        // 0.0 — yielding `chunk_start > chunk_end (= 0)` and the validator's "chunk start > end".
        // Read start and end from two INDEPENDENT iterators so a single-point chunk gives end == start.
        // The reader now distinguishes "absent chunk" from "chunk at coordinate zero" by the bounds'
        // NULL MASK, not by their value, so this encoder must never be handed an empty or all-null
        // array: it would emit non-null 0.0/0.0 bounds that the reader would materialise as a
        // phantom point at zero. Callers only ever pass non-empty ranges (the chunk step generators
        // never emit an empty range), so this is a contract check, not a runtime branch.
        debug_assert!(
            array.iter().flatten().next().is_some(),
            "encode_arrow requires at least one non-null value; an empty chunk must not be emitted"
        );
        let start: f64 = array
            .iter()
            .flatten()
            .next()
            .map(|v| v.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
        let end: f64 = array
            .iter()
            .flatten()
            .next_back()
            .map(|v| v.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
        match self {
            ChunkingStrategy::Basic { chunk_size: _ } => (
                start,
                end,
                Arc::new(array.slice(1, array.len().saturating_sub(1)).clone()),
            ),
            ChunkingStrategy::Delta { chunk_size: _ } => {
                let deltas = null_delta_encode(array);
                let start_value = <T::Native as NumCast>::from(start).unwrap();
                let mut previous = start_value;
                let mut decoded_end = start_value;
                for delta in deltas.iter() {
                    if let Some(delta) = delta {
                        previous = delta + previous;
                        decoded_end = previous;
                    } else {
                        previous = <T::Native as num_traits::Zero>::zero();
                    }
                }
                (start, decoded_end.to_f64().unwrap(), Arc::new(deltas))
            }
            ChunkingStrategy::NumpressLinear { chunk_size: _ } => {
                assert_eq!(array.null_count(), 0, "Numpress cannot encode null coordinates");
                let converted;
                let values = if let Some(array) = array.as_any().downcast_ref::<Float64Array>() {
                    array.values().as_ref()
                } else {
                    converted = array.values().iter().map(|v| v.to_f64().unwrap()).collect::<Vec<_>>();
                    &converted
                };
                let scaling = numpress_rs::optimal_scaling(values);
                let scaling = if scaling.is_finite() && scaling > 0.0 { scaling } else { 1.0 };
                let bytes = numpress_rs::numpress_compress(values, scaling).unwrap();
                let decoded = numpress_rs::numpress_decompress(&bytes).unwrap();
                let stored = |v| <T::Native as NumCast>::from(v).unwrap().to_f64().unwrap();
                (stored(decoded[0]), stored(decoded[decoded.len() - 1]), Arc::new(UInt8Array::from(bytes)))
            }
            ChunkingStrategy::Grid {
                chunk_size: _,
                grid,
            } => {
                assert_eq!(array.null_count(), 0, "grid encoding cannot encode null coordinates");
                let grid = grid.as_ref().unwrap();
                let part =
                    BufferTransformEncoder::encode_grid::<T>(array, grid, DataType::UInt32, true);
                let stored = |v| <T::Native as NumCast>::from(grid.from_index(grid.to_index(v))).unwrap().to_f64().unwrap();
                (stored(start), stored(end), part)
            }
        }
    }

    /// Decode the encoded main axis of a chunk into a [`DataArray`].
    ///
    /// Requires the `start_value` of the chunk to provide context.
    ///
    /// ## Warning
    /// If the [`DataArray`] stored type is not bit-level compatible
    /// with the data type that `array` contains or is decoded into,
    /// the data will be meaningless.
    pub fn decode_arrow(
        &self,
        array: &ArrayRef,
        start_value: f64,
        end_value: f64,
        accumulator: &mut DataArray,
        delta_model: Option<&RegressionDeltaModel<f64>>,
    ) -> usize {
        // A chunk's bounds must be ordered. A violation means a corrupt or mis-encoded archive; warn
        // rather than silently decoding from a nonsense start.
        if start_value > end_value {
            log::error!(
                "chunk bounds are inverted (start {start_value} > end {end_value}); \
                 the archive is malformed and this chunk will decode incorrectly"
            );
        }
        // NOTE: there used to be an early `return 0` here when `start_value == end_value == 0.0`,
        // standing in for "this chunk row is absent". It also discarded any REAL chunk whose single
        // point sits at coordinate zero — TOF bin 0 exists in timsTOF data, so a small `--chunk-size`
        // produced a chunk that decoded to nothing while its intensity/mobility arrays kept their
        // entries. Absence is now detected from the bounds' null mask by the caller.
        macro_rules! decode_delta {
            ($array:ident, $dtype:ty, $native:ty, $debug:literal) => {{
                let it = $array.as_primitive::<$dtype>();
                if it.null_count() > 0 {
                    let decoded = null_delta_decode(it, start_value as $native);
                    if let Some(delta_model) = delta_model {
                        let values = fill_nulls_for(&decoded, delta_model);
                        accumulator.extend(&values).unwrap();
                        values.len()
                    } else {
                        log::debug!($debug);
                        accumulator.extend(decoded.values()).unwrap();
                        decoded.len()
                    }
                } else {
                    delta_decode(it.values(), start_value as $native, accumulator)
                }
            }};
        }

        match self {
            ChunkingStrategy::Basic { chunk_size: _ } => match array.data_type() {
                DataType::Float32 => {
                    let it = array.as_primitive::<Float32Type>();
                    if it.null_count() > 0 {
                        if let Some(model) = delta_model {
                            let it = fill_nulls_for(it, model);
                            accumulator.push(start_value as f32).unwrap();
                            accumulator.extend(&it).unwrap();
                        } else {
                            accumulator.push(start_value as f32).unwrap();
                            accumulator.extend(it.values()).unwrap();
                        }
                    } else {
                        accumulator.push(start_value as f32).unwrap();
                        accumulator.extend(it.values()).unwrap();
                    }
                    it.len() + 1
                }
                DataType::Float64 => {
                    let it = array.as_primitive::<Float64Type>();
                    if it.null_count() > 0 {
                        if let Some(model) = delta_model {
                            let it = fill_nulls_for(it, model);
                            accumulator.push(start_value as f64).unwrap();
                            accumulator.extend(&it).unwrap();
                        } else {
                            accumulator.push(start_value).unwrap();
                            accumulator.extend(it.values()).unwrap();
                        }
                    } else {
                        accumulator.push(start_value).unwrap();
                        accumulator.extend(it.values()).unwrap();
                    }
                    it.len() + 1
                }
                _ => panic!(
                    "Data type {:?} is not supported by basic decoding",
                    array.data_type()
                ),
            },
            ChunkingStrategy::Delta { chunk_size: _ } => match array.data_type() {
                DataType::Float32 => {
                    decode_delta!(
                        array,
                        Float32Type,
                        f32,
                        "f32 delta decoding contained nulls but no delta model provided"
                    )
                }
                DataType::Float64 => {
                    decode_delta!(
                        array,
                        Float64Type,
                        f64,
                        "f64 delta decoding contained nulls but no delta model provided"
                    )
                }
                // Integer main axis (timsTOF ims-compact `tof`). This path writes no nulls, so the
                // null-aware branch of `decode_delta!` has nothing to do here.
                DataType::Int32 => {
                    let it = array.as_primitive::<Int32Type>();
                    delta_decode_int(it.values(), start_value as i32, accumulator)
                }
                _ => panic!(
                    "Data type {:?} is not supported by chunk decoding",
                    array.data_type()
                ),
            },
            ChunkingStrategy::NumpressLinear { chunk_size: _ } => match array.data_type() {
                DataType::UInt8 => {
                    let it = array.as_primitive::<UInt8Type>();
                    let buf = it.values();
                    let raw = numpress_rs::numpress_decompress(buf).unwrap();
                    // Older writers could use zeros as null markers inside Numpress payloads.
                    let data = if let Some(model) = delta_model
                        && raw.iter().skip(1).take(raw.len().saturating_sub(2)).any(|v| *v == 0.0)
                    {
                        let marked: Float64Array = raw.iter().enumerate().map(|(i, &v)| {
                            (v != 0.0 || i == 0 || i + 1 == raw.len()).then_some(v)
                        }).collect();
                        fill_nulls_for(&marked, model)
                    } else {
                        raw
                    };
                    match accumulator.dtype() {
                        BinaryDataArrayType::Float64 => accumulator.extend(&data).unwrap(),
                        BinaryDataArrayType::Float32 => {
                            for &v in &data {
                                accumulator.push(v as f32).unwrap();
                            }
                        }
                        _ => unimplemented!(),
                    }
                    data.len()
                }
                _ => panic!(
                    "Data type {:?} is not supported by numpress linear decoding",
                    array.data_type()
                ),
            },
            ChunkingStrategy::Grid {
                chunk_size: _,
                grid: _,
            } => {
                let values = BufferTransformDecoder::grid_decode_at(array.as_struct(), 0, true);
                let values = values.as_primitive::<Float64Type>();
                match accumulator.dtype() {
                    BinaryDataArrayType::Float64 => {
                        accumulator.extend(&values.values()).unwrap();
                    }
                    BinaryDataArrayType::Float32 => {
                        for v in values.values() {
                            accumulator.push(*v as f32).unwrap();
                        }
                    }
                    _ => unimplemented!(),
                }
                values.len()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferTransformEncoder(BufferTransform, Option<GridEncoding>);

impl TryFrom<Option<BufferTransform>> for BufferTransformEncoder {
    type Error = <Self as TryFrom<BufferTransform>>::Error;

    fn try_from(value: Option<BufferTransform>) -> Result<Self, Self::Error> {
        match value {
            Some(value) => value.try_into(),
            None => Err(format!("Cannot convert from empty")),
        }
    }
}

impl From<GridEncoding> for BufferTransformEncoder {
    fn from(value: GridEncoding) -> Self {
        Self(BufferTransform::GridEncoding, Some(value))
    }
}

impl TryFrom<BufferTransform> for BufferTransformEncoder {
    type Error = String;

    fn try_from(value: BufferTransform) -> Result<Self, Self::Error> {
        match value {
            BufferTransform::NumpressLinear
            | BufferTransform::NumpressSLOF
            | BufferTransform::NumpressPIC => Ok(Self(value, None)),
            BufferTransform::NullInterpolate
            | BufferTransform::NullZero
            | BufferTransform::SqrtMzFromTof
            | BufferTransform::LinearMz => Err(format!("{value:?} does not have an encoder")),
            // This branch might change, depending upon context
            BufferTransform::GridEncoding => Ok(Self(value, None)),
        }
    }
}

impl BufferTransformEncoder {
    pub fn method(&self) -> &BufferTransform {
        &self.0
    }

    pub fn to_buffer_name(&self, buffer_name: &BufferName) -> BufferName {
        match self.0 {
            BufferTransform::NumpressLinear => todo!(),
            BufferTransform::NumpressSLOF
            | BufferTransform::NumpressPIC
            | BufferTransform::GridEncoding => buffer_name
                .clone()
                .with_format(BufferFormat::ChunkTransform)
                .with_transform(Some(self.0)),
            _ => unimplemented!("{:?} does not have a buffer name", self.0),
        }
    }

    pub fn to_field(&self, buffer_name: &BufferName) -> Field {
        let buffer_name = self.to_buffer_name(buffer_name);
        match self.0 {
            BufferTransform::NumpressLinear => todo!(),
            BufferTransform::NumpressSLOF | BufferTransform::NumpressPIC => {
                let meta = buffer_name.as_field_metadata();
                let bytes = Field::new(
                    buffer_name.to_string(),
                    DataType::LargeList(Arc::new(Field::new("item", DataType::UInt8, false))),
                    true,
                )
                .with_metadata(meta);
                bytes
            }
            BufferTransform::GridEncoding => {
                let meta = buffer_name.as_field_metadata();
                let fields = Self::grid_fields(DataType::UInt32);
                let group = DataType::Struct(fields.into());
                Field::new(buffer_name.to_string(), group, true).with_metadata(meta)
            }
            _ => unimplemented!("{:?} does not have a field conversion", self.0),
        }
    }

    pub fn visit_builder(
        &self,
        buffer_name: &BufferName,
        chunk: &ArrowArrayChunk,
        chunk_builder: &mut StructBuilder,
        schema: &Schema,
        visited: &mut HashSet<usize>,
    ) {
        // The buffer name's array is already the name of the field we want, we don't want to
        // use the full buffer name formatting again
        let f = self.to_field(buffer_name);
        let q = f.name();
        let idx = schema.fields().iter().position(|p| p.name() == q).unwrap();

        if visited.contains(&idx) {
            return;
        }
        visited.insert(idx);

        match self.0 {
            BufferTransform::NumpressPIC | BufferTransform::NumpressSLOF => {
                let b: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                    chunk_builder.field_builder(idx).unwrap();
                if let Some(chunk_segment) = chunk.arrays.get(buffer_name) {
                    let inner = b
                        .values()
                        .as_any_mut()
                        .downcast_mut::<UInt8Builder>()
                        .unwrap();
                    let bytes: &UInt8Array = chunk_segment.as_primitive();
                    inner.extend(bytes);
                    b.append(true);
                } else {
                    b.append_null();
                }
            }
            BufferTransform::GridEncoding => {
                let b: &mut StructBuilder = chunk_builder.field_builder(idx).unwrap();
                if let Some(chunk_segment) = chunk.arrays.get(buffer_name)  {
                    let encoded = chunk_segment.as_struct();
                    let indices_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(2).unwrap();
                    let indices_values_builder: &mut UInt32Builder = indices_builder
                        .values()
                        .as_any_mut()
                        .downcast_mut()
                        .unwrap();
                    let indices = encoded.column(2).as_list::<i64>();
                    indices_values_builder
                        .append_array(indices.value(0).as_primitive::<UInt32Type>());
                    indices_builder.append(true);

                    let parameters_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(1).unwrap();
                    let parameters_values_builder: &mut Float64Builder = parameters_builder
                        .values()
                        .as_any_mut()
                        .downcast_mut()
                        .unwrap();
                    let parameters = encoded.column(1).as_list::<i64>();
                    parameters_values_builder
                        .append_array(parameters.value(0).as_primitive::<Float64Type>());
                    parameters_builder.append(true);

                    let grid_type_builder: &mut LargeStringBuilder = b.field_builder(0).unwrap();
                    let grid_type = encoded.column(0).as_string::<i64>();
                    grid_type_builder.append_value(grid_type.value(0));

                    b.append(true);
                } else {
                    let grid_type_builder: &mut LargeStringBuilder = b.field_builder(0).unwrap();
                    grid_type_builder.append_null();

                    let parameters_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(1).unwrap();
                    parameters_builder.append_null();

                    let indices_builder: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                        b.field_builder(2).unwrap();
                    indices_builder.append_null();

                    b.append_null();
                }
            }
            _ => unimplemented!("Buffer transform {:?} is not implemented", self.0),
        }

    }

    pub fn grid_fields(index_type: DataType) -> Vec<Arc<Field>> {
        let indices = Field::new(
            "indices",
            DataType::LargeList(Arc::new(Field::new("item", index_type, false))),
            true,
        );

        let parameters = Field::new(
            "parameters",
            DataType::LargeList(Arc::new(Field::new("item", DataType::Float64, false))),
            true,
        );

        let grid_type = Field::new("grid_type", DataType::LargeUtf8, false);

        vec![Arc::new(grid_type), Arc::new(parameters), Arc::new(indices)]
    }

    fn encode_grid_inner<T: ArrowPrimitiveType, U: TryFrom<u32>>(
        values: &PrimitiveArray<T>,
        model: &GridEncoding,
    ) -> Vec<U>
    where
        T::Native: Float,
    {
        let mut indices = Vec::new();
        indices.reserve(values.len());
        for v in values.iter() {
            let v = v.and_then(|v| v.to_f64()).unwrap();
            match model.to_index(v).try_into() {
                Ok(i) => indices.push(i),
                Err(_) => panic!("Failed to convert grid index from {v} with {model:?}"),
            }
        }
        indices
    }

    pub fn encode_grid<T: ArrowPrimitiveType>(
        values: &PrimitiveArray<T>,
        model: &GridEncoding,
        index_type: DataType,
        delta_indices_sorted: bool,
    ) -> ArrayRef
    where
        T::Native: Float,
    {
        let indices = match &index_type {
            DataType::UInt32 => {
                let indices = Self::encode_grid_inner::<T, u32>(values, model);
                let indices = if delta_indices_sorted {
                    delta_encode_integer(&indices)
                } else {
                    indices
                };
                let mut builder =
                    LargeListBuilder::new(UInt32Builder::with_capacity(indices.len()))
                        .with_field(Field::new("item", index_type.clone(), false));
                builder.values().append_slice(&indices);
                builder.append(true);
                Arc::new(builder.finish())
            }
            DataType::UInt16 => {
                let indices = Self::encode_grid_inner::<T, u16>(values, model);
                let indices = if delta_indices_sorted {
                    delta_encode_integer(&indices)
                } else {
                    indices
                };
                let mut builder =
                    LargeListBuilder::new(UInt16Builder::with_capacity(indices.len()))
                        .with_field(Field::new("item", index_type.clone(), false));
                builder.values().append_slice(&indices);
                builder.append(true);
                Arc::new(builder.finish())
            }
            DataType::UInt8 => {
                let indices = Self::encode_grid_inner::<T, u8>(values, model);
                let indices = if delta_indices_sorted {
                    delta_encode_integer(&indices)
                } else {
                    indices
                };
                let mut builder = LargeListBuilder::new(UInt8Builder::with_capacity(indices.len()))
                    .with_field(Field::new("item", index_type.clone(), false));
                builder.values().append_slice(&indices);
                builder.append(true);
                Arc::new(builder.finish())
            }
            _ => unimplemented!(),
        };
        let parameters: Vec<_> = model.parameters(); //.into_iter().map(Some).collect();
        let mut parameters_builder =
            LargeListBuilder::new(Float64Builder::with_capacity(parameters.len()))
                .with_field(Field::new("item", DataType::Float64, false));
        parameters_builder.values().append_slice(&parameters);
        parameters_builder.append(true);
        let parameters = Arc::new(parameters_builder.finish());
        let grid_type = Arc::new(LargeStringArray::from_iter_values([model
            .grid_type()
            .to_string()]));
        let fields = Self::grid_fields(index_type);
        Arc::new(StructArray::new(
            fields.into(),
            vec![grid_type as ArrayRef, parameters, indices],
            None,
        ))
    }

    pub fn encode_arrow(&self, chunk_segment: &ArrayRef) -> ArrayRef {
        match self.0 {
            BufferTransform::NumpressLinear => todo!(),
            BufferTransform::NumpressPIC => {
                let mut bytes = Vec::new();
                if let Some(vals) = chunk_segment.as_primitive_opt::<Float32Type>() {
                    let vals = vals.values();
                    numpress_rs::encode_pic(&vals, &mut bytes).unwrap();
                } else if let Some(vals) = chunk_segment.as_primitive_opt::<Float64Type>() {
                    let vals = vals.values();
                    numpress_rs::encode_pic(&vals, &mut bytes).unwrap();
                } else {
                    todo!()
                }
                Arc::new(UInt8Array::from(bytes))
            }
            BufferTransform::NumpressSLOF => {
                let mut bytes = Vec::new();
                if let Some(vals) = chunk_segment.as_primitive_opt::<Float32Type>() {
                    let vals = vals.values();
                    let fp = numpress_rs::optimal_slof_fixed_point(&vals);
                    numpress_rs::encode_slof(&vals, &mut bytes, fp).unwrap();
                } else if let Some(vals) = chunk_segment.as_primitive_opt::<Float64Type>() {
                    let vals = vals.values();
                    let fp = numpress_rs::optimal_slof_fixed_point(&vals);
                    numpress_rs::encode_slof(&vals, &mut bytes, fp).unwrap();
                } else {
                    todo!()
                }
                let bytes = UInt8Array::from(bytes);
                Arc::new(bytes)
            }
            BufferTransform::GridEncoding => {
                let model = self
                    .1
                    .as_ref()
                    .expect("Attempted to encode a grid without providing a grid model");

                let encoded = if let Some(vals) = chunk_segment.as_primitive_opt::<Float32Type>() {
                    Self::encode_grid(vals, model, DataType::UInt32, false)
                } else if let Some(vals) = chunk_segment.as_primitive_opt::<Float64Type>() {
                    Self::encode_grid(vals, model, DataType::UInt32, false)
                } else {
                    unimplemented!("{:?} grid not yet supported", chunk_segment.data_type())
                };
                encoded
            }
            _ => unimplemented!("{:?} does not have an encoder", self.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferTransformDecoder(BufferTransform, Option<GridEncoding>);

impl From<GridEncoding> for BufferTransformDecoder {
    fn from(value: GridEncoding) -> Self {
        Self(BufferTransform::GridEncoding, Some(value))
    }
}

impl BufferTransformDecoder {
    pub fn method(&self) -> BufferTransform {
        self.0
    }

    pub fn grid_decode_at(array: &StructArray, i: usize, delta_indices_sorted: bool) -> ArrayRef {
        let (indices, grid) = Self::grid_model_at(array, i);
        Self::grid_decode_values(&indices, &grid, delta_indices_sorted)
    }

    /// Decode the main-axis grid only after checking its model against both stored bounds.
    /// A legacy correction is permitted only for the historical producer and independently
    /// verified endpoints. Explicit grids also receive a coarse consistency check.
    pub(crate) fn decode_main_grid(
        array: &StructArray,
        start: f64,
        end: f64,
        legacy_square_root: bool,
        accumulator: &mut DataArray,
    ) -> io::Result<usize> {
        let invalid = |msg: String| io::Error::new(io::ErrorKind::InvalidData, msg);
        let (indices, grid_type, parameters) = Self::grid_parts_at(array, 0)
            .ok_or_else(|| invalid("invalid main-axis grid struct".into()))?;
        let mut grid = GridEncoding::from_parameters(grid_type, parameters.values())
            .ok_or_else(|| invalid(format!("invalid main-axis grid model {grid_type}")))?;
        if !matches!(indices.data_type(), DataType::UInt8 | DataType::UInt16 | DataType::UInt32)
            || indices.null_count() != 0 || indices.is_empty()
        {
            return Err(invalid("invalid main-axis grid index list".into()));
        }
        let indices = arrow::compute::cast(&indices, &DataType::UInt32).map_err(io::Error::other)?;
        let indices = indices.as_primitive::<UInt32Type>();
        let first = indices.value(0);
        let last = indices.values().iter().try_fold(0u32, |sum, delta| sum.checked_add(*delta))
            .ok_or_else(|| invalid("main-axis grid delta indices overflow u32".into()))?;
        let matches_bound = |prediction: f64, bound: f64| {
            prediction.is_finite() && bound.is_finite()
                && (prediction - bound).abs() <= 1e-4 * bound.abs().max(1.0)
        };
        if !matches_bound(grid.from_index(first), start) || !matches_bound(grid.from_index(last), end) {
            let scale = if legacy_square_root && grid_type == crate::grid::SquareRootLinearGrid::ACCESSION {
                crate::grid::legacy_square_root_scale(parameters.values(), first, last, start, end)
            } else {
                None
            };
            let Some(scale) = scale else {
                return Err(invalid(format!(
                    "grid row's model {grid_type} {:?} decodes its endpoint indices {first}..{last} \
                     to {}..{}, which disagrees with the stored chunk bounds {start}..{end}. \
                     Re-convert the source file with a fixed writer",
                    parameters.values(), grid.from_index(first), grid.from_index(last),
                )));
            };
            grid = crate::grid::SquareRootLinearGrid::new(parameters.value(0), parameters.value(1), scale).into();
        }
        let mut index = 0;
        for delta in indices.values() {
            index += delta;
            let value = grid.from_index(index);
            match accumulator.dtype() {
                BinaryDataArrayType::Float64 => accumulator.push(value)?,
                BinaryDataArrayType::Float32 => accumulator.push(value as f32)?,
                other => return Err(invalid(format!("unsupported grid coordinate type {other:?}"))),
            }
        }
        Ok(indices.len())
    }

    fn grid_model_at(array: &StructArray, i: usize) -> (ArrayRef, GridEncoding) {
        let (indices, grid_type, parameters) = Self::grid_parts_at(array, i).unwrap();
        let grid = GridEncoding::from_parameters(grid_type, parameters.values()).unwrap();
        (indices, grid)
    }

    fn grid_parts_at(
        array: &StructArray,
        i: usize,
    ) -> Option<(ArrayRef, CURIE, Float64Array)> {
        if i >= array.len() || array.is_null(i) {
            return None;
        }
        let list = |key| {
            let array = array.column_by_name(key)?;
            if array.is_null(i) {
                return None;
            }
            array.as_list_opt::<i64>().map(|array| array.value(i))
                .or_else(|| array.as_list_opt::<i32>().map(|array| array.value(i)))
        };
        let grid_type = array.column_by_name("grid_type")?;
        if grid_type.is_null(i) {
            return None;
        }
        let grid_type = grid_type.as_string_opt::<i64>().map(|array| array.value(i))
            .or_else(|| grid_type.as_string_opt::<i32>().map(|array| array.value(i)))?;
        let grid_type = crate::param::parse_curie(grid_type).ok()?;
        let parameters = list("parameters")?;
        let parameters = parameters.as_primitive_opt::<Float64Type>()?;
        if parameters.null_count() > 0 {
            return None;
        }
        Some((list("indices")?, grid_type, parameters.clone()))
    }

    pub fn grid_decode_values(array: &ArrayRef, model: &GridEncoding, delta_indices_sorted: bool) -> ArrayRef {
        let mut values = Vec::new();
        values.reserve(array.len());

        macro_rules! map_index {
            ($indices:expr) => {
                for v in $indices {
                    values.push(model.from_index(*v as u32));
                }
            };
        }

        match array.data_type() {
            DataType::UInt32 => {
                let indices = array.as_primitive::<UInt32Type>();
                if delta_indices_sorted {
                    let decoded = delta_decode_integer(indices.values());
                    map_index!(&decoded)
                } else {
                    map_index!(indices.values())
                }
            }
            DataType::UInt16 => {
                let indices = array.as_primitive::<UInt16Type>();
                if delta_indices_sorted {
                    let decoded = delta_decode_integer(indices.values());
                    map_index!(&decoded)
                } else {
                    map_index!(indices.values())
                }
            }
            DataType::UInt8 => {
                let indices = array.as_primitive::<UInt8Type>();
                if delta_indices_sorted {
                    let decoded = delta_decode_integer(indices.values());
                    map_index!(&decoded)
                } else {
                    map_index!(indices.values())
                }
            }
            _ => unimplemented!(),
        }
        Arc::new(Float64Array::from(values))
    }

    pub fn decode(&self, buffer_name: &BufferName, array: &ArrayRef) -> ArrayRef {
        macro_rules! numpress_decoder {
            ($decoder:path) => {
                let data: &UInt8Array = array.as_primitive();
                match buffer_name.dtype {
                    BinaryDataArrayType::Float64 => {
                        let mut acc: Vec<f64> = Vec::new();
                        $decoder(data.values(), &mut acc).unwrap();
                        return Arc::new(Float64Array::from(acc));
                    }
                    BinaryDataArrayType::Float32 => {
                        let mut acc: Vec<f64> = Vec::new();
                        $decoder(data.values(), &mut acc).unwrap();
                        return Arc::new(Float32Array::from_iter_values(
                            acc.into_iter().map(|v| v as f32),
                        ));
                    }
                    BinaryDataArrayType::Int32 => {
                        let mut acc: Vec<f64> = Vec::new();
                        $decoder(data.values(), &mut acc).unwrap();
                        return Arc::new(Int32Array::from_iter_values(
                            acc.into_iter().map(|v| v as i32),
                        ));
                    }
                    BinaryDataArrayType::Int64 => {
                        let mut acc: Vec<f64> = Vec::new();
                        $decoder(data.values(), &mut acc).unwrap();
                        return Arc::new(Int64Array::from_iter_values(
                            acc.into_iter().map(|v| v as i64),
                        ));
                    }
                    _ => panic!("Cannot decode {:?} into {:?}", self.0, buffer_name.dtype),
                }
            };
        }
        match self.0 {
            BufferTransform::NumpressLinear => todo!(),
            BufferTransform::NumpressSLOF => {
                numpress_decoder!(numpress_rs::decode_slof);
            }
            BufferTransform::NumpressPIC => {
                numpress_decoder!(numpress_rs::decode_pic);
            }
            // A SECONDARY grid (e.g. ion mobility as TIMS scan numbers): indices stored as they are;
            // the main-axis grid is decoded by the chunk decoders' `GRID_ENCODING` arm, where the
            // row's bounds and delta coding apply. Upstream decodes row 0 only — what
            // `unpack_secondary_grid` wants per row — but the scan decoder (reader/chunk.rs) hands
            // the whole struct column in, so decode every non-null row and concatenate.
            BufferTransform::GridEncoding => {
                let rows = array.as_struct();
                let parts: Vec<ArrayRef> = (0..rows.len())
                    .filter(|&i| !rows.is_null(i))
                    .map(|i| Self::grid_decode_at(rows, i, false))
                    .collect();
                if parts.len() == 1 {
                    return parts.into_iter().next().unwrap();
                }
                let refs: Vec<&dyn Array> = parts.iter().map(|a| a.as_ref()).collect();
                return arrow::compute::concat(&refs)
                    .unwrap_or_else(|e| panic!("grid column {buffer_name}: {e}"));
            }
            _ => unimplemented!("{:?} does not have a decoder", self.0),
        }
    }
}

impl TryFrom<Option<BufferTransform>> for BufferTransformDecoder {
    type Error = <Self as TryFrom<BufferTransform>>::Error;

    fn try_from(value: Option<BufferTransform>) -> Result<Self, Self::Error> {
        match value {
            Some(value) => value.try_into(),
            None => Err(format!("Cannot convert from empty")),
        }
    }
}

impl TryFrom<BufferTransform> for BufferTransformDecoder {
    type Error = String;

    fn try_from(value: BufferTransform) -> Result<Self, Self::Error> {
        match value {
            BufferTransform::NumpressLinear
            | BufferTransform::NumpressSLOF
            | BufferTransform::NumpressPIC => Ok(Self(value, None)),
            BufferTransform::NullInterpolate
            | BufferTransform::NullZero
            | BufferTransform::SqrtMzFromTof
            | BufferTransform::LinearMz => Err(format!("{value:?} does not have a decoder")),
            BufferTransform::GridEncoding => Ok(Self(value, None)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArrowArrayChunk {
    /// The index of source entity
    pub series_index: u64,
    series_time: Option<f32>,
    /// The starting coordinate of the chunk axis
    pub chunk_start: f64,
    /// The ending coordinate of the chunk axis
    pub chunk_end: f64,
    /// The buffer name for the main axis of the chunk
    pub chunk_axis: BufferName,
    /// The array values of the chunk, encoded using [`Self::chunk_values`] as [`ChunkingStrategy`]
    pub chunk_values: ArrayRef,
    /// The chunk encoding strategy applied to [`Self::chunk_values`].
    pub chunk_encoding: ChunkingStrategy,
    /// The rest of the arrays of covering this chunk
    pub arrays: HashMap<BufferName, ArrayRef>,
}

/// Returns `true` if `array_type` denotes a SIGNAL array — m/z (MS:1000514),
/// intensity (MS:1000515), or a `tof` flight-time array (carried as the generic
/// non-standard data array MS:1000786 with the value `"tof"`).
///
/// Signal arrays MUST live in the spectra_data / spectra_peaks facet, never spilled
/// into `auxiliary_arrays` (which lands in spectra_metadata). Spilling one is a bug;
/// [`guard_not_signal_array`] catches it.
pub(crate) fn is_signal_array_type(array_type: &ArrayType) -> bool {
    match array_type {
        ArrayType::MZArray | ArrayType::IntensityArray => true,
        ArrayType::NonStandardDataArray { name } => name.as_ref().eq_ignore_ascii_case("tof"),
        _ => false,
    }
}

/// Structural guard for the auxiliary-array spill path: a signal array (m/z, intensity,
/// or `tof`) must never reach `auxiliary_arrays`. If it does, loudly log and trip a
/// `debug_assert!` so the bug is caught in tests/CI, but do NOT panic in release — we
/// don't want to abort an otherwise-good conversion in the field.
pub(crate) fn guard_not_signal_array(array_type: &ArrayType) {
    if is_signal_array_type(array_type) {
        log::error!(
            "BUG: signal array {array_type:?} is being spilled to auxiliary_arrays \
             (metadata facet); signal arrays must live in spectra_data/spectra_peaks"
        );
        debug_assert!(
            false,
            "signal array {array_type:?} must not be spilled to auxiliary_arrays"
        );
    }
}

/// GATED timsTOF ims-compact "chunked" layout (opt-in `--ims-chunked`). Carries the TOF→m/z model
/// coefficients so the chunker can split an INTEGER `tof` main axis on TRUE m/z bin boundaries
/// (`floor(mz / width)`, `mz = (a + b·tof)²`) and record each chunk's `chunk_start`/`chunk_end` as
/// the tight min/max **m/z** of the points it holds — making the facet m/z-page-prunable while
/// storing the lossless integer `tof` (delta-encoded within each chunk).
///
/// This is ONLY ever `Some` on the gated ims-chunked path; every other caller passes `None`, so the
/// default float m/z-axis chunking (all other formats) is byte-for-byte unaffected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TofMzBoundary {
    pub a: f64,
    pub b: f64,
}

impl TofMzBoundary {
    /// m/z = (a + b·tof)² — the same monotonic model used by the ims-compact reader.
    #[inline]
    pub fn mz(&self, tof: f64) -> f64 {
        let s = self.a + self.b * tof;
        s * s
    }
}

/// Split a sorted (ascending-`tof`) Int32 flight-time array into contiguous runs whose points fall
/// in the same m/z bin (`floor(mz / width)`). Empty bins are skipped implicitly (a run is created
/// only for the points actually present). Assumes a dense (non-null) `tof` array, which the
/// ims-compact writer always produces.
fn mz_boundary_steps(
    tof: &Int32Array,
    boundary: TofMzBoundary,
    width: f64,
) -> Vec<std::ops::Range<usize>> {
    let n = tof.len();
    if n == 0 {
        return Vec::new();
    }
    let bin = |t: i32| -> i64 { (boundary.mz(t as f64) / width).floor() as i64 };
    let mut steps = Vec::new();
    let mut start = 0usize;
    let mut cur = bin(tof.value(0));
    for i in 1..n {
        let bi = bin(tof.value(i));
        if bi != cur {
            steps.push(start..i);
            start = i;
            cur = bi;
        }
    }
    steps.push(start..n);
    steps
}

/// Encode a chunk's Int32 `tof` slice as increments from the previous point, with the FIRST point
/// excluded — it lives in `chunk_start`, which holds a main-axis (TOF) value. Reconstruction is a
/// cumulative sum seeded from `chunk_start`. A single-point chunk therefore yields an EMPTY values
/// list, which the reader must still decode into that one point. Assumes dense (non-null) input.
fn int32_chunk_delta(slice: &Int32Array) -> ArrayRef {
    // The first value is the chunk's reference point and lives in `chunk_start`, NOT in this array
    // (chunked-layout.md: "The start point is *excluded* from the chunk-values array"). So a chunk
    // of n points yields n-1 deltas, and the parallel secondary arrays keep all n.
    let n = slice.len();
    let mut out: Vec<i32> = Vec::with_capacity(n.saturating_sub(1));
    for i in 1..n {
        out.push(slice.value(i) - slice.value(i - 1));
    }
    Arc::new(Int32Array::from(out))
}

impl ArrowArrayChunk {
    /// A wrapper around [`Self::from_arrays`] and [`Self::to_struct_array`]
    ///
    /// See [`Self::from_arrays`] for parameter descriptions
    pub fn build(
        series_index: u64,
        series_time: Option<f32>,
        buffer_context: BufferContext,
        arrays: &BinaryArrayMap,
        encoding: &ChunkingStrategy,
        overrides: &BufferOverrideTable,
        drop_zero_intensity: bool,
        nullify_zero_intensity: bool,
        fields: &Fields,
        grid_policies: Option<&GridPolicyTable>,
    ) -> Result<(Option<StructArray>, Vec<AuxiliaryArray>, usize), ArrayRetrievalError> {
        Self::build_with_axis(
            series_index,
            series_time,
            buffer_context,
            arrays,
            encoding.clone(),
            overrides,
            drop_zero_intensity,
            nullify_zero_intensity,
            fields,
            None,
            None,
            grid_policies,
        )
    }

    /// Like [`Self::build`], but allows overriding the chunk main axis (default:
    /// `buffer_context.main_axis()`, i.e. m/z) and supplying a [`TofMzBoundary`] to chunk an
    /// integer `tof` axis on m/z bins. Both extra arguments are `None` on every non-ims-chunked
    /// caller, so default behavior is unchanged.
    pub fn build_with_axis(
        series_index: u64,
        series_time: Option<f32>,
        buffer_context: BufferContext,
        arrays: &BinaryArrayMap,
        encoding: ChunkingStrategy,
        overrides: &BufferOverrideTable,
        drop_zero_intensity: bool,
        nullify_zero_intensity: bool,
        fields: &Fields,
        main_axis_override: Option<BufferName>,
        mz_boundary: Option<TofMzBoundary>,
        grid_policies: Option<&GridPolicyTable>,
    ) -> Result<(Option<StructArray>, Vec<AuxiliaryArray>, usize), ArrayRetrievalError> {
        let main_axis = main_axis_override
            .unwrap_or_else(|| buffer_context.main_axis())
            .with_priority(Some(BufferPriority::Primary));
        let (chunks, auxiliary_arrays, n_pts) = ArrowArrayChunk::from_arrays(
            series_index,
            series_time,
            main_axis,
            &arrays,
            &encoding,
            overrides,
            drop_zero_intensity,
            nullify_zero_intensity,
            Some(fields),
            mz_boundary,
            grid_policies,
        )?;
        let chunks = if !chunks.is_empty() {
            let chunks = ArrowArrayChunk::to_struct_array(
                &chunks,
                buffer_context,
                &[
                    encoding.clone(),
                    ChunkingStrategy::Basic {
                        chunk_size: encoding.chunk_size(),
                    },
                ],
                series_time.is_some(),
            );
            Some(chunks)
        } else {
            None
        };
        Ok((chunks, auxiliary_arrays, n_pts))
    }

    /// Low level constructor for a single chunk record.
    ///
    /// Prefer [`ArrowArrayChunk::from_arrays`] for constructing a block of [`ArrowArrayChunk`]
    pub fn new(
        series_index: u64,
        series_time: Option<f32>,
        chunk_start: f64,
        chunk_end: f64,
        chunk_axis: BufferName,
        chunk_values: ArrayRef,
        chunk_encoding: ChunkingStrategy,
        arrays: HashMap<BufferName, ArrayRef>,
    ) -> Self {
        Self {
            series_index,
            series_time,
            chunk_start,
            chunk_end,
            chunk_axis,
            chunk_values,
            chunk_encoding,
            arrays,
        }
    }

    /// Convert a series of [`ArrowArrayChunk`] into a [`StructArray`]
    pub fn to_struct_array(
        chunks: &[Self],
        buffer_context: BufferContext,
        encodings: &[ChunkingStrategy],
        include_time: bool,
    ) -> StructArray {
        let this_schema = chunks[0].to_schema(buffer_context, encodings, include_time);
        let mut this_builder =
            StructBuilder::from_fields(this_schema.fields().clone(), chunks.len());

        this_builder.field_builders_mut()[4] =
            Box::new(CURIEBuilder::default()) as Box<dyn ArrayBuilder>;

        let time_index = if include_time {
            let q = buffer_context.time_field();
            let q = q.name();
            this_schema
                .fields()
                .iter()
                .position(|f| *f.name() == *q)
                .unwrap()
        } else {
            0
        };

        let mut visited: HashSet<usize> = HashSet::new();
        for chunk in chunks {
            let mut field_i = 0;
            visited.clear();
            let b = this_builder
                .field_builder::<UInt64Builder>(field_i)
                .unwrap();
            b.append_value(chunk.series_index);
            visited.insert(field_i);
            field_i += 1;
            for bound in [chunk.chunk_start, chunk.chunk_end] {
                match this_schema.field(field_i).data_type() {
                    DataType::Int32 => this_builder.field_builder::<Int32Builder>(field_i).unwrap().append_value(bound as i32),
                    DataType::Float32 => this_builder.field_builder::<Float32Builder>(field_i).unwrap().append_value(bound as f32),
                    DataType::Float64 => this_builder.field_builder::<Float64Builder>(field_i).unwrap().append_value(bound),
                    dtype => unreachable!("unsupported chunk bound type {dtype}"),
                }
                visited.insert(field_i);
                field_i += 1;
            }

            let b: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                this_builder.field_builder(field_i).unwrap();

            // Grid and Numpress store their payload in the transform column.
            if !matches!(
                chunk.chunk_encoding,
                ChunkingStrategy::NumpressLinear { .. } | ChunkingStrategy::Grid { .. }
            ) {
                macro_rules! primitive_builder {
                    ($builder:ty) => {
                        let inner = b.values().as_any_mut().downcast_mut::<$builder>().unwrap();
                        inner.append_array(chunk.chunk_values.as_primitive());
                    };
                }
                match array_to_arrow_type(chunk.chunk_axis.dtype) {
                    DataType::Int32 => {
                        primitive_builder!(Int32Builder);
                    }
                    DataType::Int64 => {
                        primitive_builder!(Int64Builder);
                    }
                    DataType::Float32 => {
                        primitive_builder!(Float32Builder);
                    }
                    DataType::Float64 => {
                        primitive_builder!(Float64Builder);
                    }
                    DataType::LargeBinary => todo!(),
                    tp => {
                        unimplemented!(
                            "Array type {tp:?} from {:?} not supported",
                            chunk.chunk_axis.dtype
                        )
                    }
                }
            }
            b.append(true);

            visited.insert(field_i);
            field_i += 1;
            for encoding in encodings {
                encoding.encode_extra_arrow(
                    &chunk.chunk_axis,
                    &chunk,
                    &mut this_builder,
                    &this_schema,
                    &mut visited,
                );
            }

            let cb = this_builder.field_builder::<CURIEBuilder>(field_i).unwrap();
            let curie_of = chunk.chunk_encoding.as_curie();
            cb.append_value(&curie_of);
            visited.insert(field_i);
            field_i += 1;

            if include_time {
                let b = this_builder
                    .field_builder::<Float32Builder>(time_index)
                    .unwrap();
                b.append_option(chunk.series_time);
                visited.insert(time_index);
            }

            for (i, f) in this_schema.fields().iter().enumerate().skip(field_i) {
                if visited.contains(&i) {
                    continue;
                }
                if let Some(buf_name) = BufferName::from_field(chunk.chunk_axis.context, f.clone())
                    .map(|f| f.with_format(BufferFormat::ChunkSecondary))
                {

                    if let Some(transform) =
                        BufferTransformEncoder::try_from(buf_name.transform).ok()
                    {
                        transform.visit_builder(
                            &buf_name,
                            chunk,
                            &mut this_builder,
                            &this_schema,
                            &mut visited,
                        );
                    } else {
                        let b: &mut LargeListBuilder<Box<dyn ArrayBuilder>> =
                            this_builder.field_builder(i).unwrap();

                        if let Some(arr) = chunk.arrays.get(&buf_name) {
                            macro_rules! primitive_builder {
                                ($builder:ty) => {
                                    let inner =
                                        b.values().as_any_mut().downcast_mut::<$builder>().unwrap();
                                    inner.append_array(arr.as_primitive());
                                };
                            }
                            match array_to_arrow_type(buf_name.dtype) {
                                DataType::Int32 => {
                                    primitive_builder!(Int32Builder);
                                }
                                DataType::Int64 => {
                                    primitive_builder!(Int64Builder);
                                }
                                DataType::Float32 => {
                                    primitive_builder!(Float32Builder);
                                }
                                DataType::Float64 => {
                                    primitive_builder!(Float64Builder);
                                }
                                DataType::LargeBinary => todo!(),
                                tp => {
                                    unimplemented!(
                                        "Array type {tp:?} from {:?} not supported",
                                        buf_name.dtype
                                    )
                                }
                            }

                            b.append(true);
                        } else {
                            b.append_null();
                        }
                    }
                } else {
                    if !visited.contains(&i) {
                        panic!("A column was not visited: {}", f.name());
                    }
                }
                visited.insert(i);
            }
            this_builder.append(true);
        }
        this_builder.finish()
    }

    /// Construct an Arrow schema from this chunk.
    ///
    /// This schema must hold for just *this* block of chunks. It will
    /// be adapted by [`ChunkBuffers`](crate::writer::ChunkBuffers) to
    /// the file-level schema.
    pub fn to_schema(
        &self,
        buffer_context: BufferContext,
        encodings: &[ChunkingStrategy],
        include_time: bool,
    ) -> Schema {
        let base_name = self.chunk_axis.clone();
        let (start, end) = base_name.make_bounds_fields().unwrap();
        let field_meta = base_name.as_field_metadata();
        let chunk_encoding_meta = base_name
            .clone()
            .with_format(BufferFormat::ChunkEncoding)
            .with_sorting_rank(None)
            .as_field_metadata();
        let mut fields_of = vec![
            buffer_context.index_field(),
            start,
            end,
            Field::new(
                base_name.to_string(),
                DataType::LargeList(Arc::new(Field::new(
                    "item",
                    array_to_arrow_type(base_name.dtype),
                    true,
                ))),
                true,
            )
            .with_metadata(field_meta)
            .into(),
            Field::new(
                "chunk_encoding",
                CURIEBuilder::default().as_struct_type(),
                true,
            )
            .with_metadata(chunk_encoding_meta)
            .into(),
        ];

        for buffer_name in self.arrays.keys().sorted() {
            if let Ok(transform) = BufferTransformEncoder::try_from(buffer_name.transform) {
                let f_of = transform.to_field(buffer_name);
                fields_of.push(Arc::new(f_of));
            } else {
                let f_of = buffer_name.to_field();
                let dtype = DataType::LargeList(Arc::new(Field::new(
                    "item",
                    f_of.data_type().clone(),
                    true,
                )));
                fields_of.push(Arc::new((*f_of).clone().with_data_type(dtype)));
            }
        }

        for enc in encodings.iter() {
            fields_of.extend(enc.extra_arrays(&base_name).into_iter().map(Arc::new));
        }
        if include_time {
            fields_of.push(buffer_context.time_field());
        }
        Schema::new(fields_of)
    }

    /// Construct a series of [`ArrowArrayChunk`]s from a [`BinaryArrayMap`], using a specific array indicated by
    /// [`BufferName`] as the main axis, split and encoded using `chunk_encoding`. This may include a set of
    /// transforms according to `drop_zero_intensity`, `nullify_zero_intensity`.
    ///
    /// If `fields` is provided, any array not found in it will be returned as a [`AuxiliaryArray`].
    pub fn from_arrays(
        series_index: u64,
        series_time: Option<f32>,
        main_axis: BufferName,
        arrays: &BinaryArrayMap,
        chunk_encoding: &ChunkingStrategy,
        overrides: &BufferOverrideTable,
        drop_zero_intensity: bool,
        nullify_zero_intensity: bool,
        fields: Option<&Fields>,
        mz_boundary: Option<TofMzBoundary>,
        grid_policies: Option<&GridPolicyTable>,
    ) -> Result<(Vec<Self>, Vec<AuxiliaryArray>, usize), ArrayRetrievalError> {
        let mut chunks = Vec::new();

        let mut arrow_arrays = Vec::new();
        let mut intensity_idx = None;
        let mut mz_idx = None;

        let mut auxiliary_arrays = Vec::new();

        let main_axis = overrides
            .map(&main_axis)
            .with_format(BufferFormat::Chunk)
            .with_priority(Some(BufferPriority::Primary))
            .with_sorting_rank(Some(1));

        // Ensure that non-hashing properties of [`BufferName`] propagate from the
        // schema down to physical arrays constructed. Also propagate any transformations
        // in the schema, which *are* hash-dependent but considered safe here.
        let mut fields_of = BufferOverrideTable::default();
        if let Some(fields) = fields.as_ref() {
            for f in fields.iter() {
                if let Some(f) = BufferName::from_field(main_axis.context, f.clone()) {
                    // A source may differ from the sampled width and omit both the unit and
                    // the schema's transform. Compose the aliases so these differences do not
                    // cause a parallel array to be spilled or lost.
                    for dtype in [
                        f.dtype,
                        BinaryDataArrayType::Float32,
                        BinaryDataArrayType::Float64,
                        BinaryDataArrayType::Int32,
                        BinaryDataArrayType::Int64,
                    ] {
                        for unit in [f.unit, mzdata::params::Unit::Unknown] {
                            let mut alias = f.clone().with_unit(unit);
                            alias.dtype = dtype;
                            if f.transform.is_some() {
                                fields_of.insert(alias.clone().with_transform(None), f.clone());
                            }
                            fields_of.insert(alias, f.clone());
                        }
                    }
                }
            }
        }

        let main_axis_len = arrays
            .get(&main_axis.array_type)
            .map(|axis| axis.data_len())
            .transpose()?
            .unwrap_or_default();

        if main_axis_len == 0 {
            for (_, arr) in arrays.iter() {
                if arr.data_len()? != 0 {
                    auxiliary_arrays.push(AuxiliaryArray::from_data_array(arr)?);
                }
            }
            return Ok((Vec::new(), auxiliary_arrays, 0));
        }

        let main_axis_grid = chunk_encoding
            .is_grid()
            .then(|| {
                grid_policies
                    .as_ref()
                    .and_then(|v| v.get(&main_axis.array_type)?.current_grid.clone())
            })
            .flatten();

        for (_, arr) in arrays.iter() {
            if arr.data_len()? != main_axis_len {
                auxiliary_arrays.push(AuxiliaryArray::from_data_array(arr)?);
                continue;
            }
            let name = BufferName::from_data_array(main_axis.context, arr);
            let buffer_name0 = if name.array_type == main_axis.array_type {
                main_axis.clone().with_format(BufferFormat::Chunk)
            } else {
                overrides
                    .map(&name)
                    .with_format(BufferFormat::ChunkSecondary)
            };
            let buffer_name = fields_of.map(&buffer_name0);

            if let Some(fields) = fields {
                let field_name = if let Ok(transform) =
                    BufferTransformEncoder::try_from(buffer_name.transform)
                {
                    transform.to_field(&buffer_name).name().clone()
                } else {
                    buffer_name.to_field().name().clone()
                };
                // If the buffer isn't in the fields for this chunk schema, skip it and store an auxiliary array.
                if !fields.find(&field_name).is_some() && buffer_name != main_axis {
                    log::debug!("Skipping {field_name} from {arr:?}, not in schema: {fields:?}",);
                    guard_not_signal_array(&arr.name);
                    auxiliary_arrays.push(AuxiliaryArray::from_data_array(arr)?);
                    continue;
                }
            }
            // Index into `arrow_arrays` (the kept/filtered output), not the source map:
            // schema-skipped arrays are spilled to auxiliary and never pushed here.
            if matches!(buffer_name.array_type, ArrayType::IntensityArray) {
                intensity_idx = Some(arrow_arrays.len());
            } else if matches!(buffer_name.array_type, ArrayType::MZArray) {
                mz_idx = Some(arrow_arrays.len());
            }
            let array = data_array_to_arrow_array(&buffer_name, arr)?;
            arrow_arrays.push((buffer_name, array));
        }

        if let Some(intensity_idx) = intensity_idx {
            let (intensity_name, intensity_array) = arrow_arrays.get(intensity_idx).unwrap();
            if drop_zero_intensity {
                let (kept_indices, n) = match array_to_arrow_type(intensity_name.dtype) {
                    DataType::Float32 => {
                        let intensity_array = intensity_array.as_primitive::<Float32Type>();
                        (_skip_zero_runs_gen(&intensity_array), intensity_array.len())
                    }
                    DataType::Float64 => {
                        let intensity_array = intensity_array.as_primitive::<Float64Type>();
                        (_skip_zero_runs_gen(&intensity_array), intensity_array.len())
                    }
                    DataType::Int32 => {
                        let intensity_array = intensity_array.as_primitive::<Int32Type>();
                        (_skip_zero_runs_gen(&intensity_array), intensity_array.len())
                    }
                    DataType::Int64 => {
                        let intensity_array = intensity_array.as_primitive::<Int64Type>();
                        (_skip_zero_runs_gen(&intensity_array), intensity_array.len())
                    }
                    _ => {
                        // DELIBERATE DEVIATION (not upstream, which panics here with
                        // `unimplemented!`): an intensity array whose data type the source did not
                        // state in a term the reader knows (an imzML typing it with the obsolete
                        // `IMS:1000141`) is an input error, not a writer bug.
                        log::error!("{intensity_name}: the intensity array has no data type the zero-run mask handles (float32/float64/int32/int64)");
                        return Err(ArrayRetrievalError::DataTypeSizeMismatch);
                    }
                };
                let kept_indices: UInt64Array = kept_indices.into();
                for (_, v) in arrow_arrays.iter_mut() {
                    if v.len() != n {
                        continue;
                    }
                    *v = arrow::compute::take(v, &kept_indices, None).unwrap();
                }
            }

            if let Some(mz_idx) = mz_idx {
                let (intensity_name, intensity_array) = arrow_arrays.get(intensity_idx).unwrap();
                let mark_coordinates = matches!(chunk_encoding, ChunkingStrategy::Delta { .. })
                    && main_axis.array_type == ArrayType::MZArray;
                let mark_parallel_grid_intensity = chunk_encoding.is_grid();
                if drop_zero_intensity && nullify_zero_intensity
                    && matches!(intensity_name.transform, None | Some(BufferTransform::NullZero))
                    && (mark_coordinates || mark_parallel_grid_intensity)
                {
                    let (masked, _) = match array_to_arrow_type(intensity_name.dtype) {
                        DataType::Float32 => {
                            let intensity_array = intensity_array.as_primitive::<Float32Type>();
                            (is_zero_pair_mask(&intensity_array), intensity_array.len())
                        }
                        DataType::Float64 => {
                            let intensity_array = intensity_array.as_primitive::<Float64Type>();
                            (is_zero_pair_mask(&intensity_array), intensity_array.len())
                        }
                        DataType::Int32 => {
                            let intensity_array = intensity_array.as_primitive::<Int32Type>();
                            (is_zero_pair_mask(&intensity_array), intensity_array.len())
                        }
                        DataType::Int64 => {
                            let intensity_array = intensity_array.as_primitive::<Int64Type>();
                            (is_zero_pair_mask(&intensity_array), intensity_array.len())
                        }
                        _ => {
                            // DELIBERATE DEVIATION (not upstream): an error, as above.
                            log::error!("{intensity_name}: the intensity array has no data type the zero-run mask handles (float32/float64/int32/int64)");
                            return Err(ArrayRetrievalError::DataTypeSizeMismatch);
                        }
                    };

                    // An all-zero trace has no anchor for interpolating coordinates.
                    let mark_coordinates = mark_coordinates && masked.true_count() < masked.len();
                    if mark_coordinates || mark_parallel_grid_intensity {
                        let (_, intensities) = &mut arrow_arrays[intensity_idx];
                        *intensities = nullif::nullif(intensities, &masked).unwrap();
                    }
                    if mark_coordinates {
                        let (_, mzs) = &mut arrow_arrays[mz_idx];
                        *mzs = nullif::nullif(mzs, &masked).unwrap();
                    }
                }
            }
        }

        let (_, main_axis_array) = match arrow_arrays.iter().find(|(k, _)| *k == main_axis) {
            Some(x) => x,
            None => {
                log::warn!(
                    "Primary axis array is missing ({main_axis}) for {series_index} post-conversion"
                );
                return Ok((Vec::new(), Vec::new(), 0));
            }
        };

        let n_pts = main_axis_array.len();

        let main_axis = main_axis.clone().with_format(BufferFormat::Chunk);

        // GATED ims-chunked path: chunk an integer `tof` main axis on TRUE m/z bin boundaries and
        // delta-encode `tof` within each chunk. Only taken when `mz_boundary` is `Some` (the
        // opt-in timsTOF `--ims-chunked` layout); the default float m/z path is the `else` below.
        if let Some(boundary) = mz_boundary {
            let tof: &Int32Array = main_axis_array.as_primitive::<Int32Type>();
            let width = chunk_encoding.chunk_size();
            let steps = mz_boundary_steps(tof, boundary, width);
            for step in steps {
                let (s, e) = (step.start, step.end);
                let slice_dyn = main_axis_array.slice(s, e - s);
                let slice: &Int32Array = slice_dyn.as_primitive::<Int32Type>();
                // `chunk_start`/`chunk_end` are the FIRST and LAST value of the MAIN AXIS
                // (chunked-layout.md column naming rules 2 and 3). The main axis here is the integer
                // `tof` array, so these carry TOF bins — matching the declared `array_type`
                // (MS:1000786 "tof") and `unit` (UO:0000189). Points are TOF-ascending within a
                // chunk, so first == min and last == max.
                //
                // m/z-range pruning is unaffected: the chunk cuts still fall on true m/z bin
                // boundaries, and the declared MS:1003825 transform is monotonic, so a reader maps
                // its m/z window through `(a + b·tof)²` and compares against these bounds. Keeping
                // the bounds in TOF also keeps reconstruction exact — recovering the first TOF from
                // an f64 m/z would require inverting a square root and could land on a different bin.
                let t0 = slice.value(0);
                let t1 = slice.value(slice.len() - 1);
                let (chunk_start, chunk_end) = (t0.min(t1) as f64, t0.max(t1) as f64);
                // The start point is EXCLUDED from the delta array (chunked-layout.md, "Delta
                // encoding"): reconstruct as `chunk_start` followed by a cumulative sum of these.
                let chunk_values = int32_chunk_delta(slice);

                let mut chunk_arrays: HashMap<BufferName, ArrayRef> = Default::default();
                for (k, v) in arrow_arrays
                    .iter()
                    .filter(|(k, _)| k.array_type != main_axis.array_type)
                {
                    let k = k.clone().with_format(BufferFormat::ChunkSecondary);
                    let v = v.slice(s, e - s);
                    if let Ok(transform) = BufferTransformEncoder::try_from(k.transform) {
                        let vi = transform.encode_arrow(&v);
                        chunk_arrays.insert(k, vi);
                    } else {
                        chunk_arrays.insert(k, v);
                    }
                }

                chunks.push(Self::new(
                    series_index,
                    series_time,
                    chunk_start,
                    chunk_end,
                    main_axis.clone(),
                    chunk_values,
                    chunk_encoding.clone(),
                    chunk_arrays,
                ));
            }
            return Ok((chunks, auxiliary_arrays, n_pts));
        }

        let steps = match array_to_arrow_type(main_axis.dtype) {
            DataType::Float32 => null_chunk_every_k(
                main_axis_array.as_primitive::<Float32Type>(),
                NumCast::from(chunk_encoding.chunk_size()).unwrap(),
            ),
            DataType::Float64 => null_chunk_every_k(
                main_axis_array.as_primitive::<Float64Type>(),
                NumCast::from(chunk_encoding.chunk_size()).unwrap(),
            ),
            _ => unimplemented!("{}", main_axis),
        };

        let axis_at = |index| {
            if index >= main_axis_array.len() || main_axis_array.is_null(index) {
                return None;
            }
            Some(match main_axis_array.data_type() {
                DataType::Float32 => main_axis_array.as_primitive::<Float32Type>().value(index) as f64,
                DataType::Float64 => main_axis_array.as_primitive::<Float64Type>().value(index),
                _ => unreachable!(),
            })
        };
        for step in steps {
            let slice = main_axis_array.slice(step.start, step.end - step.start);
            let encode = |strategy: &ChunkingStrategy| match slice.data_type() {
                DataType::Float32 => strategy.encode_arrow(slice.as_primitive::<Float32Type>()),
                DataType::Float64 => strategy.encode_arrow(slice.as_primitive::<Float64Type>()),
                _ => unreachable!(),
            };
            let mut encoding = if chunk_encoding.is_grid() {
                match chunk_encoding.grid().or(main_axis_grid.as_ref()) {
                    Some(grid) => chunk_encoding.with_grid(Some(grid.clone())),
                    None => chunk_encoding.basic(),
                }
            } else if slice.len() == 1 && matches!(chunk_encoding, ChunkingStrategy::NumpressLinear { .. }) {
                // Basic stores the only coordinate exactly in chunk_start. The 12-byte
                // single-value Numpress stream is larger and some readers require a second value.
                chunk_encoding.basic()
            } else {
                chunk_encoding.clone()
            };
            let mut encoded = encode(&encoding);
            // Adjacent Numpress chunks have independent scaling factors. A narrow gap
            // can vanish or reverse after rounding, so keep such boundary chunks exact.
            if matches!(encoding, ChunkingStrategy::NumpressLinear { .. }) {
                let lower = step.start.checked_sub(1).and_then(axis_at).zip(axis_at(step.start));
                let upper = axis_at(step.end - 1).zip(axis_at(step.end));
                if lower.is_some_and(|(prev, first)| encoded.0 < prev.midpoint(first))
                    || upper.is_some_and(|(last, next)| encoded.1 > last.midpoint(next))
                {
                    encoding = encoding.basic();
                    encoded = encode(&encoding);
                }
            }
            let (chunk_start, chunk_end, chunk_values) = encoded;

            let mut chunk_arrays: HashMap<BufferName, ArrayRef> = Default::default();
            for (k, v) in arrow_arrays
                .iter()
                .filter(|(k, _)| k.array_type != main_axis.array_type)
            {
                let k = k.clone().with_format(BufferFormat::ChunkSecondary);
                let v = v.slice(step.start, step.end - step.start);
                if let Ok(transform) = BufferTransformEncoder::try_from(k.transform) {
                    let vi = if matches!(transform.method(), BufferTransform::GridEncoding) {

                        let grid = grid_policies
                            .and_then(|v| {
                                v.get(&k.array_type).and_then(|v| v.current_grid().cloned())
                            })
                            .or_else(|| {
                                arrays
                                    .get(&k.array_type)
                                    .and_then(|a| GridPolicy::find_grid_model_param(a))
                            })
                            .unwrap();
                        let transform = BufferTransformEncoder::from(grid);
                        transform.encode_arrow(&v)
                    } else {
                        transform.encode_arrow(&v)
                    };
                    chunk_arrays.insert(k, vi);
                } else {
                    chunk_arrays.insert(k, v);
                }
            }

            chunks.push(Self::new(
                series_index,
                series_time,
                chunk_start,
                chunk_end,
                main_axis.clone(),
                chunk_values,
                encoding,
                chunk_arrays,
            ));
        }

        Ok((chunks, auxiliary_arrays, n_pts))
    }
}

#[cfg(test)]
mod test {
    use std::{
        fs,
        io::{self, prelude::*},
    };

    use crate::filter::{MZDeltaModel, drop_where_column_is_zero_run, nullify_at_zero_pair};

    use super::*;
    use arrow::array::RecordBatch;
    use mzdata::{MZReader, params::Unit, prelude::*};

    /// One chunk-dimension `MS:1003825` grid row, as stored: `[grid_type, parameters, indices]`.
    fn sqrt_row(params: &[f64], indices: &[u32]) -> StructArray {
        let mut p = LargeListBuilder::new(Float64Builder::new()).with_field(Field::new("item", DataType::Float64, false));
        p.values().append_slice(params);
        p.append(true);
        let mut i = LargeListBuilder::new(UInt32Builder::new()).with_field(Field::new("item", DataType::UInt32, false));
        i.values().append_slice(indices);
        i.append(true);
        let gt = LargeStringArray::from_iter_values(["MS:1003825"]);
        StructArray::new(
            BufferTransformEncoder::grid_fields(DataType::UInt32).into(),
            vec![Arc::new(gt) as ArrayRef, Arc::new(p.finish()), Arc::new(i.finish())],
            None,
        )
    }

    /// Public PXD065872 model and first index, plus a synthetic second index large enough
    /// to verify both independently stored bounds.
    #[test]
    fn legacy_grid_requires_a_proven_producer_and_two_verified_endpoints() {
        let (b, a, k) = (0.6517348245658185, 5.244405853694945e-16, 149773932u32);
        let model = crate::grid::SquareRootLinearGrid::new(b, a, 0.0005);
        let (start, end) = (model.from_index(k), model.from_index(k + 300_000_000));
        let decode = |row: &StructArray, start, end, historical| {
            let mut out = DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
            BufferTransformDecoder::decode_main_grid(row, start, end, historical, &mut out)?;
            Ok::<_, io::Error>(out.to_f64().unwrap().into_owned())
        };
        let released = sqrt_row(&[b, a], &[k, 300_000_000]);
        assert!(decode(&released, start, end, false).is_err());
        assert!(decode(&released, start, end + 1.0, true).is_err());
        assert!(decode(&sqrt_row(&[b, a], &[k]), start, start, true).is_err());
        assert_eq!(decode(&released, start, end, true).unwrap(), [start, end]);
        let corrected = sqrt_row(&[b, a, 0.0005], &[k, 300_000_000]);
        assert_eq!(decode(&corrected, start, end, false).unwrap(), [start, end]);

        let model = crate::grid::SquareRootLinearGrid::new(20.04406369844617, 0.0001405098562718421, 1.0);
        let exact = sqrt_row(&model.parameters()[..2], &[0, 91, 2]);
        let (start, end) = (model.from_index(0), model.from_index(93));
        assert_eq!(decode(&exact, start, end, true).unwrap(), [start, model.from_index(91), end]);
    }

    /// The writer stores the fitted scale, so a fitted sqrt grid decodes to what it encoded.
    #[test]
    fn fitted_sqrt_grid_keeps_its_scale() {
        use crate::grid::SquareRootLinearGrid;
        let mzs = [849.5167678723276, 849.5180, 849.5195, 849.52086324535];
        let fit = SquareRootLinearGrid::fit(&mzs, 849.51, 849.53, 5e-4).unwrap();
        let params = fit.parameters();
        assert_eq!(params.len(), 3, "{params:?}");
        let back = GridEncoding::from_parameters(SquareRootLinearGrid::ACCESSION, &params).unwrap();
        for &mz in &mzs {
            let i = fit.to_index(mz);
            assert_eq!(back.from_index(i), fit.from_index(i));
            assert!((back.from_index(i) - mz).abs() < 1e-3, "{mz}");
        }
        // Scale 1 still writes the two-parameter form, byte-identical to earlier output.
        assert_eq!(SquareRootLinearGrid::new(20.0, 1e-4, 1.0).parameters().len(), 2);
    }

    /// B.1 structural guard: the signal-array classifier flags m/z, intensity, and `tof`
    /// (a non-standard array), but not benign columns like time or a mobility array.
    #[test]
    fn signal_array_classifier() {
        assert!(is_signal_array_type(&ArrayType::MZArray));
        assert!(is_signal_array_type(&ArrayType::IntensityArray));
        assert!(is_signal_array_type(&ArrayType::nonstandard("tof".to_string())));
        assert!(is_signal_array_type(&ArrayType::nonstandard("TOF".to_string())));
        // Not signal: a different non-standard array, time, mobility.
        assert!(!is_signal_array_type(&ArrayType::nonstandard("noise".to_string())));
        assert!(!is_signal_array_type(&ArrayType::TimeArray));
        assert!(!is_signal_array_type(&ArrayType::MeanIonMobilityArray));
    }

    /// The guard must trip (via its `debug_assert!`) when a signal array would be spilled
    /// to auxiliary_arrays. The `debug_assert!` is compiled out in `--release` (where
    /// `debug-assertions = false`), so this test only runs in debug builds; in release the
    /// guard degrades to a loud `log::error!` (intentionally non-fatal). `signal_array_classifier`
    /// above is the profile-independent contract test.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "must not be spilled to auxiliary_arrays")]
    fn guard_fires_on_intensity() {
        guard_not_signal_array(&ArrayType::IntensityArray);
    }

    fn load_chunking_data() -> io::Result<Vec<f64>> {
        let reader = io::BufReader::new(fs::File::open("test/data/chunking_mzs.txt")?);

        let mut mzs: Vec<f64> = Vec::new();
        for line in reader.lines().flatten() {
            if line.is_empty() {
                continue;
            }
            mzs.push(line.parse().unwrap());
        }

        Ok(mzs)
    }

    /// VENDORED PATCH regression (mzML2mzPeak backlog 999.19; W3/W5). A chunk that reduces to a
    /// single non-null value must report `chunk_end == chunk_start`, never 0.0. Before the
    /// two-independent-iterators fix the shared iterator was exhausted by `next()`, so `next_back()`
    /// fell through to 0.0 → `chunk_start > chunk_end (= 0)` (the validator's "chunk start > end").
    #[test]
    fn test_encode_arrow_chunk_end_never_zero() {
        use arrow::array::Float64Array;
        let arr = Float64Array::from(vec![Some(3016.73_f64)]);
        let (s, e, _) = ChunkingStrategy::Basic { chunk_size: 50.0 }.encode_arrow(&arr);
        assert!((s - 3016.73).abs() < 1e-9, "Basic start wrong: {s}");
        assert!((e - s).abs() < 1e-9, "Basic: single-point chunk_end must equal start: start={s} end={e}");
        let (s, e, _) = ChunkingStrategy::Delta { chunk_size: 50.0 }.encode_arrow(&arr);
        assert!((e - s).abs() < 1e-9, "Delta: single-point chunk_end must equal start: start={s} end={e}");
        let (s, e, _) = ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }.encode_arrow(&arr);
        assert!((e - s).abs() < 1e-9, "NumpressLinear: single-point chunk_end must equal start: start={s} end={e}");
        // null-padded single value: same invariant (start and end skip the nulls independently)
        let arr2 = Float64Array::from(vec![None, Some(1171.8_f64), None]);
        let (s2, e2, deltas) = ChunkingStrategy::Delta { chunk_size: 50.0 }.encode_arrow(&arr2);
        assert_eq!(null_delta_decode(deltas.as_primitive::<Float64Type>(), s2), arr2);
        assert!((s2 - 1171.8).abs() < 1e-9 && (e2 - s2).abs() < 1e-9, "null-padded single point: start={s2} end={e2}");
    }

    #[test]
    #[should_panic(expected = "Numpress cannot encode null coordinates")]
    fn numpress_rejects_null_coordinates() {
        let axis = Float64Array::from(vec![None, Some(1171.8_f64), None]);
        ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }.encode_arrow(&axis);
    }

    /// `--ims-chunked` chunks an INTEGER TOF main axis on true m/z bin boundaries. The chunked
    /// layout requires that `chunk_start`/`chunk_end` be the FIRST and LAST value of that main axis
    /// — not a transformed quantity — and that the start point be EXCLUDED from the values array
    /// (docs/layouts/chunked-layout.md). Both were once wrong: the bounds carried m/z while the
    /// entry declared TOF bins (UO:0000189), and element 0 held the absolute start. Fixture-free on
    /// purpose, so it runs without the corpus.
    #[test]
    fn ims_chunked_bounds_are_tof_and_exclude_start_point() {
        use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};

        // m/z = (a + b·tof)²; these bins straddle several 50-Th bins, forcing multiple chunks.
        let boundary = TofMzBoundary { a: 10.0, b: 5.0e-5 };
        let tof: Vec<i32> = vec![100, 137, 4021, 4022, 90_000, 90_500, 300_000];

        let mut arrays = BinaryArrayMap::new();
        let mut tof_da = DataArray::wrap(
            &ArrayType::nonstandard("tof"),
            BinaryDataArrayType::Int32,
            Vec::new(),
        );
        tof_da.update_buffer(tof.as_slice()).unwrap();
        arrays.add(tof_da);
        let mut int_da = DataArray::wrap(
            &ArrayType::IntensityArray,
            BinaryDataArrayType::Int32,
            Vec::new(),
        );
        int_da.update_buffer(vec![7i32; tof.len()].as_slice()).unwrap();
        int_da.unit = Unit::DetectorCounts;
        arrays.add(int_da);

        let main_axis = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::nonstandard("tof"),
            BinaryDataArrayType::Int32,
        );
        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            main_axis,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &Default::default(),
            false,
            false,
            None,
            Some(boundary),
            None,
        )
        .unwrap();

        assert!(
            chunks.len() > 1,
            "expected several m/z-bin chunks, got {}",
            chunks.len()
        );

        let mut rebuilt: Vec<i32> = Vec::new();
        for c in chunks.iter() {
            let deltas = c.chunk_values.as_primitive::<Int32Type>();
            // Reconstruct exactly as a conformant reader would: chunk_start, then a running sum.
            let mut v = c.chunk_start as i32;
            let mut got = vec![v];
            for d in deltas.values().iter().copied() {
                v += d;
                got.push(v);
            }
            assert_eq!(
                deltas.len() + 1,
                got.len(),
                "the start point must be excluded from chunk_values"
            );
            assert_eq!(
                c.chunk_end as i32,
                *got.last().unwrap(),
                "chunk_end must be the LAST main-axis value, got {got:?}"
            );
            rebuilt.extend(got);
        }
        assert_eq!(
            rebuilt, tof,
            "the chunked round-trip must reconstruct the TOF axis exactly"
        );
    }

    #[test]
    fn test_chunking() -> io::Result<()> {
        let mzs = load_chunking_data()?;
        let mzs = Float64Array::from(mzs);
        let intervals = null_chunk_every_k(&mzs, 10.0);

        let mut last = 0.0;
        for iv in intervals.iter() {
            let vs = &mzs.values()[iv.start..iv.end];
            let term = vs.last().copied().unwrap();
            assert!(
                (term - 1.0) > last,
                "{vs:?} was not more than 9 away from {last}"
            );
            last = term;
        }
        Ok(())
    }

    fn get_arrays_from_mzml() -> io::Result<BinaryArrayMap> {
        let mut reader = MZReader::open_path("small.mzML")?;
        let spec = reader.get_spectrum_by_index(0).unwrap();
        Ok(spec.arrays.clone().unwrap())
    }

    #[test]
    fn test_encode_arrow_drop_zeros() -> io::Result<()> {
        let arrays = get_arrays_from_mzml()?;
        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float32,
        );

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &BufferOverrideTable::default(),
            true,
            false,
            None,
            None,
            None,
        )?;

        for chunk in chunks.iter() {
            let n = chunk.chunk_values.len();
            for (_, v) in chunk.arrays.iter() {
                assert_eq!(v.len(), n + 1);
            }
        }

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::Delta { chunk_size: 50.0 },
            ],
            false,
        );

        let f = rendered.column_by_name("mz_chunk_start").unwrap();
        assert_eq!(f.data_type(), &DataType::Float32);
        let f = rendered.column_by_name("mz_chunk_end").unwrap();
        assert_eq!(f.data_type(), &DataType::Float32);

        let f = rendered.column_by_name("mz_chunk_values").unwrap();
        assert_eq!(
            f.data_type().clone(),
            DataType::LargeList(Arc::new(Field::new("item", DataType::Float32, true)))
        );
        assert_eq!(f.len(), 36);
        let k = f
            .as_list::<i64>()
            .iter()
            .map(|a| a.unwrap().len())
            .sum::<usize>();
        assert_eq!(k, 13553);

        let f = rendered.column_by_name("chunk_encoding").unwrap();
        assert_eq!(f.data_type().clone(), DataType::Utf8);

        let f = rendered.column_by_name("intensity_f32_dc").unwrap();
        assert_eq!(
            f.data_type().clone(),
            DataType::LargeList(Arc::new(Field::new("item", DataType::Float32, true)))
        );
        assert_eq!(f.len(), 36);
        let k = f
            .as_list::<i64>()
            .iter()
            .map(|a| a.unwrap().len())
            .sum::<usize>();
        assert_eq!(k, 13589);

        Ok(())
    }

    #[test]
    fn test_encode_arrow_drop_zeros_null() -> io::Result<()> {
        let mut arrays = get_arrays_from_mzml()?;
        let arr = arrays.get_mut(&ArrayType::MZArray).unwrap();
        arr.store_as(BinaryDataArrayType::Float64)?;

        let mzs = arrays.mzs()?;
        let intens: Vec<f64> = arrays
            .intensities()?
            .iter()
            .map(|w| (*w).sqrt() as f64)
            .collect();

        let betas = crate::filter::select_delta_model(&mzs, Some(&intens));
        let delta_model = RegressionDeltaModel::<f64>::from_f64_iter(betas.into_iter());

        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float64,
        );

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &BufferOverrideTable::default(),
            true,
            true,
            None,
            None,
            None,
        )?;

        for chunk in chunks.iter() {
            for (_, v) in chunk.arrays.iter() {
                assert_eq!(v.len(), chunk.arrays.values().next().unwrap().len());
            }
        }

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::Delta { chunk_size: 50.0 },
            ],
            false,
        );

        let start_values = rendered.column(1).as_primitive::<Float64Type>();
        let end_values = rendered.column(2).as_primitive::<Float64Type>();
        let chunk_values = rendered.column(3).as_list::<i64>();
        let intensity_values = rendered.column(5).as_list::<i64>();

        let intensity_values: Vec<f32> = intensity_values
            .iter()
            .flatten()
            .map(|a| {
                a.as_primitive::<Float32Type>()
                    .iter()
                    .map(|v| v.unwrap_or_default())
                    .collect::<Vec<_>>()
            })
            .flatten()
            .collect();

        let mut accumulator =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
        for ((start_value, end_value), chunk_vals) in start_values
            .iter()
            .flatten()
            .zip(end_values.iter().flatten())
            .zip(chunk_values.iter().flatten())
        {
            ChunkingStrategy::Delta { chunk_size: 50.0 }.decode_arrow(
                &chunk_vals,
                start_value as f64,
                end_value as f64,
                &mut accumulator,
                Some(&delta_model),
            );
        }

        assert_eq!(accumulator.data_len()?, intensity_values.len());

        let mz_array = Float64Array::from_iter_values(mzs.iter().copied());
        let intensity_array = Float32Array::from_iter_values(intens.iter().map(|v| *v as f32));
        let mini_schema = Arc::new(Schema::new(vec![
            Arc::new(Field::new("mz_array", DataType::Float64, true)),
            Arc::new(Field::new("intensity_array", DataType::Float32, true)),
        ]));

        let batch = RecordBatch::try_new(
            mini_schema.clone(),
            vec![Arc::new(mz_array) as ArrayRef, Arc::new(intensity_array)],
        )
        .unwrap();

        let trimmed_batch1 = drop_where_column_is_zero_run(&batch, 1).unwrap();
        let trimmed_batch = nullify_at_zero_pair(&trimmed_batch1, 1, &[0, 1]).unwrap();

        assert_eq!(trimmed_batch.num_rows(), accumulator.data_len()?);

        let mz_acc = accumulator.to_f64()?;
        let mz_ref = trimmed_batch.column(0).as_primitive::<Float64Type>();
        let mz_ref = crate::filter::fill_nulls_for(mz_ref, &delta_model);

        for ((i, a), b) in mz_acc
            .iter()
            .copied()
            .enumerate()
            .zip(mz_ref.iter().copied())
        {
            if intensity_values[i] == 0.0 {
                assert!(
                    (a - b).abs() < 1e-6,
                    "{i}: {} {a} - {b} = {}",
                    intensity_values.get(i).unwrap(),
                    a - b
                );
            } else {
                assert_eq!(
                    a,
                    b,
                    "{i}: {} {a} - {b} = {}",
                    intensity_values.get(i).unwrap(),
                    a - b
                );
            }
        }

        Ok(())
    }

    #[test]
    fn test_encode_arrow_transform() -> io::Result<()> {
        let arrays = get_arrays_from_mzml()?;
        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float32,
        );

        let intensity_name = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
        )
        .with_unit(Unit::DetectorCounts);
        let intensity_name_tfm = intensity_name
            .clone()
            .with_transform(Some(BufferTransform::NumpressSLOF));
        let overrides = BufferOverrideTable::from_iter(vec![(intensity_name, intensity_name_tfm)]);

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &overrides,
            false,
            false,
            None,
            None,
            None,
        )?;

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::Delta { chunk_size: 50.0 },
            ],
            false,
        );

        assert!(
            rendered
                .column_by_name("intensity_f32_dc_numpress_slof_bytes")
                .is_some()
        );

        Ok(())
    }

    #[test]
    fn test_encode_arrow_numpress_linear() -> io::Result<()> {
        let arrays = get_arrays_from_mzml()?;
        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float32,
        );

        let intensity_name = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
        )
        .with_unit(Unit::DetectorCounts);
        let intensity_name_tfm = intensity_name
            .clone()
            .with_transform(Some(BufferTransform::NumpressSLOF));
        let overrides = BufferOverrideTable::from_iter(vec![(intensity_name, intensity_name_tfm)]);

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::NumpressLinear { chunk_size: 50.0 },
            &overrides,
            false,
            false,
            None,
            None,
            None,
        )?;

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::NumpressLinear { chunk_size: 50.0 },
            ],
            false,
        );
        assert!(
            rendered
                .column_by_name("mz_numpress_linear_bytes")
                .is_some()
        );

        assert!(
            rendered
                .column_by_name("intensity_f32_dc_numpress_slof_bytes")
                .is_some()
        );

        let starts = rendered
            .column_by_name("mz_chunk_start")
            .unwrap()
            .as_primitive::<Float32Type>();
        let ends = rendered
            .column_by_name("mz_chunk_end")
            .unwrap()
            .as_primitive::<Float32Type>();
        let bytes_array_list = rendered
            .column_by_name("mz_numpress_linear_bytes")
            .unwrap()
            .as_list::<i64>();
        let block = bytes_array_list.value(0);
        let strategy = ChunkingStrategy::NumpressLinear { chunk_size: 50.0 };
        let mut acc =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);

        strategy.decode_arrow(&block, starts.value(0) as f64, ends.value(0) as f64, &mut acc, None);

        assert_eq!(acc.data_len().unwrap(), 1054);
        Ok(())
    }

    #[test]
    fn test_encode_arrow() -> io::Result<()> {
        let arrays = get_arrays_from_mzml()?;
        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float32,
        )
        .with_unit(Unit::MZ);

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &Default::default(),
            false,
            false,
            None,
            None,
            None,
        )?;

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::Delta { chunk_size: 50.0 },
            ],
            true,
        );

        let names = rendered.column_names();
        assert!(names.contains(&"spectrum_time"));

        let f = rendered.column_by_name("mz_chunk_start").unwrap();
        assert_eq!(f.data_type(), &DataType::Float32);
        let f = rendered.column_by_name("mz_chunk_end").unwrap();
        assert_eq!(f.data_type(), &DataType::Float32);
        let f = rendered.column_by_name("mz_chunk_values").unwrap();
        assert_eq!(
            f.data_type().clone(),
            DataType::LargeList(Arc::new(Field::new("item", DataType::Float32, true)))
        );

        assert_eq!(f.len(), 36);
        let k = f
            .as_list::<i64>()
            .iter()
            .map(|a| a.unwrap().len())
            .sum::<usize>();
        assert_eq!(k, 19877);

        let f = rendered.column_by_name("chunk_encoding").unwrap();
        assert_eq!(f.data_type().clone(), DataType::Utf8);

        let f = rendered.column_by_name("intensity_f32_dc").unwrap();
        assert_eq!(
            f.data_type().clone(),
            DataType::LargeList(Arc::new(Field::new("item", DataType::Float32, true)))
        );
        assert_eq!(f.len(), 36);
        let k = f
            .as_list::<i64>()
            .iter()
            .map(|a| a.unwrap().len())
            .sum::<usize>();
        assert_eq!(k, 19913);

        Ok(())
    }

    #[test_log::test]
    fn test_encode_arrow_drop_zeros_null2() -> io::Result<()> {
        let reader = io::BufReader::new(std::fs::File::open("test/data/sparse_large_gaps.txt")?);
        let mut mzs =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
        let mut intensities =
            DataArray::from_name_and_type(&ArrayType::IntensityArray, BinaryDataArrayType::Float32);
        for line in reader.lines().flatten() {
            if let Some((a, b)) = line.split_once("\t") {
                mzs.push(a.parse::<f64>().unwrap())?;
                intensities.push(b.parse::<f32>().unwrap())?;
            }
        }

        let mut arrays = BinaryArrayMap::new();
        arrays.add(mzs);
        arrays.add(intensities);

        let mzs = arrays.mzs()?;
        let weights: Vec<f64> = arrays
            .intensities()?
            .iter()
            .map(|w| (*w).sqrt() as f64)
            .collect();

        let betas = crate::filter::select_delta_model(&mzs, Some(&weights));
        let delta_model = RegressionDeltaModel::<f64>::from_f64_iter(betas.into_iter());

        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float64,
        );

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &Default::default(),
            true,
            true,
            None,
            None,
            None,
        )?;

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::Delta { chunk_size: 50.0 },
            ],
            false,
        );

        let start_values = rendered.column(1).as_primitive::<Float64Type>();
        let end_values = rendered.column(2).as_primitive::<Float64Type>();
        let chunk_values = rendered.column(3).as_list::<i64>();
        let intensity_values = rendered.column(5).as_list::<i64>();

        let intensity_values: Vec<f32> = intensity_values
            .iter()
            .flatten()
            .map(|a| {
                a.as_primitive::<Float32Type>()
                    .iter()
                    .map(|v| v.unwrap_or_default())
                    .collect::<Vec<_>>()
            })
            .flatten()
            .collect();

        let mut accumulator =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
        for ((start_value, end_value), chunk_vals) in start_values
            .iter()
            .flatten()
            .zip(end_values.iter().flatten())
            .zip(chunk_values.iter().flatten())
        {
            ChunkingStrategy::Delta { chunk_size: 50.0 }.decode_arrow(
                &chunk_vals,
                start_value as f64,
                end_value as f64,
                &mut accumulator,
                Some(&delta_model),
            );
        }

        assert_eq!(accumulator.data_len()?, intensity_values.len());

        let intens = arrays.intensities()?;

        let mz_array = Float64Array::from_iter_values(mzs.iter().copied());
        let intensity_array = Float32Array::from_iter_values(intens.iter().map(|v| *v as f32));
        let mini_schema = Arc::new(Schema::new(vec![
            Arc::new(Field::new("mz_array", DataType::Float64, true)),
            Arc::new(Field::new("intensity_array", DataType::Float32, true)),
        ]));

        let batch = RecordBatch::try_new(
            mini_schema.clone(),
            vec![Arc::new(mz_array) as ArrayRef, Arc::new(intensity_array)],
        )
        .unwrap();

        let trimmed_batch1 = drop_where_column_is_zero_run(&batch, 1).unwrap();
        let trimmed_batch = nullify_at_zero_pair(&trimmed_batch1, 1, &[0, 1]).unwrap();

        assert_eq!(trimmed_batch.num_rows(), accumulator.data_len()?);

        let mz_acc = accumulator.to_f64()?;
        let mz_ref = trimmed_batch.column(0).as_primitive::<Float64Type>();
        let mz_ref = crate::filter::fill_nulls_for(mz_ref, &delta_model);

        for ((i, a), b) in mz_acc
            .iter()
            .copied()
            .enumerate()
            .zip(mz_ref.iter().copied())
        {
            if intensity_values[i] == 0.0 {
                assert!(
                    (a - b).abs() < 1e-6,
                    "{i}: {} {a} - {b} = {}",
                    intensity_values.get(i).unwrap(),
                    a - b
                );
            } else {
                assert_eq!(
                    a,
                    b,
                    "{i}: {} {a} - {b} = {}",
                    intensity_values.get(i).unwrap(),
                    a - b
                );
            }
        }
        Ok(())
    }

    #[test]
    fn test_encode_arrow_drop_zeros_null3() -> io::Result<()> {
        let reader = io::BufReader::new(std::fs::File::open("test/data/sparse_sciex.txt")?);
        let mut mzs =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
        let mut intensities =
            DataArray::from_name_and_type(&ArrayType::IntensityArray, BinaryDataArrayType::Float32);
        for line in reader.lines().flatten() {
            if let Some((a, b)) = line.split_once("\t") {
                mzs.push(a.parse::<f64>().unwrap())?;
                intensities.push(b.parse::<f32>().unwrap())?;
            }
        }

        let mut arrays = BinaryArrayMap::new();
        arrays.add(mzs);
        arrays.add(intensities);

        let mzs = arrays.mzs()?;
        let weights: Vec<f64> = arrays
            .intensities()?
            .iter()
            .map(|w| (*w).sqrt() as f64)
            .collect();

        let betas = crate::filter::select_delta_model(&mzs, Some(&weights));
        let delta_model = RegressionDeltaModel::<f64>::from_f64_iter(betas.into_iter());

        let target = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float64,
        );

        let (chunks, _, _) = ArrowArrayChunk::from_arrays(
            0,
            None,
            target,
            &arrays,
            &ChunkingStrategy::Delta { chunk_size: 50.0 },
            &Default::default(),
            true,
            true,
            None,
            None,
            None,
        )?;

        let rendered = ArrowArrayChunk::to_struct_array(
            &chunks,
            BufferContext::Spectrum,
            &[
                ChunkingStrategy::Basic { chunk_size: 50.0 },
                ChunkingStrategy::Delta { chunk_size: 50.0 },
            ],
            false,
        );

        let start_values = rendered.column(1).as_primitive::<Float64Type>();
        let end_values = rendered.column(2).as_primitive::<Float64Type>();
        let chunk_values = rendered.column(3).as_list::<i64>();
        let intensity_values = rendered.column(5).as_list::<i64>();

        let intensity_values: Vec<f32> = intensity_values
            .iter()
            .flatten()
            .map(|a| {
                a.as_primitive::<Float32Type>()
                    .iter()
                    .map(|v| v.unwrap_or_default())
                    .collect::<Vec<_>>()
            })
            .flatten()
            .collect();

        let mut accumulator =
            DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
        for ((start_value, end_value), chunk_vals) in start_values
            .iter()
            .flatten()
            .zip(end_values.iter().flatten())
            .zip(chunk_values.iter().flatten())
        {
            ChunkingStrategy::Delta { chunk_size: 50.0 }.decode_arrow(
                &chunk_vals,
                start_value as f64,
                end_value as f64,
                &mut accumulator,
                Some(&delta_model),
            );
        }

        assert_eq!(accumulator.data_len()?, intensity_values.len());

        let intens = arrays.intensities()?;

        let mz_array = Float64Array::from_iter_values(mzs.iter().copied());
        let intensity_array = Float32Array::from_iter_values(intens.iter().map(|v| *v as f32));
        let mini_schema = Arc::new(Schema::new(vec![
            Arc::new(Field::new("mz_array", DataType::Float64, true)),
            Arc::new(Field::new("intensity_array", DataType::Float32, true)),
        ]));

        let batch = RecordBatch::try_new(
            mini_schema.clone(),
            vec![Arc::new(mz_array) as ArrayRef, Arc::new(intensity_array)],
        )
        .unwrap();

        let trimmed_zero_dropped_batch = drop_where_column_is_zero_run(&batch, 1).unwrap();
        let trimmed_null_filled_batch =
            nullify_at_zero_pair(&trimmed_zero_dropped_batch, 1, &[0, 1]).unwrap();

        assert_eq!(
            trimmed_null_filled_batch.num_rows(),
            accumulator.data_len()?
        );

        let mz_acc = accumulator.to_f64()?;
        let mz_ref = trimmed_null_filled_batch
            .column(0)
            .as_primitive::<Float64Type>();
        let mz_ref = crate::filter::fill_nulls_for(mz_ref, &delta_model);

        for ((i, a), b) in mz_acc
            .iter()
            .copied()
            .enumerate()
            .zip(mz_ref.iter().copied())
        {
            if intensity_values[i] == 0.0 {
                assert!(
                    (a - b).abs() < 1e-6,
                    "{i}: {} {a} - {b} = {}",
                    intensity_values.get(i).unwrap(),
                    a - b
                );
            } else {
                assert_eq!(
                    a,
                    b,
                    "{i}: {} {a} - {b} = {}",
                    intensity_values.get(i).unwrap(),
                    a - b
                );
            }
        }

        Ok(())
    }
}
