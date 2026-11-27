use std::{
    collections::{HashMap, VecDeque},
    fmt::Debug,
    io,
    sync::Arc,
};

use arrow::{
    array::{
        Array, ArrayRef, AsArray, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch,
        RecordBatchReader, StructArray, UInt8Array, UInt64Array,
    },
    datatypes::{DataType, Float32Type, Float64Type, SchemaRef, UInt64Type},
    error::ArrowError,
};
use mzdata::{
    params::Unit,
    prelude::*,
    spectrum::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray},
};
use mzpeaks::coordinate::SimpleInterval;
use parquet::{
    arrow::{
        ProjectionMask,
        arrow_reader::{
            ArrowPredicate, ArrowPredicateFn, ArrowReaderBuilder, ParquetRecordBatchReader,
            ParquetRecordBatchReaderBuilder, RowFilter, RowSelection,
        },
    },
    file::{metadata::ParquetMetaData, reader::ChunkReader},
    schema::types::SchemaDescriptor,
};

#[cfg(feature = "async")]
use parquet::arrow::async_reader::{AsyncFileReader, ParquetRecordBatchStreamBuilder};

use crate::{
    BufferContext,
    buffer_descriptors::BufferFormat,
    filter::{RegressionDeltaModel, fill_nulls_for},
    peak_series::ArrayIndex,
    reader::{
        ReaderMetadata,
        index::{PageQuery, SpanDynNumeric, SpectrumQueryIndex},
    },
};

use super::utils::MaskSet;

#[cfg(feature = "async")]
use futures::StreamExt;

pub(crate) fn binary_search_arrow_index(
    array: &UInt64Array,
    query: u64,
    begin: Option<usize>,
    end: Option<usize>,
) -> Option<(usize, usize)> {
    let mut lo = begin.unwrap_or(0);
    let n = array.len() as usize;
    let mut hi = end.unwrap_or(n);

    while hi != lo {
        let mid = (hi + lo) / 2;
        let found = array.value(mid);
        if found == query {
            let mut i = mid;
            while i > 0 && array.value(i) == query {
                i -= 1;
            }
            if array.value(i) != query {
                i += 1;
            }
            let begin = i;

            i = mid;
            while i < n && array.value(i) == query {
                i += 1;
            }
            let end = i;

            return Some((begin, end));
        } else if hi - lo == 1 {
            return None;
        } else if found > query {
            hi = mid;
        } else {
            lo = mid;
        }
    }

    None
}

/// 3c: reconstruct m/z from an integer grid column carrying a registered grid transform
/// (`SqrtMzFromTof` / `LinearMz`) when no m/z array was materialized — TOF-grid / ims-compact
/// spectra store raw flight-time indices. Shared by every point-read path so generic readers
/// (`get_spectrum_arrays` → `raw_arrays`/`mzs`) see m/z, not integer indices. `transform_params`
/// are the run-wide coefficients ([c0,c1] for sqrt-from-TOF, [scale] for the linear m/z grid).
pub(crate) fn reconstruct_grid_mz(out: &mut BinaryArrayMap, array_indices: &ArrayIndex) {
    if out.get(&ArrayType::MZArray).is_some() {
        return;
    }
    let mut reconstructed: Vec<DataArray> = Vec::new();
    for v in array_indices.iter() {
        let is_sqrt = matches!(v.transform, Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof));
        let is_linear = matches!(v.transform, Some(crate::buffer_descriptors::BufferTransform::LinearMz));
        if !is_sqrt && !is_linear {
            continue;
        }
        let Some(src) = out.get(&v.array_type) else { continue };
        // Grid indices are Int32 for flight-time bins (k ≲ 3e5) but Int64 for a fine linear m/z
        // lattice (Shimadzu `MassHigh` at 1e-9 Da runs to 1.25e12). Read whichever the column is.
        let ks: Vec<i64> = match src.dtype {
            BinaryDataArrayType::Int64 => match src.to_i64() {
                Ok(v) => v.to_vec(),
                Err(_) => continue,
            },
            _ => match src.to_i32() {
                Ok(v) => v.iter().map(|&k| k as i64).collect(),
                Err(_) => continue,
            },
        };
        let p = v.transform_params.clone().unwrap_or_default();
        let mzs: Vec<f64> = if is_sqrt {
            let c0 = p.first().copied().unwrap_or(0.0);
            let c1 = p.get(1).copied().unwrap_or(1.0);
            // R3 guard: the run-wide `(0,1)` sqrt params are an IDENTITY PLACEHOLDER (native-SCIEX).
            // Computing `(0 + 1·k)² = k²` here installs confident garbage m/z. The real grid is the
            // per-spectrum `(tof_c0 + tof_c1·k)²` applied once the description is read (see the
            // per-spectrum fixup in reader.rs). Skip so corruption surfaces as missing m/z, not k².
            if c0 == 0.0 && c1 == 1.0 { continue; }
            ks.iter().map(|&k| { let r = c0 + c1 * k as f64; r * r }).collect()
        } else {
            let s = p.first().copied().unwrap_or(1.0);
            // The archive's `mz_calibration` contract is `m/z = tof_index / scale`, and the column
            // params carry `1/scale`. Multiplying by that reciprocal is NOT the same number: for a
            // power-of-ten lattice `1e-9` is not exactly 10⁻⁹, so `s · k` differs from the
            // correctly-rounded `k / 1e9` by one ulp on ~40 % of values (measured: 85,706 of
            // 216,742 centroids of a LabSolutions mzML), which is exactly the difference between
            // reproducing the source f64 bit for bit and not. Recover the scale when `s` IS the
            // correctly-rounded reciprocal of an integer and DIVIDE; otherwise multiply as before.
            match exact_reciprocal_scale(s) {
                Some(scale) => ks.iter().map(|&k| k as f64 / scale).collect(),
                None => ks.iter().map(|&k| s * k as f64).collect(),
            }
        };
        let mut mz_da = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
        if mz_da.update_buffer(mzs.as_slice()).is_ok() {
            mz_da.unit = Unit::MZ;
            reconstructed.push(mz_da);
        }
    }
    for mz_da in reconstructed {
        out.add(mz_da);
    }
}

/// The integer `scale` a `LinearMz` params value `s` is the reciprocal of, when it is one exactly
/// (`1/scale` round-trips back to `s` bit for bit). `1e-9` recovers `1e9`, `1e-5` recovers `1e5`;
/// an arbitrary non-reciprocal transform recovers nothing and keeps the multiply.
///
/// `1.0 / s` alone is not the answer — `1.0 / 1e-9` is 999999999.9999999, not 1e9 — so the
/// candidate is rounded and then VERIFIED by re-computing the stored reciprocal from it.
fn exact_reciprocal_scale(s: f64) -> Option<f64> {
    if !(s > 0.0) || !s.is_finite() {
        return None;
    }
    let candidate = (1.0 / s).round();
    if candidate.is_finite() && candidate > 0.0 && 1.0 / candidate == s {
        Some(candidate)
    } else {
        None
    }
}

/// Whether a data facet's parquet (arrow) schema declares PER-SPECTRUM grid coefficients: some
/// field, at any nesting depth, stamped `mzpeak:transform_params_per_spectrum` — the converter
/// writes it on the grid column (`point.tof` / `chunk.tof_*` on the timsTOF ims-compact exact lane,
/// `point.tof_index` on the SciEX/Agilent sqrt grids) as its statement that `tof_c0`/`tof_c1`
/// cells exist for [`reconstruct_per_spectrum_grid_mz`] to use. A legacy chord-only ims-compact
/// archive carries the `SqrtMzFromTof` transform but no stamp, so a reader keyed on the transform
/// alone would pay a spectrum-metadata row read per spectrum for no possible change in output.
/// The schema comes from the facet's parquet footer, already in hand when the facet is opened.
pub(crate) fn schema_declares_per_spectrum_grid(schema: &arrow::datatypes::Schema) -> bool {
    fn walk(f: &arrow::datatypes::Field) -> bool {
        f.metadata().contains_key("mzpeak:transform_params_per_spectrum")
            || match f.data_type() {
                DataType::Struct(fields) => fields.iter().any(|c| walk(c)),
                DataType::List(c) | DataType::LargeList(c) | DataType::FixedSizeList(c, _) => walk(c),
                _ => false,
            }
    }
    schema.fields().iter().any(|f| walk(f))
}

/// Per-spectrum sqrt TOF-grid reconstruction (native-SCIEX): overwrite m/z with
/// `(tof_c0 + tof_c1·k)²` using the spectrum's PER-SPECTRUM coefficients, which override the run-wide
/// `(0,1)` placeholder that [`reconstruct_grid_mz`] deliberately skips. Coefficients are looked up by
/// NAME (`tof_c0`/`tof_c1`) so it is accession-independent (`MZP:1000003/4` today, legacy
/// `MS:4000900/1`); the grid array is located via the run-wide index's `ArrayType` because the decoded
/// `tof_index` is a `NonStandardDataArray` whose name may be empty. No-op when there are no per-spectrum
/// coefficients (non-grid data) or no grid array. Shared by the sync and async readers.
pub(crate) fn reconstruct_per_spectrum_grid_mz(
    out: &mut BinaryArrayMap,
    params: &[mzdata::params::Param],
    array_indices: &ArrayIndex,
) {
    let Some(gt) = array_indices
        .iter()
        .find(|v| matches!(v.transform, Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof)))
        .map(|v| v.array_type.clone())
    else {
        return;
    };
    let coeff = |needle: &str| {
        params.iter().find(|p| p.name.contains(needle)).and_then(|p| p.to_f64().ok())
    };
    let (Some(c0), Some(c1)) = (coeff("tof_c0"), coeff("tof_c1")) else { return };
    if let Some(ks) = out.get(&gt).and_then(|t| t.to_i32().ok()).map(|c| c.into_owned()) {
        let mzs: Vec<f64> = ks.iter().map(|&k| { let r = c0 + c1 * k as f64; r * r }).collect();
        let mut mz_da = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
        if mz_da.update_buffer(mzs.as_slice()).is_ok() {
            mz_da.unit = Unit::MZ;
            out.add(mz_da);
        }
    }
}

/// The integer grid column of a point facet whose m/z is NOT stored (`point.tof_index` / `point.tof`
/// carrying a `SqrtMzFromTof` or `LinearMz` transform), if the facet has one.
pub(crate) fn grid_axis_entry(array_indices: &ArrayIndex) -> Option<&crate::buffer_descriptors::ArrayIndexEntry> {
    use crate::buffer_descriptors::{BufferFormat, BufferTransform};
    array_indices.iter().find(|v| {
        matches!(v.buffer_format, BufferFormat::Point)
            && matches!(v.transform, Some(BufferTransform::SqrtMzFromTof | BufferTransform::LinearMz))
    })
}

/// The main axis of a CHUNKED facet when it is a grid index rather than m/z (the 0.12.x timsTOF
/// ims-chunked archives: `chunk.tof_chunk_*`, whose bounds are TOF bins, not m/z).
pub(crate) fn chunk_grid_axis_entry(array_indices: &ArrayIndex) -> Option<&crate::buffer_descriptors::ArrayIndexEntry> {
    use crate::buffer_descriptors::{BufferFormat, BufferTransform};
    array_indices.iter().find(|v| {
        matches!(v.buffer_format, BufferFormat::Chunk)
            && matches!(v.transform, Some(BufferTransform::SqrtMzFromTof | BufferTransform::LinearMz))
    })
}

/// Grid index → m/z for a whole column, with the same arithmetic as [`reconstruct_grid_mz`] /
/// [`reconstruct_per_spectrum_grid_mz`]: the spectrum's own sqrt pair when it has one, else the
/// run-wide parameters; the run-wide `(0,1)` sqrt placeholder reconstructs nothing (NULL); a row that
/// already carries a real m/z (`stored`, the per-spectrum fallback) keeps it.
pub(crate) struct GridModel {
    sqrt: bool,
    params: Vec<f64>,
}

impl GridModel {
    pub(crate) fn new(grid: &crate::buffer_descriptors::ArrayIndexEntry) -> Self {
        Self {
            sqrt: matches!(grid.transform, Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof)),
            params: grid.transform_params.clone().unwrap_or_default(),
        }
    }

    pub(crate) fn reconstruct(
        &self,
        grid: &ArrayRef,
        index: &UInt64Array,
        stored: Option<&Float64Array>,
        per_spectrum: Option<&HashMap<u64, (f64, f64)>>,
    ) -> Result<Float64Array, ArrowError> {
        let ks: Vec<Option<i64>> = match grid.data_type() {
            DataType::Int64 => grid.as_primitive::<arrow::datatypes::Int64Type>().iter().collect(),
            DataType::Int32 => grid.as_primitive::<arrow::datatypes::Int32Type>().iter().map(|k| k.map(i64::from)).collect(),
            other => return Err(ArrowError::SchemaError(format!("grid column has type {other:?}"))),
        };
        let (c0, c1) = (self.params.first().copied().unwrap_or(0.0), self.params.get(1).copied().unwrap_or(1.0));
        let run_wide_sqrt = (!(c0 == 0.0 && c1 == 1.0)).then_some((c0, c1));
        let s = self.params.first().copied().unwrap_or(1.0);
        let scale = exact_reciprocal_scale(s);
        Ok(ks
            .iter()
            .enumerate()
            .map(|(i, k)| {
                if let Some(v) = stored.filter(|a| a.is_valid(i)) {
                    return Some(v.value(i));
                }
                let k = (*k)? as f64;
                if self.sqrt {
                    let pair = per_spectrum.and_then(|m| m.get(&index.value(i)).copied()).or(run_wide_sqrt);
                    pair.map(|(c0, c1)| {
                        let r = c0 + c1 * k;
                        r * r
                    })
                } else {
                    Some(match scale {
                        Some(scale) => k / scale,
                        None => s * k,
                    })
                }
            })
            .collect())
    }
}

/// Range queries over a GRID-ENCODED point facet: decode, then filter.
///
/// Such a facet stores an integer grid index beside an all-NULL (or absent) m/z column, so an m/z
/// predicate pushed into Parquet sees only NULLs and drops every gridded row, and the grid column
/// was never projected. This wraps the unfiltered batches instead: m/z is reconstructed per row with
/// the same arithmetic as [`reconstruct_grid_mz`] / [`reconstruct_per_spectrum_grid_mz`] (the
/// spectrum's own pair when it has one, else the run-wide parameters; the run-wide `(0,1)` sqrt
/// placeholder reconstructs nothing), a row that carries a real m/z (the per-spectrum fallback) keeps
/// it, and only then is the m/z window applied. The batches it yields have the layout a non-grid
/// facet gives: index, m/z, the other projected arrays — the grid column is consumed.
pub(crate) struct GridMzFilterIter<'a, I: Iterator<Item = Result<RecordBatch, ArrowError>>> {
    source: I,
    coordinate_range: Option<SimpleInterval<f64>>,
    per_spectrum: Option<&'a HashMap<u64, (f64, f64)>>,
    index_name: &'static str,
    grid_name: String,
    mz_name: String,
    model: GridModel,
}

impl<'a, I: Iterator<Item = Result<RecordBatch, ArrowError>>> GridMzFilterIter<'a, I> {
    pub(crate) fn new(
        source: I,
        grid: &crate::buffer_descriptors::ArrayIndexEntry,
        mz_path: Option<&str>,
        context: BufferContext,
        coordinate_range: Option<SimpleInterval<f64>>,
        per_spectrum: Option<&'a HashMap<u64, (f64, f64)>>,
    ) -> Self {
        let leaf = |path: &str| path.rsplit('.').next().unwrap_or(path).to_string();
        Self {
            source,
            coordinate_range,
            per_spectrum,
            index_name: context.index_name(),
            grid_name: leaf(&grid.path),
            mz_name: mz_path.map(leaf).unwrap_or_else(|| "mz".to_string()),
            model: GridModel::new(grid),
        }
    }

    fn process(&self, batch: RecordBatch) -> Result<RecordBatch, ArrowError> {
        let root = batch.column(0).as_struct();
        let (Some(grid), Some(index)) = (root.column_by_name(&self.grid_name), root.column_by_name(self.index_name)) else {
            return Ok(batch);
        };
        let index: &UInt64Array = index.as_primitive();
        let stored: Option<&Float64Array> = root
            .column_by_name(&self.mz_name)
            .filter(|c| matches!(c.data_type(), DataType::Float64))
            .map(|c| c.as_primitive());
        let mz = self.model.reconstruct(grid, index, stored, self.per_spectrum)?;
        let mz: ArrayRef = Arc::new(mz);
        let keep = self.coordinate_range.as_ref().map(|r| r.contains_dy(&mz));

        // index, m/z, then everything else that was projected except the consumed grid column.
        let mut fields = Vec::with_capacity(root.num_columns());
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(root.num_columns());
        let mz_field = Arc::new(arrow::datatypes::Field::new(&self.mz_name, DataType::Float64, true));
        let mut placed = false;
        for (f, c) in root.fields().iter().zip(root.columns()) {
            if f.name() == &self.grid_name {
                continue;
            }
            if f.name() == &self.mz_name {
                fields.push(mz_field.clone());
                columns.push(mz.clone());
                placed = true;
                continue;
            }
            fields.push(f.clone());
            columns.push(c.clone());
            if f.name() == self.index_name && stored.is_none() && root.column_by_name(&self.mz_name).is_none() {
                fields.push(mz_field.clone());
                columns.push(mz.clone());
                placed = true;
            }
        }
        if !placed {
            fields.push(mz_field);
            columns.push(mz);
        }
        let new_root = StructArray::new(fields.into(), columns, root.nulls().cloned());
        let root_field = arrow::datatypes::Field::new(batch.schema().field(0).name(), new_root.data_type().clone(), false);
        let out = RecordBatch::try_new(Arc::new(arrow::datatypes::Schema::new(vec![root_field])), vec![Arc::new(new_root)])?;
        match keep {
            Some(keep) => arrow::compute::filter_record_batch(&out, &keep),
            None => Ok(out),
        }
    }
}

impl<'a, I: Iterator<Item = Result<RecordBatch, ArrowError>>> Iterator for GridMzFilterIter<'a, I> {
    type Item = Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.source.next()? {
                Ok(batch) => match self.process(batch) {
                    Ok(out) if out.num_rows() == 0 => continue,
                    other => return Some(other),
                },
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// An internal shared behavior set for reading point-layout data
pub(crate) trait PointDataArrayReader {
    /// Read a [`StructArray`] of parallel array values into a map of [`DataArray`] instances.
    ///
    /// If `incremental` is not true, assume we have all the information available and skip work
    /// on completely null arrays.
    fn populate_arrays_from_struct_array(
        points: &StructArray,
        bin_map: &mut HashMap<&String, DataArray>,
        mz_delta_model: Option<&RegressionDeltaModel<f64>>,
        incremental: bool,
    ) {
        for (f, arr) in points.fields().iter().zip(points.columns()) {
            if f.name() == BufferContext::Spectrum.index_name()
                || f.name() == BufferContext::Spectrum.time_name()
                || BufferContext::is_index_name(f.name())
            {
                continue;
            }

            if arr.null_count() == arr.len() && !incremental {
                bin_map.remove(f.name());
                continue;
            }

            let Some(store) = bin_map.get_mut(f.name()) else { continue };

            if store.dtype == BinaryDataArrayType::Unknown {
                log::warn!("Skipping optional array {} of an unsupported data type", f.name());
                bin_map.remove(f.name());
                continue;
            }
            if store.dtype == BinaryDataArrayType::ASCII {
                if !super::utils::append_ascii(store, arr) {
                    log::warn!("Skipping optional array {}: values are not representable as ASCII", f.name());
                    bin_map.remove(f.name());
                }
                continue;
            }

            let has_nulls = arr.null_count() > 0;
            let is_mz_array = matches!(store.name, ArrayType::MZArray);

            macro_rules! extend_array {
                ($buf:ident) => {
                    if $buf.null_count() > 0 {
                        for val in $buf.iter() {
                            store.push(val.unwrap_or_default()).unwrap();
                        }
                    } else {
                        store.extend($buf.values()).unwrap();
                    }
                };
            }

            match f.data_type() {
                DataType::Float32 => {
                    let buf: &Float32Array = arr.as_primitive();
                    if has_nulls {
                        if is_mz_array {
                            if let Some(mz_delta_model) = mz_delta_model {
                                let interpolated = fill_nulls_for(buf, mz_delta_model);
                                store.extend(&interpolated).unwrap();
                                continue;
                            }
                        }
                    }
                    extend_array!(buf);
                }
                DataType::Float64 => {
                    let buf: &Float64Array = arr.as_primitive();
                    if has_nulls {
                        if is_mz_array {
                            if let Some(mz_delta_model) = mz_delta_model {
                                let interpolated = fill_nulls_for(buf, mz_delta_model);
                                store.extend(&interpolated).unwrap();
                                continue;
                            }
                        }
                    }
                    extend_array!(buf);
                }
                DataType::Int32 => {
                    let buf: &Int32Array = arr.as_primitive();
                    extend_array!(buf);
                }
                DataType::Int64 => {
                    let buf: &Int64Array = arr.as_primitive();
                    extend_array!(buf);
                }
                DataType::UInt8 => {
                    let buf: &UInt8Array = arr.as_primitive();
                    extend_array!(buf);
                }
                _ => {}
            }
        }
    }

    fn configure_cache_block_reader<T>(
        builder: ArrowReaderBuilder<T>,
        row_group: usize,
    ) -> ArrowReaderBuilder<T> {
        log::trace!("Loading row group {row_group}");
        let schema = builder.parquet_schema();
        let leaves = schema.columns().iter().enumerate().filter_map(|(i, f)| {
            if f.path().string() != "point.spectrum_time" {
                log::trace!("Adding {f:?} to the point cache");
                Some(i)
            } else {
                None
            }
        });
        let mask = ProjectionMask::leaves(schema, leaves);

        let batch = builder
            .with_row_groups(vec![row_group])
            .with_projection(mask)
            .with_batch_size(usize::MAX);

        batch
    }
}

/// An internal data structure for caching a [`RecordBatch`] corresponding to a complete
/// row group in memory, and reading out slices of the batch. This helps avoid repeated re-parsing
/// of the Parquet file.
pub struct PointDataCacheBlock {
    pub(crate) row_group: RecordBatch,
    pub(crate) row_group_index: usize,
    pub(crate) spectrum_array_indices: Arc<ArrayIndex>,
    pub(crate) last_query_index: Option<u64>,
    pub(crate) last_query_span: Option<(usize, usize)>,
    pub(crate) buffer_context: BufferContext,
}

impl PointDataArrayReader for PointDataCacheBlock {}

impl PointDataCacheBlock {
    pub(crate) fn new(
        row_group: RecordBatch,
        spectrum_array_indices: Arc<ArrayIndex>,
        row_group_index: usize,
        last_query_index: Option<u64>,
        last_query_span: Option<(usize, usize)>,
        buffer_context: BufferContext,
    ) -> Self {
        Self {
            row_group,
            spectrum_array_indices,
            row_group_index,
            last_query_index,
            last_query_span,
            buffer_context,
        }
    }

    pub(crate) fn index_range(&self) -> Option<SimpleInterval<u64>> {
        let points = self.row_group.column(0).as_struct();
        let indices: &UInt64Array = points
            .column_by_name(self.buffer_context.index_name())
            .unwrap()
            .as_primitive::<UInt64Type>();
        let first = indices.iter().flatten().next()?;
        let last = indices.iter().rev().flatten().next()?;
        Some(SimpleInterval::new(first, last))
    }

    pub(crate) fn find_span_for_query(&self, index: u64) -> (Option<usize>, Option<usize>) {
        let mut begin_hint = None;
        let mut end_hint = None;
        if let Some(last_query_index) = self.last_query_index {
            if last_query_index < index {
                begin_hint = Some(self.last_query_span.unwrap().1);
            } else if last_query_index > index {
                end_hint = Some(self.last_query_span.unwrap().1)
            } else if last_query_index == index {
                let (a, b) = self.last_query_span.unwrap();
                begin_hint = Some(a);
                end_hint = Some(b);
            }
        }

        let points = self.row_group.column(0).as_struct();
        let indices: &UInt64Array = points
            .column_by_name(self.buffer_context.index_name())
            .unwrap()
            .as_primitive::<UInt64Type>();
        let bounds = binary_search_arrow_index(indices, index, begin_hint, end_hint);

        let mut start = None;
        let mut end = None;

        if let Some((bstart, bend)) = bounds {
            let at = indices.value(bstart);
            assert_eq!(at, index);
            let at = indices.value(bend - 1);
            assert_eq!(at, index);
            start = Some(bstart);
            end = Some(bend);
        }
        (start, end)
    }

    pub(crate) fn slice_to_arrays_of(
        &mut self,
        index: u64,
        mz_delta_model: Option<&RegressionDeltaModel<f64>>,
    ) -> io::Result<Option<BinaryArrayMap>> {
        let mut bin_map = HashMap::new();
        for v in self.spectrum_array_indices.iter() {
            if v.buffer_format != BufferFormat::Index {
                bin_map.insert(&v.name, v.as_buffer_name().as_data_array(0));
            }
        }

        let (start, end) = self.find_span_for_query(index);

        // A spectrum with NO points is a legitimate query target, not a bug: newer timsTOF (acq
        // software 5.1.x) writes empty frames (`NumPeaks = 0`), and this build converts them. The
        // binary search finds no span for such an index and used to `panic!` — under this crate's
        // `panic = "abort"` profile that terminates the host process on an ordinary random-access
        // read. Return the empty array map the caller already handles instead.
        if start.is_none() || end.is_none() {
            log::debug!("no point span for spectrum {index}; returning empty arrays (empty spectrum)");
            let mut empty = BinaryArrayMap::new();
            for (_, arr) in bin_map {
                empty.add(arr);
            }
            return Ok(Some(empty));
        }

        let points = self.row_group.column(0).as_struct();

        let points = match (start, end) {
            (Some(start), Some(end)) => {
                let len = end - start;
                self.last_query_span = Some((start, end));
                self.last_query_index = Some(index);
                points.slice(start, len)
            }
            (Some(start), None) => {
                self.last_query_span = Some((start, start + 1));
                self.last_query_index = Some(index);
                points.slice(start, 1)
            }
            _ => {
                let mut out = BinaryArrayMap::new();
                for v in bin_map.into_values() {
                    out.add(v);
                }
                return Ok(Some(out));
            }
        };

        Self::populate_arrays_from_struct_array(&points, &mut bin_map, mz_delta_model, false);

        let mut out = BinaryArrayMap::new();
        for v in bin_map.into_values() {
            out.add(v);
        }

        // 3c: reconstruct m/z for grid-encoded (TOF / ims-compact) spectra; see reconstruct_grid_mz.
        reconstruct_grid_mz(&mut out, &self.spectrum_array_indices);
        Ok(Some(out))
    }
}

trait PointQuerySource {
    fn metadata(&self) -> &ParquetMetaData;

    fn parquet_schema(&self) -> Arc<SchemaDescriptor>;

    fn find_row_groups_query<'a, I: SpectrumQueryIndex + 'a>(
        &self,
        index: u64,
        query_index: &'a I,
    ) -> (RowSelection, Vec<usize>) {
        let PageQuery {
            pages,
            row_group_indices,
        } = query_index.query_pages(index);

        // Find which row groups we need to touch and the first possible row to read from relative to the start of the table
        // because all `RowSelection` offsets are w.r.t. the row groups read, not the total possible rows in the table.
        let first_row = if !pages.is_empty() {
            let mut rg_row_skip = 0;
            let meta = self.metadata();
            for i in 0..row_group_indices[0] {
                let rg = meta.row_group(i);
                rg_row_skip += rg.num_rows();
            }
            rg_row_skip
        } else {
            0
        };

        let rows = query_index
            .spectrum_data_index()
            .pages_to_row_selection(&pages, first_row);

        (rows, row_group_indices)
    }

    fn prepare_points_of<'a>(
        schema: Arc<SchemaDescriptor>,
        index: u64,
        array_indices: &'a ArrayIndex,
        context: BufferContext,
    ) -> (
        ArrowPredicateFn<
            impl FnMut(RecordBatch) -> Result<arrow::array::BooleanArray, ArrowError> + 'static,
        >,
        ProjectionMask,
    ) {
        let predicate_mask = ProjectionMask::columns(
            &schema,
            [format!("{}.{}", array_indices.prefix, context.index_name()).as_str()],
        );

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let spectrum_index: &UInt64Array = batch
                .column(0)
                .as_struct()
                .column(0)
                .as_any()
                .downcast_ref()
                .unwrap();

            let it = spectrum_index
                .iter()
                .map(|val| val.is_some_and(|val| val == index));

            Ok(it.map(Some).collect())
        });

        let proj = ProjectionMask::columns(&schema, [array_indices.prefix.as_str()]);
        (predicate, proj)
    }

    fn buffer_context(&self) -> BufferContext;

    fn prepare_predicate_for_index<'a>(
        &self,
        index_range: MaskSet,
        array_indices: &'a ArrayIndex,
    ) -> Box<dyn ArrowPredicate> {
        let sidx = format!(
            "{}.{}",
            array_indices.prefix,
            self.buffer_context().index_name()
        );
        let predicate_mask = ProjectionMask::columns(&self.parquet_schema(), [sidx.as_str()]);

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let root = batch.column(0).as_struct();
            let it = index_range.contains_dy(root.column(0));
            Ok(it)
        });
        Box::new(predicate)
    }

    fn prepare_predicate_for_coordinate<'a>(
        &self,
        coordinate_range: SimpleInterval<f64>,
        array_indices: &'a ArrayIndex,
    ) -> Option<Box<dyn ArrowPredicate>> {
        if let Some(e) = array_indices.get(&self.buffer_context().default_sorted_array()) {
            let predicate_mask = ProjectionMask::columns(&self.parquet_schema(), [e.path.as_str()]);
            Some(Box::new(ArrowPredicateFn::new(
                predicate_mask,
                move |batch| {
                    let root = batch.column(0).as_struct();
                    let it = coordinate_range.contains_dy(root.column(0));
                    Ok(it)
                },
            )))
        } else {
            None
        }
    }

    fn prepare_predicate_for_ion_mobility<'a>(
        &self,
        ion_mobility_range: SimpleInterval<f64>,
        array_indices: &'a ArrayIndex,
    ) -> Option<Box<dyn ArrowPredicate>> {
        if let Some(e) = array_indices.iter().find(|e| e.is_ion_mobility()) {
            let predicate_mask = ProjectionMask::columns(&self.parquet_schema(), [e.path.as_str()]);
            Some(Box::new(ArrowPredicateFn::new(
                predicate_mask,
                move |batch| {
                    let root = batch.column(0).as_struct();
                    let it = ion_mobility_range.contains_dy(root.column(0));
                    Ok(it)
                },
            )))
        } else {
            None
        }
    }

    fn prepare_query<'a, I: SpectrumQueryIndex + 'a>(
        &self,
        index_range: MaskSet,
        coordinate_range: Option<SimpleInterval<f64>>,
        ion_mobility_range: Option<SimpleInterval<f64>>,
        query_index: &'a I,
        array_indices: &'a ArrayIndex,
        query: Option<PageQuery>,
        decode_grid: bool,
    ) -> Option<(RowSelection, Vec<usize>, ProjectionMask, RowFilter)> {
        // A grid-encoded facet has no m/z to push a window into: its m/z column is all NULL (or
        // absent), so the page index built from it covers only the pages of fallback rows — every
        // other page would be SKIPPED — and the row predicate drops every NULL. The caller applies
        // the window after reconstruction instead (`GridMzFilterIter`).
        let grid = if decode_grid { grid_axis_entry(array_indices) } else { None };
        let coordinate_range = if grid.is_some() { None } else { coordinate_range };
        let mut rows = query_index.index_overlaps(&index_range.index_range);

        let query = query.unwrap_or_else(|| query_index.query_pages_overlaps(&index_range));

        if query.is_empty() {
            return None;
        }

        let up_to_first_row = query.get_num_rows_to_skip_for_row_groups(self.metadata());

        let PageQuery {
            row_group_indices,
            pages: _,
        } = query;

        if let Some(coordinate_range) = coordinate_range.as_ref() {
            rows = rows.intersection(&query_index.coordinate_overlaps(coordinate_range));
        }

        // if let Some(ion_mobility_range) = ion_mobility_range.as_ref() {
        //     let im_rows = query_index.ion_mobility_overlaps(&ion_mobility_range);
        //     rows = rows.union(&im_rows);
        // }

        rows.split_off(up_to_first_row as usize);

        let sidx = format!(
            "{}.{}",
            array_indices.prefix,
            self.buffer_context().index_name()
        );

        let mut fields = Vec::new();

        fields.push(sidx);

        if let Some(e) = array_indices.get(&self.buffer_context().default_sorted_array()) {
            fields.push(e.path.to_string());
        }

        if let Some(e) = array_indices.get(&ArrayType::IntensityArray) {
            fields.push(e.path.to_string());
        }

        for v in array_indices.iter() {
            if v.is_ion_mobility() {
                fields.push(v.path.to_string());
                break;
            }
        }

        if let Some(grid) = grid {
            fields.push(grid.path.to_string());
        }

        let proj =
            ProjectionMask::columns(&self.parquet_schema(), fields.iter().map(|s| s.as_str()));

        let mut predicates: Vec<Box<dyn ArrowPredicate>> =
            vec![self.prepare_predicate_for_index(index_range, array_indices)];
        if let Some(coordinate_range) = coordinate_range {
            predicates
                .extend(self.prepare_predicate_for_coordinate(coordinate_range, array_indices));
        }
        if let Some(ion_mobility_range) = ion_mobility_range {
            predicates
                .extend(self.prepare_predicate_for_ion_mobility(ion_mobility_range, array_indices));
        }

        let row_filter = RowFilter::new(predicates);

        Some((rows, row_group_indices, proj, row_filter))
    }
}

#[cfg(feature = "async")]
mod async_impl {
    use super::*;

    use arrow::array::RecordBatchIterator;
    use futures::stream::BoxStream;

    pub(crate) struct AsyncPointDataReader<T: AsyncFileReader + Unpin + Send + 'static>(
        pub(crate) ParquetRecordBatchStreamBuilder<T>,
        pub(crate) BufferContext,
    );

    impl<T: AsyncFileReader + Unpin + Send + 'static> PointQuerySource for AsyncPointDataReader<T> {
        fn metadata(&self) -> &ParquetMetaData {
            self.0.metadata()
        }

        fn parquet_schema(&self) -> Arc<SchemaDescriptor> {
            self.0.metadata().file_metadata().schema_descr_ptr()
        }

        fn buffer_context(&self) -> BufferContext {
            self.1
        }
    }

    impl<T: AsyncFileReader + Unpin + Send + 'static> PointDataArrayReader for AsyncPointDataReader<T> {}

    impl<T: AsyncFileReader + Unpin + Send + 'static> AsyncPointDataReader<T> {
        /// Read the arrays associated with the points of `index`
        pub(crate) async fn read_points_of<'a, I: SpectrumQueryIndex + Debug + 'a>(
            self,
            index: u64,
            query_index: &'a I,
            array_indices: &'a ArrayIndex,
            delta_model: Option<&RegressionDeltaModel<f64>>,
        ) -> io::Result<Option<BinaryArrayMap>> {
            let (rows, row_group_indices) = self.find_row_groups_query(index, query_index);
            let schem = self.parquet_schema();
            let (predicate, proj) = Self::prepare_points_of(schem, index, array_indices, self.1);

            log::trace!("{index} spread across row groups {row_group_indices:?}");

            let mut reader = self
                .0
                .with_row_groups(row_group_indices)
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .with_projection(proj)
                .build()?;

            let mut bin_map = HashMap::new();
            for v in array_indices.iter() {
                if v.buffer_format != BufferFormat::Index {
                    bin_map.insert(&v.name, v.as_buffer_name().as_data_array(1024));
                }
            }

            let mut batches = Vec::new();
            while let Some(batch) = reader.next().await.transpose()? {
                batches.push(batch);
            }

            if !batches.is_empty() {
                let batch =
                    arrow::compute::concat_batches(batches[0].schema_ref(), &batches).unwrap();
                let points = batch.column(0).as_struct();
                Self::populate_arrays_from_struct_array(points, &mut bin_map, delta_model, false);
            }

            let mut out = BinaryArrayMap::new();
            for v in bin_map.into_values() {
                out.add(v);
            }
            // 3c: reconstruct m/z for grid-encoded (TOF / ims-compact) spectra (see slice_to_arrays_of).
            super::reconstruct_grid_mz(&mut out, array_indices);
            Ok(Some(out))
        }

        pub(crate) async fn query_points<'a, I: SpectrumQueryIndex + 'a>(
            self,
            index_range: MaskSet,
            coordinate_range: Option<SimpleInterval<f64>>,
            ion_mobility_range: Option<SimpleInterval<f64>>,
            query_index: &'a I,
            array_indices: &'a ArrayIndex,
            metadata: &'a ReaderMetadata,
        ) -> io::Result<BoxStream<'a, Result<RecordBatch, ArrowError>>> {
            if let Some((rows, row_group_indices, proj, predicate)) = self.prepare_query(
                index_range,
                coordinate_range,
                ion_mobility_range,
                query_index,
                array_indices,
                None,
                // The async reader does not decode grid facets yet (it is not built by the
                // converter); its behaviour is left exactly as it was.
                false,
            ) {
                let schema = self.0.schema().clone();
                let (_, subset) = schema.column_with_name(&array_indices.prefix).unwrap();
                let subset = match subset.data_type() {
                    DataType::Struct(subset) => subset,
                    _ => panic!("Invalid point type"),
                };

                let context = self.1;

                let mut index_column_idx = None;
                let mut coordinate_column_idx = None;

                if matches!(context, BufferContext::Spectrum) {
                    let subset = arrow::datatypes::Schema::new(subset.clone());
                    index_column_idx = subset
                        .column_with_name(BufferContext::Spectrum.index_name())
                        .map(|(i, _)| i);
                    if let Some(coordinate_array_idx) =
                        array_indices.get(&self.buffer_context().default_sorted_array())
                    {
                        coordinate_column_idx = subset
                            .column_with_name(&coordinate_array_idx.path.split(".").last().unwrap())
                            .map(|(i, _)| i);
                    }
                }

                let mut reader = self
                    .0
                    .with_row_groups(row_group_indices)
                    .with_row_selection(rows)
                    .with_projection(proj)
                    .with_row_filter(predicate)
                    .with_batch_size(10_000)
                    .build()?;

                let (send, recv) = tokio::sync::mpsc::unbounded_channel();

                let mut row_groups = futures::stream::FuturesOrdered::new();

                while let Some(batch_reader) = reader.next_row_group().await? {
                    row_groups.push_back(tokio::task::spawn_blocking(|| {
                        let batches: Vec<_> = batch_reader.collect();
                        batches
                    }));
                }

                while let Some(bats) = row_groups.next().await.transpose()? {
                    if !matches!(context, BufferContext::Spectrum)
                        || index_column_idx.is_none()
                        || coordinate_column_idx.is_none()
                    {
                        for bat in bats {
                            send.send(bat).unwrap();
                        }
                    } else {
                        let it = InterpolateIter::new(
                            RecordBatchIterator::new(bats.into_iter(), schema.clone()),
                            metadata,
                            index_column_idx.unwrap(),
                            coordinate_column_idx.unwrap(),
                        );
                        for bat in it {
                            send.send(bat).unwrap();
                        }
                    }
                }

                let reader = tokio_stream::wrappers::UnboundedReceiverStream::new(recv);
                Ok(reader.boxed())
            } else {
                Ok(futures::stream::empty().boxed())
            }
        }

        pub(crate) async fn load_cache_block_into(self, row_group: usize, array_indices: Arc<ArrayIndex>) -> io::Result<PointDataCacheBlock> {
            let builder = Self::configure_cache_block_reader(self.0, row_group);
            let mut builder = builder.build()?;
            let batch = builder.next().await.transpose()?;
            if let Some(batch) = batch {
                Ok(PointDataCacheBlock::new(batch, array_indices, row_group, None, None, self.1))
            } else {
                Err(parquet::errors::ParquetError::General(format!(
                    "Couldn't read row group {row_group}"
                ))
                .into())
            }
        }
    }
}

#[cfg(feature = "async")]
pub(crate) use async_impl::*;

#[derive(Debug)]
pub(crate) struct IndexSplittingIter {
    source: VecDeque<RecordBatch>,
    schema: SchemaRef,
}

impl Iterator for IndexSplittingIter {
    type Item = Result<RecordBatch, arrow::error::ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next()
    }
}

impl IndexSplittingIter {
    #[allow(unused)]
    pub fn new(
        batch: RecordBatch,
        spectrum_index_array_idx: usize,
    ) -> Result<Self, arrow::error::ArrowError> {
        let root = batch.column(0);
        let root = root.as_struct();
        let indices = root.column(spectrum_index_array_idx);
        let parts = arrow::compute::partition(std::slice::from_ref(indices))?;
        let slices = parts.ranges();
        let source = slices
            .into_iter()
            .map(|batch_idx| batch.slice(batch_idx.start, batch_idx.end - batch_idx.start))
            .collect();
        Ok(Self {
            source,
            schema: batch.schema(),
        })
    }

    fn next(&mut self) -> Option<Result<RecordBatch, arrow::error::ArrowError>> {
        self.source.pop_front().map(Ok)
    }

    pub fn empty(schema: SchemaRef) -> Self {
        Self {
            source: Default::default(),
            schema,
        }
    }

    pub fn add_and_split(
        &mut self,
        batch: RecordBatch,
        spectrum_index_array_idx: usize,
    ) -> Result<(), ArrowError> {
        let root = batch.column(0);
        let root = root.as_struct();
        let indices = root.column(spectrum_index_array_idx);
        let parts = arrow::compute::partition(std::slice::from_ref(indices))?;
        let slices = parts.ranges();
        self.source.extend(
            slices
                .into_iter()
                .map(|batch_idx| batch.slice(batch_idx.start, batch_idx.end - batch_idx.start)),
        );
        Ok(())
    }
}

impl RecordBatchReader for IndexSplittingIter {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

pub(crate) struct BatchIterpolater<'a> {
    metadata: &'a ReaderMetadata,
    spectrum_index_idx: usize,
    coordinate_array_idx: usize,
}

impl<'a> BatchIterpolater<'a> {
    pub fn new(
        metadata: &'a ReaderMetadata,
        spectrum_index_idx: usize,
        coordinate_array_idx: usize,
    ) -> Self {
        Self {
            metadata,
            spectrum_index_idx,
            coordinate_array_idx,
        }
    }

    fn check_batch_has_nulls(&self, batch: &RecordBatch) -> bool {
        let root = batch.column(0);
        let root_as = root.as_struct();
        let coordinate_arr = root_as.column(self.coordinate_array_idx);
        coordinate_arr.null_count() > 0
    }

    fn process_batch(&mut self, batch: RecordBatch) -> Result<RecordBatch, ArrowError> {
        let root = batch.column(0);
        let root_as = root.as_struct();
        let index_arr: &UInt64Array = root_as.column(self.spectrum_index_idx).as_primitive();
        let coordinate_arr = root_as.column(self.coordinate_array_idx);

        if index_arr.is_empty() {
            return Ok(batch);
        }

        // Assume that the batch is a single index wide
        let spec_index = index_arr.value(0);
        let model = match self.metadata.model_deltas_for(spec_index as usize) {
            Some(model) => model,
            None => return Ok(batch),
        };

        let coordinate_arr =
            if let Some(coordinate_arr) = coordinate_arr.as_primitive_opt::<Float32Type>() {
                let coordinate_arr: Float32Array = fill_nulls_for(coordinate_arr, &model).into();
                Arc::new(coordinate_arr) as ArrayRef
            } else if let Some(coordinate_arr) = coordinate_arr.as_primitive_opt::<Float64Type>() {
                let coordinate_arr: Float64Array = fill_nulls_for(coordinate_arr, &model).into();
                Arc::new(coordinate_arr) as ArrayRef
            } else {
                todo!()
            };

        let mut cols: Vec<_> = root_as.columns().iter().cloned().collect();
        cols[self.coordinate_array_idx] = coordinate_arr;
        let new_root: ArrayRef = Arc::new(StructArray::new(
            root_as.fields().clone(),
            cols,
            root_as.nulls().cloned(),
        ));

        let (schema, mut batch_parts, _n_rows) = batch.into_parts();
        batch_parts[0] = new_root;
        let batch = RecordBatch::try_new(schema, batch_parts).unwrap();
        return Ok(batch);
    }
}

pub struct InterpolateIter<'a, I: Iterator<Item = Result<RecordBatch, ArrowError>>> {
    source: I,
    spectrum_index_idx: usize,
    interpolator: BatchIterpolater<'a>,
    splitter: IndexSplittingIter,
}

impl<'a, I: Iterator<Item = Result<RecordBatch, ArrowError>> + RecordBatchReader> Iterator
    for InterpolateIter<'a, I>
{
    type Item = Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch()
    }
}

impl<'a, I: Iterator<Item = Result<RecordBatch, ArrowError>> + RecordBatchReader>
    InterpolateIter<'a, I>
{
    pub fn new(
        source: I,
        metadata: &'a ReaderMetadata,
        spectrum_index_idx: usize,
        coordinate_array_idx: usize,
    ) -> Self {
        let interpolator =
            BatchIterpolater::new(metadata, spectrum_index_idx, coordinate_array_idx);
        let schema = source.schema();
        Self {
            source,
            spectrum_index_idx,
            interpolator,
            splitter: IndexSplittingIter::empty(schema),
        }
    }

    pub fn next_batch(&mut self) -> Option<Result<RecordBatch, ArrowError>> {
        let batch = match self.splitter.next() {
            Some(batch) => batch,
            None => {
                let batch = self.source.next()?;
                let batch = match batch {
                    Ok(batch) => batch,
                    Err(e) => return Some(Err(e)),
                };
                if !self.interpolator.check_batch_has_nulls(&batch) {
                    return Some(Ok(batch));
                }
                if let Err(e) = self.splitter.add_and_split(batch, self.spectrum_index_idx) {
                    return Some(Err(e));
                }
                self.splitter.next()?
            }
        };

        let batch = match batch {
            Err(_) => return Some(batch),
            Ok(batch) => batch,
        };

        Some(self.interpolator.process_batch(batch))
    }
}

/// Decode complete, contiguous entries. A Parquet batch can cut a null-delimited
/// run in half, and its stored bounds cannot locate a reconstructed point.
fn query_null_marked_points<'a>(
    reader: ParquetRecordBatchReader,
    metadata: &'a ReaderMetadata,
    index_column: usize,
    coordinate_column: usize,
    intensity_column: Option<usize>,
    windows: [(Option<usize>, Option<SimpleInterval<f64>>); 2],
) -> impl Iterator<Item = Result<RecordBatch, ArrowError>> + Send + 'a {
    let mut entries = reader
        .flat_map(move |result| {
            match result.and_then(|batch| IndexSplittingIter::new(batch, index_column)) {
                Ok(parts) => itertools::Either::Left(parts),
                Err(error) => itertools::Either::Right(std::iter::once(Err(error))),
            }
        })
        .peekable();
    let entity_index = move |batch: &RecordBatch| {
        batch
            .column(0)
            .as_struct()
            .column(index_column)
            .as_primitive::<UInt64Type>()
            .value(0)
    };
    let mut decode = BatchIterpolater::new(metadata, index_column, coordinate_column);
    std::iter::from_fn(move || {
        let batch = match entries.next()? {
            Ok(batch) => batch,
            Err(error) => return Some(Err(error)),
        };
        let entity = entity_index(&batch);
        let schema = batch.schema();
        let mut parts = vec![batch];
        while entries.peek().is_some_and(|next| {
            next.as_ref()
                .is_ok_and(|batch| entity_index(batch) == entity)
        }) {
            parts.push(entries.next().unwrap().unwrap());
        }
        let result = (|| {
            let batch = if parts.len() == 1 {
                parts.pop().unwrap()
            } else {
                arrow::compute::concat_batches(&schema, &parts)?
            };
            let mut batch = if decode.check_batch_has_nulls(&batch) {
                decode.process_batch(batch)?
            } else {
                batch
            };
            if let Some(i) = intensity_column {
                let root = batch.column(0).as_struct();
                let intensity = root.column(i);
                if intensity.null_count() > 0 {
                    macro_rules! replace_nulls {
                        ($dtype:ty) => {{
                            let values = intensity
                                .as_primitive::<$dtype>()
                                .iter()
                                .map(Option::unwrap_or_default);
                            Arc::new(arrow::array::PrimitiveArray::<$dtype>::from_iter_values(
                                values,
                            )) as ArrayRef
                        }};
                    }
                    let intensity = match intensity.data_type() {
                        DataType::Float32 => replace_nulls!(Float32Type),
                        DataType::Float64 => replace_nulls!(Float64Type),
                        DataType::Int32 => replace_nulls!(arrow::datatypes::Int32Type),
                        DataType::Int64 => replace_nulls!(arrow::datatypes::Int64Type),
                        _ => intensity.clone(),
                    };
                    let mut columns = root.columns().to_vec();
                    columns[i] = intensity;
                    batch = RecordBatch::try_new(
                        batch.schema(),
                        vec![Arc::new(StructArray::new(
                            root.fields().clone(),
                            columns,
                            root.nulls().cloned(),
                        ))],
                    )?;
                }
            }
            for (column, window) in &windows {
                if let (Some(column), Some(window)) = (column, window) {
                    let coordinates = batch.column(0).as_struct().column(*column);
                    batch = arrow::compute::filter_record_batch(
                        &batch,
                        &window.contains_dy(coordinates),
                    )?;
                }
            }
            Ok(batch)
        })();
        Some(result)
    })
    .filter(|batch| batch.as_ref().map_or(true, |b| b.num_rows() > 0))
}

mod sync_impl {
    use super::*;

    /// A facet that wraps the behavior for reading point-layout data.
    pub(crate) struct PointDataReader<T: ChunkReader + 'static>(
        pub(crate) ParquetRecordBatchReaderBuilder<T>,
        pub(crate) BufferContext,
    );

    impl<T: ChunkReader + 'static> PointQuerySource for PointDataReader<T> {
        fn metadata(&self) -> &ParquetMetaData {
            self.0.metadata()
        }

        fn parquet_schema(&self) -> Arc<SchemaDescriptor> {
            self.metadata().file_metadata().schema_descr_ptr()
        }

        fn buffer_context(&self) -> BufferContext {
            self.1
        }
    }

    impl<T: ChunkReader + 'static> PointDataArrayReader for PointDataReader<T> {}

    impl<T: ChunkReader + 'static> PointDataReader<T> {
        pub(crate) fn new(arrow_reader_builder: ParquetRecordBatchReaderBuilder<T>, buffer_context: BufferContext) -> Self {
            Self(arrow_reader_builder, buffer_context)
        }

        /// Read the arrays associated with the points of `index`
        pub(crate) fn read_points_of<'a, I: SpectrumQueryIndex + 'a>(
            self,
            index: u64,
            query_index: &'a I,
            array_indices: &'a ArrayIndex,
            delta_model: Option<&RegressionDeltaModel<f64>>,
        ) -> io::Result<Option<BinaryArrayMap>> {
            let (rows, row_group_indices) = self.find_row_groups_query(index, query_index);
            let schem = self.parquet_schema();
            let (predicate, proj) = Self::prepare_points_of(schem, index, array_indices, self.1);

            log::trace!("{index} spread across row groups {row_group_indices:?}");

            let reader = self
                .0
                .with_row_groups(row_group_indices)
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .with_projection(proj)
                .build()?;

            let mut bin_map = HashMap::new();
            for v in array_indices.iter() {
                if v.buffer_format != BufferFormat::Index {
                    bin_map.insert(&v.name, v.as_buffer_name().as_data_array(1024));
                }
            }

            let batches: Vec<_> = reader.flatten().collect();
            if !batches.is_empty() {
                let batch =
                    arrow::compute::concat_batches(batches[0].schema_ref(), &batches).unwrap();
                let points = batch.column(0).as_struct();
                Self::populate_arrays_from_struct_array(points, &mut bin_map, delta_model, false);
            }

            let mut out = BinaryArrayMap::new();
            for v in bin_map.into_values() {
                out.add(v);
            }
            // 3c: reconstruct m/z for grid-encoded (TOF / ims-compact) spectra (see slice_to_arrays_of).
            super::reconstruct_grid_mz(&mut out, array_indices);
            Ok(Some(out))
        }

        pub(crate) fn query_points<'a, I: SpectrumQueryIndex + 'a>(
            self,
            index_range: MaskSet,
            coordinate_range: Option<SimpleInterval<f64>>,
            ion_mobility_range: Option<SimpleInterval<f64>>,
            query_index: &'a I,
            array_indices: &'a ArrayIndex,
            metadata: &'a ReaderMetadata,
            query: Option<PageQuery>,
        ) -> io::Result<Box<dyn Iterator<Item = Result<RecordBatch, ArrowError>> + 'a + Send>>
        {
            let context = self.1;
            let coordinate = array_indices.get(&context.default_sorted_array());
            let null_marked = coordinate.is_some_and(|entry| {
                entry.transform == Some(crate::buffer_descriptors::BufferTransform::NullInterpolate)
            });
            if let Some((rows, row_group_indices, proj, predicate)) = self.prepare_query(
                index_range.into(),
                if null_marked { None } else { coordinate_range },
                if null_marked { None } else { ion_mobility_range },
                query_index,
                array_indices,
                query,
                true,
            ) {
                let it: ParquetRecordBatchReader = self
                    .0
                    .with_row_groups(row_group_indices)
                    .with_row_selection(rows)
                    .with_projection(proj)
                    .with_row_filter(predicate)
                    .with_batch_size(10_000)
                    .build()?;

                // Grid-encoded facet: reconstruct m/z from the grid column, THEN apply the window.
                if let Some(grid) = grid_axis_entry(array_indices) {
                    return Ok(Box::new(GridMzFilterIter::new(
                        it,
                        grid,
                        array_indices.get(&context.default_sorted_array()).map(|e| e.path.as_str()),
                        context,
                        coordinate_range,
                        metadata.spectra.grid_coefficients.as_ref(),
                    )));
                }

                let schema = it.schema();
                let Some((_, root)) = schema.column_with_name(&array_indices.prefix) else {
                    return Ok(Box::new(it));
                };
                let DataType::Struct(fields) = root.data_type() else {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "point layout root is not a struct"));
                };
                let index_column_idx = fields.find(context.index_name()).map(|(i, _)| i);
                let column_index = |path: &str| fields.find(path.rsplit('.').next().unwrap_or(path)).map(|(i, _)| i);
                let coordinate_column_idx = coordinate.and_then(|entry| column_index(&entry.path));
                if let (Some(index), Some(axis)) = (index_column_idx, coordinate_column_idx)
                    && null_marked
                {
                    let intensity = array_indices.get(&ArrayType::IntensityArray)
                        .and_then(|entry| column_index(&entry.path));
                    let mobility = array_indices.iter().find(|entry| entry.is_ion_mobility())
                        .and_then(|entry| column_index(&entry.path));
                    let windows = [(Some(axis), coordinate_range), (mobility, ion_mobility_range)];
                    return Ok(Box::new(query_null_marked_points(
                        it, metadata, index, axis, intensity, windows,
                    )));
                }

                // We don't have spectra in this reader, or we do but they don't have an m/z axis
                if !matches!(context, BufferContext::Spectrum)
                    || index_column_idx.is_none()
                    || coordinate_column_idx.is_none()
                {
                    return Ok(Box::new(it));
                }

                Ok(Box::new(InterpolateIter::new(
                    it,
                    metadata,
                    index_column_idx.unwrap(),
                    coordinate_column_idx.unwrap(),
                )))
            } else {
                Ok(Box::new(std::iter::empty()))
            }
        }

        pub(crate) fn load_cache_block_into(self, row_group: usize, array_indices: Arc<ArrayIndex>) -> io::Result<PointDataCacheBlock> {
            let ctx = self.buffer_context();
            let builder = Self::configure_cache_block_reader(self.0, row_group);

            let batch = builder.build()?.flatten().next();
            if let Some(batch) = batch {
                Ok(PointDataCacheBlock::new(batch, array_indices, row_group, None, None, ctx))
            } else {
                Err(parquet::errors::ParquetError::General(format!(
                    "Couldn't read row group {row_group}"
                ))
                .into())
            }
        }
    }
}

pub(crate) use sync_impl::*;

#[cfg(test)]
mod per_spectrum_grid_stamp_tests {
    use super::schema_declares_per_spectrum_grid;
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use std::collections::HashMap;

    fn tof(stamped: bool) -> Field {
        let mut md = HashMap::from([
            ("transform".to_string(), "MS:1003825".to_string()),
            ("mzpeak:transform_params".to_string(), "9.9997,4.91e-5".to_string()),
        ]);
        if stamped {
            md.insert("mzpeak:transform_params_per_spectrum".to_string(), "tof_c0,tof_c1".to_string());
        }
        Field::new("tof", DataType::Int32, true).with_metadata(md)
    }

    fn point_schema(stamped: bool) -> Schema {
        let point = Field::new(
            "point",
            DataType::Struct(Fields::from(vec![
                Field::new("spectrum_index", DataType::UInt64, true),
                tof(stamped),
                Field::new("intensity", DataType::Float32, true),
            ])),
            true,
        );
        Schema::new(vec![point])
    }

    /// The stamp is found on the nested grid column (point layout) and inside a chunk's list column;
    /// a legacy chord-only facet (transform + run-wide params, no stamp) is NOT per-spectrum.
    #[test]
    fn stamp_is_found_nested_and_absent_on_legacy_facets() {
        assert!(schema_declares_per_spectrum_grid(&point_schema(true)));
        assert!(!schema_declares_per_spectrum_grid(&point_schema(false)));
        let chunk = Field::new(
            "chunk",
            DataType::Struct(Fields::from(vec![
                Field::new("spectrum_index", DataType::UInt64, true),
                Field::new("tof_chunk_values", DataType::List(tof(true).into()), true),
            ])),
            true,
        );
        assert!(schema_declares_per_spectrum_grid(&Schema::new(vec![chunk])));
        assert!(!schema_declares_per_spectrum_grid(&Schema::empty()));
    }
}
