use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayRef, AsArray, RecordBatch, StructArray, new_null_array},
    datatypes::{DataType, Field, FieldRef, Fields, Schema, SchemaRef, UInt64Type},
};
use mzdata::{params::Unit, prelude::BuildArrayMapFrom, spectrum::ArrayType};

/// General memory safeguard: flush a writer's in-RAM array buffers once their approximate byte size
/// crosses this threshold — independent of spectrum or point counts, so it adapts to any dtype or
/// spectrum size. Tunable via `$MZPC_FLUSH_MEM_MB` (default 128 MB).
pub(crate) static FLUSH_MEM_BYTES: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    std::env::var("MZPC_FLUSH_MEM_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(128)
        * 1024
        * 1024
});

use crate::{
    BufferContext, BufferName, ToMzPeakDataSeries,
    buffer_descriptors::{BufferOverrideTable, BufferPriority, BufferTransform},
    chunk_series::{ArrowArrayChunk, ChunkingStrategy},
    filter::{drop_where_column_is_zero_run_arrays, nullify_at_zero_pair_arrays},
    grid::{GridEncoding, GridPolicy, GridPolicyTable},
    peak_series::{
        ArrayIndex, ArrayIndexEntry, BufferFormat, INTENSITY_ARRAY, MZ_ARRAY, TIME_ARRAY, WAVELENGTH_ARRAY,
    },
    spectrum::AuxiliaryArray,
};

/// The precision-twin identity of a field: `(array_accession, buffer_format)`. Two fields with the
/// same key are the SAME logical column stored at different precisions (e.g. a sampled `intensity_f64`
/// beside the f32 `intensity`, both `buffer_format=point`) — exactly one may survive. The
/// `buffer_format` component is essential: a chunked array legitimately spreads ONE `array_accession`
/// across several columns with DIFFERENT formats (`chunk_start`/`chunk_end`/`chunk_values`/
/// `chunk_transform`), which must NOT be collapsed. `None` for structural columns (the index) with no
/// accession — those keep name-based dedup.
///
/// VENDORED PATCH (mzPeakConverter, Draft 6): a chromatogram field's key holds its `unit` too. The
/// spec: "If there are intensity arrays with different units [...] they must be defined as separate
/// arrays in the array index". Keyed without it, a sampled `intensity` in counts per second
/// (MS:1000814) collapsed into the detector-counts column and its values were indexed as counts.
fn logical_array_key(f: &Field) -> Option<(&str, &str, &str)> {
    let meta = f.metadata();
    let acc = meta.get("array_accession").map(String::as_str).filter(|s| !s.is_empty())?;
    let fmt = meta.get("buffer_format").map(String::as_str).unwrap_or("");
    let chromatogram = meta.get("context").is_some_and(|c| c == &BufferContext::Chromatogram.to_string());
    let unit = if chromatogram { meta.get("unit").map(String::as_str).unwrap_or("") } else { "" };
    Some((acc, fmt, unit))
}

/// Rank a field's `buffer_priority` (primary > secondary > unmarked) for coalescing.
fn field_priority_rank(f: &Field) -> u8 {
    match f.metadata().get("buffer_priority").map(String::as_str) {
        Some("primary") => 2,
        Some("secondary") => 1,
        _ => 0,
    }
}

/// Rank a dtype by width, used only as an equal-priority tiebreak so the surviving column is wide
/// enough that any write-time coercion widens (lossless) rather than narrows.
fn dtype_width_rank(dt: &DataType) -> u8 {
    match dt {
        DataType::Float64 | DataType::Int64 | DataType::UInt64 => 8,
        DataType::Float32 | DataType::Int32 | DataType::UInt32 => 4,
        DataType::Int16 | DataType::UInt16 => 2,
        DataType::Int8 | DataType::UInt8 => 1,
        _ => 0,
    }
}

/// DELIBERATE DEVIATION (not upstream): the field that survives when `new` collides with
/// `existing` on one logical array at equal priority. Upstream keeps the wider dtype, which ties
/// int32 with float32 and int64 with float64 and ranks a chunked `LargeList` at nothing, so the
/// first sampled spectrum's type survived and every later value of another type was cast into it:
/// 40,000 of 80,000 floats of a file whose intensity arrays switch from 32-bit integers to 64-bit
/// floats were stored as the int32 maximum. The survivor's value type (the list item of a chunked
/// field, the column of a point field) holds both sampled types: both integer widths → int64, both
/// float widths → float64, an integer type beside a float type → float64. Where neither field has
/// that type, one is rebuilt from `new`'s [`BufferName`] with it (`intensity_f64_dc` for an
/// `intensity_i32_dc` beside an `intensity_f32_dc`). Other shapes keep the width rule.
fn holding_field(context: BufferContext, existing: &FieldRef, new: &FieldRef) -> FieldRef {
    fn value_type(field: &FieldRef) -> (&DataType, Option<&FieldRef>) {
        match field.data_type() {
            DataType::LargeList(item) => (item.data_type(), Some(item)),
            other => (other, None),
        }
    }
    let is_int = |t: &DataType| matches!(t, DataType::Int32 | DataType::Int64);
    let is_float = |t: &DataType| matches!(t, DataType::Float32 | DataType::Float64);
    let ((have, _), (seen, item)) = (value_type(existing), value_type(new));
    if !((is_int(have) || is_float(have)) && (is_int(seen) || is_float(seen))) {
        return if dtype_width_rank(new.data_type()) > dtype_width_rank(existing.data_type()) { new.clone() } else { existing.clone() };
    }
    let (merged, dtype) = if is_int(have) && is_int(seen) {
        (DataType::Int64, mzdata::spectrum::BinaryDataArrayType::Int64)
    } else {
        (DataType::Float64, mzdata::spectrum::BinaryDataArrayType::Float64)
    };
    if *have == merged {
        return existing.clone();
    }
    if *seen == merged {
        return new.clone();
    }
    let Some(mut name) = BufferName::from_field(context, new.clone()) else { return new.clone() };
    name.dtype = dtype;
    let data_type = match item {
        Some(item) => DataType::LargeList(Arc::new(item.as_ref().clone().with_data_type(merged))),
        None => merged,
    };
    log::debug!("{} and {} sampled for one array: the column is {data_type}", existing.name(), new.name());
    Arc::new(Field::new(name.to_string(), data_type, new.is_nullable()).with_metadata(name.as_field_metadata()))
}

pub trait ArrayBufferWriter {
    /// Whether the buffer describes a spectrum or chromatogram
    fn buffer_context(&self) -> BufferContext;
    /// The Arrow schema this buffer is embedded in
    fn schema(&self) -> &SchemaRef;
    /// The individual fields in this buffer's schema
    fn fields(&self) -> &Fields;
    /// The name of the prefix in the schema for these fields
    fn prefix(&self) -> &str;

    /// Whether or not to write a separate time series for each entry
    fn include_time(&self) -> bool;

    /// The path in the schema to reach the spectrum index column
    fn index_path(&self) -> String {
        format!("{}.{}", self.prefix(), self.buffer_context().index_name())
    }

    /// Add the provided `arrays` belonging to `fields` to the buffer
    fn add_arrays(
        &mut self,
        fields: Fields,
        arrays: Vec<ArrayRef>,
        size: usize,
        is_profile: bool,
    ) -> usize;

    /// Whether or not to use a gapped sparse encoding, filling zero-intensity points with nulls left
    /// after zero intensity runs were dropped ([`ArrayBufferWriter::drop_zero_intensity`]).
    fn nullify_zero_intensity(&self) -> bool;

    /// Whether or not to drop runs of zero-intensity points from profile data, leaving only one zero-intensity
    /// point flanking the gaps.
    fn drop_zero_intensity(&self) -> bool;

    /// Add a peak list to the buffer.
    ///
    /// This might call [`ArrayBufferWriter::add_arrays`].
    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize);

    /// The number of distinct blocks of data points buffered
    fn num_chunks(&self) -> usize;

    /// Drain the internal buffers into a sequence of [`RecordBatch`]
    fn drain(&mut self) -> impl Iterator<Item = RecordBatch>;

    /// Convert a flat [`RecordBatch`] to a nested [`RecordBatch`] under `prefix`
    /// and fill any missing top-level arrays in `schema` with null arrays.
    fn promote_record_batch_to_struct(
        prefix: &str,
        batch: RecordBatch,
        schema: SchemaRef,
    ) -> RecordBatch {
        let num_rows = batch.num_rows();
        let batch_schema = batch.schema();
        let mut batch = Some(batch);
        let mut arrays = Vec::with_capacity(schema.fields().len());

        /*
        Search the host schema for this buffer's prefix, and fill in those arrays with
        the incoming batch of data. Otherwise fill those rows with nulls. In the simplest
        case, those branches do not exist.

        NB: When things are really messed up, this can lead to misleading error messages
        implying that the prefix is missing from the batch's schema. This is where the
        prefix is *added* to the incoming data! In that case, it's usually that the arrays
        are in a different order.
        */
        for f in schema.fields().iter() {
            if f.name() == prefix {
                if let Some(mut batch) = batch.take() {
                    let mut columns = Vec::with_capacity(batch.num_columns());
                    if let DataType::Struct(fields_of) = f.data_type() {
                        for col in fields_of.iter() {
                            if let Some(col) = batch.column_by_name(col.name()).cloned() {
                                columns.push(col);
                            } else {
                                log::trace!(
                                    "{col:?} was not found in the schema, populating with {num_rows} nulls"
                                );
                                columns
                                    .push(arrow::array::new_null_array(col.data_type(), num_rows));
                            }
                        }
                        batch =
                            RecordBatch::try_new(Arc::new(Schema::new(fields_of.clone())), columns)
                                .unwrap();
                    }
                    let x = Arc::new(StructArray::from(batch));
                    arrays.push(x as ArrayRef);
                }
            } else {
                arrays.push(new_null_array(f.data_type(), num_rows));
            }
        }
        RecordBatch::try_new(schema.clone(), arrays).unwrap_or_else(|e| {

            // Try to explain why the schema failed to be projected onto the arrays:
            match schema.field_with_name(prefix) {
                // We found the prefix data type, so we can show
                Ok(subset) => {
                    if let DataType::Struct(fields) = subset.data_type() {
                        let expected = Schema::new(fields.clone());
                        log::error!("Expected: {expected:#?}");
                        log::error!("Received: {:#?}", batch_schema);
                    } else {
                        log::error!("Expected data type is malformed: {prefix} => {subset:?}, expected struct/group")
                    }
                }
                Err(e2) => {
                    log::error!("Expected data type is malformed: {prefix} not found: {e2}")
                }
            }
            panic!("Failed to convert arrays to record batch: {e:#?}");
        })
    }

    /// Get the override table to control how array data types should be mapped to [`BufferName`]
    fn overrides(&self) -> &BufferOverrideTable;

    fn series_index_array_entry(&self) -> ArrayIndexEntry {
        ArrayIndexEntry::new(
            self.buffer_context(),
            self.index_path().to_string(),
            self.buffer_context().index_name().to_string(),
            DataType::UInt64,
            ArrayType::IndexArray,
            Unit::Unknown,
            BufferFormat::Index,
            None,
            None,
            Some(BufferPriority::Primary),
            Some(0))
    }

    fn series_time_array_entry(&self) -> ArrayIndexEntry {
        ArrayIndexEntry::new(
            self.buffer_context(),
            format!("{}.{}", self.prefix(), self.buffer_context().time_name()),
            self.buffer_context().time_name().to_string(),
            DataType::Float64,
            ArrayType::TimeArray,
            Unit::Minute,
            BufferFormat::Index,
            None,
            None,
            Some(BufferPriority::Primary),
            None)
    }

    /// Convert the registered set of [`BufferName`] embedded in the Arrow schema.
    ///
    /// If the column doesn't have any Arrow metadata, it will not be tracked.
    fn as_array_index(&self) -> ArrayIndex {
        let mut array_index: ArrayIndex =
            ArrayIndex::new(self.prefix().to_string(), HashMap::new());
        array_index.push(self.series_index_array_entry());
        if self.include_time() {
            array_index.push(self.series_time_array_entry());
        }
        if let Ok(sub) = self.schema().field_with_name(self.prefix()).cloned() {
            if let DataType::Struct(fields) = sub.data_type() {
                for f in fields.iter() {
                    if let Some(buffer_name) =
                        BufferName::from_field(self.buffer_context(), f.clone())
                    {
                        let aie = ArrayIndexEntry::from_buffer_name(
                            self.prefix().to_string(),
                            buffer_name,
                            Some(f),
                        );
                        array_index.push(aie);
                    }
                }
            }
        }
        if log::log_enabled!(log::Level::Trace) {
            log::trace!(
                "{} array indices: {}",
                self.buffer_context(),
                array_index.to_json()
            );
        }
        array_index
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>>;

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>>;

    fn set_current_grid_for(&mut self, array_type: ArrayType, grid: Option<GridEncoding>) -> bool {
        if let Some(m) = self.grid_policies_mut() {
            if let Some(policy) = m.get_mut(&array_type) {
                policy.set_current_grid(grid);
                return true;
            }
        }
        return false;
    }

    fn clear_current_grids(&mut self) {
        if let Some(policies) = self.grid_policies_mut() {
            policies.iter_mut().for_each(|(_, p)| p.current_grid = None);
        }
    }

    fn point_count(&self) -> u64;
    fn point_count_mut(&mut self) -> &mut u64;

    /// One past the largest series (spectrum / chromatogram) index with at least one row in THIS
    /// buffer over its whole lifetime (drains do not reset it), and 0 when nothing was stored. This
    /// is what the facet's `<entity>_count` footer key means: an index bound over the rows in this
    /// file, so `0..count` reaches every entity the file holds even though its indices are sparse
    /// (a mixed run splits its spectra across two data facets). Never the run total, which lives on
    /// the primary metadata facet. See mzPeakConverter issue #1.
    fn entry_count(&self) -> u64;
}

/// Tracks [`ArrayBufferWriter::entry_count`]: one past the largest series index stored with at
/// least one row. A series handed in with zero rows does not raise it.
#[derive(Debug, Default, Clone)]
pub struct EntryCounter {
    count: u64,
}

impl EntryCounter {
    fn note(&mut self, series_index: Option<u64>, rows: usize) {
        if rows == 0 {
            return;
        }
        match series_index {
            Some(i) => self.count = self.count.max(i + 1),
            // No index column in the batch (should not happen for a spectrum/chromatogram facet):
            // count the call rather than silently under-report, and say so.
            None => {
                log::debug!("entry_count: batch without an index column — counting the call");
                self.count += 1;
            }
        }
    }
}

/// VENDORED PATCH (mzPeakConverter D15): what a buffer's writes changed in the signal they were
/// handed, so a converter declares the transformations that happened (`transformations` in the
/// archive index) rather than the ones it configured. Counted over the buffer's lifetime.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SignalTally {
    /// Series whose zero-intensity runs were compacted: at least one point dropped.
    pub zero_runs_masked: u64,
    /// Chunk rows stored with the lossy numpress-linear codec.
    pub numpress_chunks: u64,
    /// Series that arrived out of main-axis order and were re-sorted before they were stored.
    pub resorted: u64,
    /// DELIBERATE DEVIATION (mzPeakConverter, fidelity declarations): delta-encoded m/z chunk rows
    /// whose last value is more than twice their first, or that do not start above zero
    /// ([`delta_chunks_at_risk`]). In such a chunk `b + fl(a − b) == a` is not guaranteed for
    /// 64-bit values, so a decoded m/z can be one unit in the last place off.
    pub delta_chunks_at_risk: u64,
}

impl std::ops::AddAssign for SignalTally {
    fn add_assign(&mut self, rhs: Self) {
        self.zero_runs_masked += rhs.zero_runs_masked;
        self.numpress_chunks += rhs.numpress_chunks;
        self.resorted += rhs.resorted;
        self.delta_chunks_at_risk += rhs.delta_chunks_at_risk;
    }
}

/// DELIBERATE DEVIATION (mzPeakConverter, fidelity declarations): how many rows of a batch of chunk
/// columns are delta-encoded (`MS:1003089`) m/z chunks that are not exact by construction: bounds
/// `[start, end]` with `end > 2·start`, or `start` not above zero. The rule and the columns are the
/// ones the converter's `fidelity` block reads back from the finished facet (64-bit float
/// `mz_chunk_start` / `mz_chunk_end`, `chunk_encoding`), so the count taken here, before the facet
/// is closed, is the count that block reports. Zero for a batch without those columns.
fn delta_chunks_at_risk(fields: &Fields, arrays: &[ArrayRef]) -> u64 {
    let column = |name: &str| fields.iter().position(|f| f.name() == name).and_then(|i| arrays.get(i));
    let (Some(starts), Some(ends), Some(encodings)) = (column("mz_chunk_start"), column("mz_chunk_end"), column("chunk_encoding")) else {
        return 0;
    };
    let (Some(starts), Some(ends), Some(encodings)) = (
        starts.as_primitive_opt::<arrow::datatypes::Float64Type>(),
        ends.as_primitive_opt::<arrow::datatypes::Float64Type>(),
        encodings.as_string_opt::<i32>(),
    ) else {
        return 0;
    };
    let delta = crate::param::curie_to_string(&crate::chunk_series::DELTA_ENCODE);
    (0..encodings.len())
        .filter(|&i| !(starts.is_null(i) || ends.is_null(i) || encodings.is_null(i)) && encodings.value(i) == delta)
        .filter(|&i| !(starts.value(i) > 0.0 && ends.value(i) <= 2.0 * starts.value(i)))
        .count() as u64
}

/// The series index carried by an `add_arrays` batch: the (constant) `<entity>_index` column's
/// first value. `None` when the column is absent, empty, or null.
fn series_index_of(fields: &Fields, arrays: &[ArrayRef], index_name: &str) -> Option<u64> {
    let (i, _) = fields.find(index_name)?;
    let col = arrays.get(i)?;
    let col = col.as_any().downcast_ref::<arrow::array::UInt64Array>()?;
    (!col.is_empty() && !col.is_null(0)).then(|| col.value(0))
}

/// A data buffer for the `point layout`
#[derive(Debug)]
pub struct PointBuffers {
    /// The materialized columns
    peak_array_fields: Fields,
    buffer_context: BufferContext,
    /// The complete schema for this table
    schema: SchemaRef,
    /// The name of the top-level node for this group
    prefix: String,
    /// Field name to chunks of array data for each column
    array_chunks: HashMap<String, Vec<ArrayRef>>,
    overrides: BufferOverrideTable,
    null_zeros: bool,
    include_time: bool,
    point_count: u64,
    entries: EntryCounter,
    tally: SignalTally,
    nullable_targets: Vec<usize>,
    drop_zero_columns: Vec<usize>,
}

impl PointBuffers {
    pub fn len(&self) -> usize {
        self.array_chunks
            .values()
            .map(|v| v.iter().map(|s| s.len()).sum::<usize>())
            .max()
            .unwrap_or_default()
    }

    /// Approximate in-RAM byte size of all currently-buffered arrays. The general,
    /// dtype-agnostic flush trigger (independent of spectrum/point counts).
    pub fn memory_size(&self) -> usize {
        self.array_chunks
            .values()
            .flat_map(|v| v.iter())
            .map(|a| a.get_array_memory_size())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.array_chunks.values().all(|v| v.is_empty())
    }

    pub fn num_chunks(&self) -> usize {
        self.array_chunks
            .values()
            .map(|v| v.len())
            .next()
            .unwrap_or_default()
    }

    pub fn promote_batch(&self, batch: RecordBatch, schema: SchemaRef) -> RecordBatch {
        let num_rows = batch.num_rows();
        let mut batch = Some(batch);
        let mut arrays = Vec::with_capacity(schema.fields().len());
        for f in schema.fields().iter() {
            if f.name() == self.prefix.as_str() {
                if let Some(batch) = batch.take() {
                    let x = Arc::new(StructArray::from(batch));
                    arrays.push(x as ArrayRef);
                }
            } else {
                arrays.push(new_null_array(f.data_type(), num_rows));
            }
        }

        RecordBatch::try_new(schema, arrays).unwrap()
    }

    /// Find an existing schema column whose array type + data type match `f`, ignoring unit. A
    /// source may emit the same logical array (e.g. intensity) with a unit label that drifts between
    /// spectra ("number of counts" vs "number of detector counts"), producing a BufferName that the
    /// schema sampler — which only inspects a handful of control-point spectra — never saw. Rather
    /// than crash, route such a field into its canonical facet column (the facet has one column per
    /// array type + dtype). Returns the target column key, or None if nothing matches.
    fn fallback_field(&self, f: &Field) -> Option<(String, DataType)> {
        let want_acc = f.metadata().get("array_accession");
        let want_name = f.metadata().get("array_name");
        self.peak_array_fields
            .iter()
            .find(|cand| {
                self.array_chunks.contains_key(cand.name())
                    && if want_acc.is_some() {
                        cand.metadata().get("array_accession") == want_acc
                    } else {
                        cand.metadata().get("array_name") == want_name
                    }
            })
            .map(|cand| (cand.name().to_string(), cand.data_type().clone()))
    }

    /// Route `arr`/`f` to its canonical schema column when the exact BufferName is absent, casting
    /// the array to the column's dtype if needed (numeric casts: a later spectrum encoding intensity
    /// as f32 lands in an f64 column, or vice versa). Returns `(key, possibly-cast array)`, or panics
    /// when no array of the same type exists at all (a genuinely unexpected field).
    fn route_unexpected(&self, f: &Field, arr: ArrayRef, label: &str) -> (String, ArrayRef) {
        match self.fallback_field(f) {
            Some((key, dt)) => {
                let arr = if arr.data_type() == &dt {
                    arr
                } else {
                    crate::peak_series::cast_saturating(&arr, &dt).unwrap_or(arr)
                };
                log::debug!("Routing variant field {label} to canonical column {key}");
                (key, arr)
            }
            None => panic!("Unexpected field {f:?}"),
        }
    }

    pub fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        let n_pts = peaks.len();
        let (fields, chunks) = T::to_arrays(series_index, series_time, peaks, &self.overrides);
        let mut visited = HashSet::new();
        for (f, arr) in fields.iter().zip(chunks.into_iter()) {
            let name = BufferName::from_field(self.buffer_context, f.clone())
                .map(|b| b.to_string())
                .unwrap_or(f.name().to_string());
            let (key, arr) = if self.array_chunks.contains_key(&name) {
                (name, arr)
            } else {
                self.route_unexpected(f, arr, &name)
            };
            self.array_chunks.get_mut(&key).unwrap().push(arr);
            visited.insert(key);
        }

        for (f, chunk) in self.array_chunks.iter_mut() {
            if !visited.contains(f) {
                if let Some(t) = chunk.first().map(|a| a.data_type()).or_else(|| {
                    self.peak_array_fields
                        .iter()
                        .find(|a| a.name() == f)
                        .map(|a| a.data_type())
                }) {
                    chunk.push(new_null_array(t, n_pts));
                }
            }
        }
        self.point_count += n_pts as u64;
        self.entries.note(Some(series_index), n_pts);
        (Vec::new(), n_pts)
    }

    pub fn add_arrays(
        &mut self,
        fields: Fields,
        mut arrays: Vec<ArrayRef>,
        _size: usize,
        is_profile: bool,
    ) -> usize {
        let series_index = series_index_of(&fields, &arrays, self.buffer_context.index_name());
        let mut drop_index = None;
        if is_profile && self.drop_zero_intensity() {
            for i in self.drop_zero_columns.iter() {
                let drop_at = &self.fields()[*i];
                if let Some((j, _)) = fields.find(drop_at.name()) {
                    drop_index = Some(j);
                }
            }
            if let Some(j) = drop_index {
                arrays = drop_where_column_is_zero_run_arrays(&arrays, j).unwrap();
                if self.null_zeros {
                    let mut null_at_indices = Vec::new();
                    for i in self.nullable_targets.iter() {
                        let null_at = &self.fields()[*i];
                        if let Some((j, _)) = fields.find(null_at.name()) {
                            null_at_indices.push(j);
                        }
                    }
                    arrays = nullify_at_zero_pair_arrays(arrays, j, &null_at_indices).unwrap();
                }
            }
        }

        let index_of_insertion = arrays
            .first()
            .and_then(|arr| arr.as_primitive::<UInt64Type>().iter().next()?);
        let n = arrays.iter().map(|v| v.len()).next().unwrap_or_default();

        let mut visited: HashSet<String> = HashSet::new();
        for (f, arr) in fields.iter().zip(arrays) {
            if arr.len() != n {
                log::error!("{} is length {}, expected {n}", f.name(), arr.len());
            }
            let (key, arr) = if self.array_chunks.contains_key(f.name()) {
                (f.name().to_string(), arr)
            } else {
                self.route_unexpected(f, arr, f.name())
            };
            self.array_chunks.get_mut(&key).unwrap().push(arr);
            visited.insert(key);
        }

        let mut filled = 0;
        for (f, chunk) in self.array_chunks.iter_mut() {
            if !visited.contains(f) {
                if let Some(t) = chunk.first().map(|a| a.data_type()).or_else(|| {
                    self.peak_array_fields
                        .iter()
                        .find(|a| a.name() == f)
                        .map(|a| a.data_type())
                }) {
                    filled += 1;
                    // `n`, not `size`: when the zero-intensity-run drop above shortened the present
                    // arrays, a null column padded to the ORIGINAL point count no longer matches
                    // them and `drain` panics building the record batch ("all columns in a record
                    // batch must have the same length"). Reached whenever a facet leaves a column
                    // absent per spectrum — a gridded profile facet with an f64 fallback column.
                    chunk.push(new_null_array(t, n));
                } else {
                    log::error!("Failed to store a value for {f}");
                }
            }
        }
        if filled > 0 {
            log::trace!("Filled {filled} columns with nulls for {index_of_insertion:?}");
        }
        // Counted here, not in the `ArrayBufferWriter` impl: this inherent method shadows the
        // trait one, so enum dispatch (`ArrayBufferWriterVariants`) lands here directly and the
        // trait's increment never ran. `n` is rows actually stored (may be < `size` after the
        // zero-intensity drop).
        self.point_count += n as u64;
        self.entries.note(series_index, n);
        n
    }

    pub fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        // #3 (invariant): the facet must carry at most one column per logical array (`array_accession`).
        // Enforced in debug builds so a future regression in schema assembly is caught at the source.
        #[cfg(debug_assertions)]
        {
            let mut seen = std::collections::HashSet::new();
            for f in self.peak_array_fields.iter() {
                if let Some(key) = logical_array_key(f) {
                    debug_assert!(
                        seen.insert((key.0.to_string(), key.1.to_string(), key.2.to_string())),
                        "one-column-per-array invariant violated: (accession {}, format {}, chromatogram unit {:?}) appears twice in facet columns {:?}",
                        key.0, key.1, key.2,
                        self.peak_array_fields.iter().map(|f| f.name()).collect::<Vec<_>>()
                    );
                }
            }
        }
        let n_chunks = self.num_chunks();
        let mut chunks: Vec<Vec<ArrayRef>> = Vec::with_capacity(n_chunks);
        chunks.resize(n_chunks, Vec::new());
        for f in self.peak_array_fields.iter() {
            let series = self.array_chunks.get_mut(f.name()).unwrap();
            for (chunk, container) in series.drain(..).zip(chunks.iter_mut()) {
                container.push(chunk);
            }
        }

        let schema = SchemaRef::new(Schema::new(self.peak_array_fields.clone()));

        chunks
            .into_iter()
            .map(move |arrs| {
                let k = arrs.iter().map(|v| v.len()).max().unwrap_or_default();
                for (i, arr) in arrs.iter().enumerate() {
                    if arr.len() != k {
                        let j = arrs.get(0).and_then(|v| v.as_primitive::<UInt64Type>().iter().flatten().next());
                        log::error!("index={j:?} Array {i}/{} is of length {}, expected {k}", arrs.len(), arr.len());
                    }
                }
                let batch = RecordBatch::try_new(schema.clone(), arrs.clone()).unwrap_or_else(|e| {
                    let fields: Vec<_> = arrs.iter().map(|f| f.data_type()).collect();
                    panic!("Failed to convert peak buffers to record batch: {e}\n{fields:#?}\n{schema:#?}")
                });
                batch
            })
            .map(|batch| self.promote_batch(batch, self.schema.clone()))
    }
}

impl ArrayBufferWriter for PointBuffers {
    fn buffer_context(&self) -> BufferContext {
        self.buffer_context
    }

    fn include_time(&self) -> bool {
        self.include_time
    }

    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    #[inline(always)]
    fn fields(&self) -> &Fields {
        &self.peak_array_fields
    }

    #[inline(always)]
    fn add_arrays(&mut self, fields: Fields, arrays: Vec<ArrayRef>, size: usize, is_profile: bool) -> usize {
        // The inherent method does the counting (see there) — do not increment twice.
        self.add_arrays(fields, arrays, size, is_profile)
    }

    #[inline(always)]
    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        self.add(series_index, series_time, peaks)
    }

    fn num_chunks(&self) -> usize {
        self.num_chunks()
    }

    fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        self.drain()
    }

    fn prefix(&self) -> &str {
        &self.prefix
    }

    fn overrides(&self) -> &BufferOverrideTable {
        &self.overrides
    }

    fn nullify_zero_intensity(&self) -> bool {
        self.null_zeros
    }

    fn drop_zero_intensity(&self) -> bool {
        !self.drop_zero_columns.is_empty()
    }

    fn point_count(&self) -> u64 {
        self.point_count
    }

    fn point_count_mut(&mut self) -> &mut u64 {
        &mut self.point_count
    }

    fn entry_count(&self) -> u64 {
        self.entries.count
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>> {
        None
    }

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>> {
        None
    }
}

/// A data buffer for the `chunked layout`
#[derive(Debug)]
pub struct ChunkBuffers {
    chunk_array_fields: Fields,
    buffer_context: BufferContext,
    schema: SchemaRef,
    prefix: String,
    chunk_buffer: Vec<StructArray>,
    overrides: BufferOverrideTable,
    /// Currently not used. This requires supporting changes in [`ArrowArrayChunk`](crate::chunk_series::ArrowArrayChunk).
    drop_zero_column: Option<Vec<String>>,
    null_zeros: bool,
    is_profile_buffer: Vec<bool>,
    include_time: bool,
    chunking_strategy: ChunkingStrategy,
    /// GATED ims-chunked: when set, raw-array writes chunk an integer `tof` axis on m/z bins.
    mz_boundary: Option<crate::chunk_series::TofMzBoundary>,
    point_count: u64,
    entries: EntryCounter,
    tally: SignalTally,
    grid_policies: HashMap<ArrayType, GridPolicy>,
}

impl ChunkBuffers {
    pub fn new(
        chunk_array_fields: Fields,
        buffer_context: BufferContext,
        schema: SchemaRef,
        prefix: String,
        chunks: Vec<StructArray>,
        overrides: BufferOverrideTable,
        drop_zero_column: Option<Vec<String>>,
        null_zeros: bool,
        is_profile_buffer: Vec<bool>,
        include_time: bool,
        chunking_strategy: ChunkingStrategy,
        mz_boundary: Option<crate::chunk_series::TofMzBoundary>,
        grid_policies: HashMap<ArrayType, GridPolicy>,
    ) -> Self {
        Self {
            chunk_array_fields,
            buffer_context,
            schema,
            prefix,
            chunk_buffer: chunks,
            overrides,
            drop_zero_column,
            null_zeros,
            is_profile_buffer,
            include_time,
            chunking_strategy,
            mz_boundary,
            point_count: 0,
            entries: EntryCounter::default(),
            tally: SignalTally::default(),
            grid_policies,
        }
    }

    /// GATED ims-chunked raw-array write: chunk a spectrum's raw `tof`/intensity/mobility arrays on
    /// m/z bins and buffer the resulting chunk struct. Returns `None` when this facet is not an
    /// ims-chunked (m/z-boundary) buffer, so the caller falls back to the normal point path.
    pub fn add_raw_mz_boundary(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        arrays: &mzdata::spectrum::BinaryArrayMap,
    ) -> Option<Result<(Vec<AuxiliaryArray>, usize), mzdata::spectrum::bindata::ArrayRetrievalError>> {
        let boundary = self.mz_boundary?;
        // The chunk main axis is the integer `tof` flight-time array (replaces m/z for this facet).
        let main_axis = crate::BufferName::new(
            BufferContext::Spectrum,
            ArrayType::nonstandard("tof"),
            mzdata::spectrum::BinaryDataArrayType::Int32,
        );
        let series_time = if self.include_time { series_time } else { None };
        let res = ArrowArrayChunk::build_with_axis(
            series_index,
            series_time,
            self.buffer_context,
            arrays,
            self.chunking_strategy.clone(),
            &self.overrides,
            false,
            false,
            &self.chunk_array_fields,
            Some(main_axis),
            Some(boundary),
            Some(&self.grid_policies),
        );
        match res {
            Ok((chunks, aux, n_pts)) => {
                if let Some(chunks) = chunks {
                    let (fields, cols, _) = chunks.into_parts();
                    self.add_arrays(fields, cols, n_pts, false);
                } else {
                    // Empty frame (no points): nothing to buffer, but count the (zero) points.
                    self.point_count += 0;
                }
                Some(Ok((aux, n_pts)))
            }
            Err(e) => Some(Err(e)),
        }
    }

    pub fn len(&self) -> usize {
        self.chunk_buffer.iter().map(|c| c.len()).sum()
    }

    /// Approximate in-RAM byte size of all currently-buffered chunk arrays.
    pub fn memory_size(&self) -> usize {
        self.chunk_buffer.iter().map(|c| c.get_array_memory_size()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.chunk_buffer.is_empty()
    }
}

impl ArrayBufferWriter for ChunkBuffers {
    fn buffer_context(&self) -> BufferContext {
        self.buffer_context
    }

    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn fields(&self) -> &Fields {
        &self.chunk_array_fields
    }

    fn add_arrays(&mut self, fields: Fields, arrays: Vec<ArrayRef>, size: usize, is_profile: bool) -> usize {
        let series_index = series_index_of(&fields, &arrays, self.buffer_context.index_name());
        if matches!(self.chunking_strategy, ChunkingStrategy::NumpressLinear { .. })
            && let Some((index, _)) = fields.find("chunk_encoding")
        {
            let numpress = crate::param::curie_to_string(&crate::chunk_series::NUMPRESS_LINEAR);
            self.tally.numpress_chunks += arrays[index]
                .as_string::<i32>()
                .iter()
                .filter(|value| *value == Some(numpress.as_str()))
                .count() as u64;
        }
        // DELIBERATE DEVIATION (mzPeakConverter, fidelity declarations): delta rows that are not
        // exact by construction, counted from the rows themselves.
        self.tally.delta_chunks_at_risk += delta_chunks_at_risk(&fields, &arrays);
        self.chunk_buffer
            .push(StructArray::new(fields, arrays, None));
        self.is_profile_buffer.push(is_profile);
        self.point_count += size as u64;
        self.entries.note(series_index, size);
        size
    }

    fn num_chunks(&self) -> usize {
        self.chunk_buffer.len()
    }

    /// Adds a peak list to the buffer
    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        self.is_profile_buffer.push(false);
        let arrays = BuildArrayMapFrom::as_arrays(peaks);
        let (chunks, aux, n_pts) = ArrowArrayChunk::build(
            series_index,
            series_time,
            BufferContext::Spectrum,
            &arrays,
            &self.chunking_strategy,
            self.overrides(),
            self.drop_zero_intensity(),
            self.nullify_zero_intensity(),
            self.fields(),
            self.grid_policies(),
        )
        .unwrap();
        if let Some(chunks) = chunks {
            let (fields, arrays, _) = chunks.into_parts();
            self.add_arrays(fields, arrays, peaks.len(), false);
        }
        assert_eq!(peaks.len(), n_pts);
        (aux, n_pts)
    }

    fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        let prefix = self.prefix().to_string();
        let schema = self.schema.clone();
        self.chunk_buffer.drain(..).map(move |batch| {
            let batch = RecordBatch::from(batch);
            Self::promote_record_batch_to_struct(&prefix, batch, schema.clone())
        })
    }

    fn prefix(&self) -> &str {
        &self.prefix
    }

    fn overrides(&self) -> &BufferOverrideTable {
        &self.overrides
    }

    fn nullify_zero_intensity(&self) -> bool {
        self.null_zeros
    }

    fn drop_zero_intensity(&self) -> bool {
        self.drop_zero_column.is_some()
    }

    fn include_time(&self) -> bool {
        self.include_time
    }

    fn point_count(&self) -> u64 {
        self.point_count
    }

    fn point_count_mut(&mut self) -> &mut u64 {
        &mut self.point_count
    }

    fn entry_count(&self) -> u64 {
        self.entries.count
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>> {
        Some(&self.grid_policies)
    }

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>> {
        Some(&mut self.grid_policies)
    }
}

/// An abstraction over [`ArrayBufferWriter`] types
#[derive(Debug)]
pub enum ArrayBufferWriterVariants {
    /// This writer uses the `chunked` layout
    ChunkBuffers(ChunkBuffers),
    /// This writer uses the `point` layout
    PointBuffers(PointBuffers),
}

impl ArrayBufferWriterVariants {
    pub fn len(&self) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.len(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.len(),
        }
    }

    /// Approximate in-RAM byte size of the buffered arrays — the memory-based flush trigger.
    pub fn memory_size(&self) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.memory_size(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.memory_size(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.is_empty(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.is_empty(),
        }
    }

    pub fn chunking_strategy(&self) -> Option<&ChunkingStrategy> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                Some(&chunk_buffers.chunking_strategy)
            }
            ArrayBufferWriterVariants::PointBuffers(_) => None,
        }
    }

    /// VENDORED PATCH (mzPeakConverter D15): what this buffer's writes changed ([`SignalTally`]).
    pub fn tally(&self) -> SignalTally {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.tally,
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.tally,
        }
    }

    pub fn tally_mut(&mut self) -> &mut SignalTally {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => &mut chunk_buffers.tally,
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => &mut point_buffers.tally,
        }
    }

    /// GATED ims-chunked raw-array write. Delegates to [`ChunkBuffers::add_raw_mz_boundary`];
    /// returns `None` for a point buffer or a chunk buffer without an m/z boundary configured, so
    /// the caller falls back to the normal raw-array path.
    pub fn add_raw_mz_boundary(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        arrays: &mzdata::spectrum::BinaryArrayMap,
    ) -> Option<Result<(Vec<AuxiliaryArray>, usize), mzdata::spectrum::bindata::ArrayRetrievalError>> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.add_raw_mz_boundary(series_index, series_time, arrays)
            }
            ArrayBufferWriterVariants::PointBuffers(_) => None,
        }
    }

}

impl From<ChunkBuffers> for ArrayBufferWriterVariants {
    fn from(value: ChunkBuffers) -> Self {
        Self::ChunkBuffers(value)
    }
}

impl From<PointBuffers> for ArrayBufferWriterVariants {
    fn from(value: PointBuffers) -> Self {
        Self::PointBuffers(value)
    }
}

impl ArrayBufferWriter for ArrayBufferWriterVariants {
    fn buffer_context(&self) -> BufferContext {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.buffer_context()
            }
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => {
                array_buffers.buffer_context()
            }
        }
    }

    fn schema(&self) -> &SchemaRef {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.schema(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.schema(),
        }
    }

    fn fields(&self) -> &Fields {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.fields(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.fields(),
        }
    }

    fn prefix(&self) -> &str {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.prefix(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.prefix(),
        }
    }

    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.add(series_index, series_time, peaks)
            }
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => {
                array_buffers.add(series_index, series_time, peaks)
            }
        }
    }

    fn add_arrays(
        &mut self,
        fields: Fields,
        arrays: Vec<ArrayRef>,
        size: usize,
        is_profile: bool,
    ) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.add_arrays(fields, arrays, size, is_profile)
            }
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => {
                array_buffers.add_arrays(fields, arrays, size, is_profile)
            }
        }
    }

    fn num_chunks(&self) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.num_chunks(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.num_chunks(),
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        let chunks: Vec<_> = match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.drain().collect(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.drain().collect(),
        };
        log::trace!("Draining {} chunks", chunks.len());
        chunks.into_iter()
    }

    fn overrides(&self) -> &BufferOverrideTable {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.overrides(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.overrides(),
        }
    }

    fn nullify_zero_intensity(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.nullify_zero_intensity()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.nullify_zero_intensity()
            }
        }
    }

    fn drop_zero_intensity(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.drop_zero_intensity()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.drop_zero_intensity()
            }
        }
    }

    fn include_time(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.include_time(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.include_time(),
        }
    }

    fn point_count(&self) -> u64 {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.point_count(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.point_count(),
        }
    }

    fn point_count_mut(&mut self) -> &mut u64 {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.point_count_mut()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.point_count_mut()
            }
        }
    }

    fn entry_count(&self) -> u64 {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.entry_count(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.entry_count(),
        }
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.grid_policies(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.grid_policies(),
        }
    }

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.grid_policies_mut()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.grid_policies_mut()
            }
        }
    }
}

/// A builder for [`ArrayBufferWriter`] types.
#[derive(Debug)]
pub struct ArrayBuffersBuilder {
    prefix: String,
    array_fields: Vec<FieldRef>,
    overrides: BufferOverrideTable,
    null_zeros: bool,
    include_time: bool,
    buffer_context: BufferContext,
    chunking_strategy: Option<ChunkingStrategy>,
    /// GATED (timsTOF `--ims-chunked`): when set, chunk an integer `tof` main axis on m/z bins.
    /// `None` for every default/other-format path, so normal m/z-axis chunking is untouched.
    mz_boundary: Option<crate::chunk_series::TofMzBoundary>,
    grid_policies: Option<GridPolicyTable>,
}

/// The builder will default to the `point` layout
impl Default for ArrayBuffersBuilder {
    fn default() -> Self {
        Self {
            prefix: "point".to_string(),
            array_fields: Default::default(),
            overrides: BufferOverrideTable::default(),
            null_zeros: false,
            include_time: false,
            buffer_context: BufferContext::Spectrum,
            chunking_strategy: None,
            mz_boundary: None,
            grid_policies: None,
        }
    }
}

impl ArrayBuffersBuilder {
    /// Set the prefix for the data structure, all other arrays will be nested under a group/struct
    /// with this name.
    pub fn prefix(mut self, value: impl ToString) -> Self {
        self.prefix = value.to_string();
        self
    }

    /// Get the list of [`ArrayType`] that have been mapped to [`Field`] in this builder
    pub fn covered_array_types(&self) -> Vec<ArrayType> {
        self.array_fields
            .iter()
            .flat_map(|f| BufferName::from_field(self.buffer_context, f.clone()))
            .map(|v| v.array_type)
            .collect()
    }

    /// Set the [`BufferContext`] that this will build arrays for
    pub fn with_context(mut self, value: BufferContext) -> Self {
        self.buffer_context = value;
        self
    }

    fn deduplicate_fields(&mut self) {
        let mut acc = Vec::new();
        for f in self.array_fields.iter() {
            if !acc.iter().any(|(a, _)| *a == f.name()) {
                acc.push((f.name(), f.clone()));
            }
        }
        self.array_fields = acc.into_iter().map(|v| v.1).collect();
    }

    fn apply_overrides(&mut self) {
        self.deduplicate_fields();
        for (k, v) in self.overrides.iter() {
            let f = k.to_field();
            if f == v.to_field() {
                continue;
            }
            // Matching on name here probably isn't the best solution
            if let Some(i) = self.array_fields.iter().position(|p| p.name() == f.name()) {
                if let Some(name_in) =
                    BufferName::from_field(self.buffer_context, self.array_fields[i].clone())
                {
                    if name_in.buffer_format == k.buffer_format
                        && name_in.buffer_format == v.buffer_format
                    {
                        log::debug!(
                            "Replacing {:?} from {f:?} with {:?}",
                            self.array_fields[i],
                            v.to_field()
                        );
                        self.array_fields[i] = v.to_field();
                    }
                }
            }
        }
        self.deduplicate_fields();
    }

    pub fn chunking_strategy(mut self, chunking_strategy: Option<ChunkingStrategy>) -> Self {
        let no_change = self.chunking_strategy == chunking_strategy;
        let previous = self.chunking_strategy;
        self.chunking_strategy = chunking_strategy;
        if !no_change && !self.array_fields.is_empty() {
            log::warn!("Chunking strategy changed, invalidating previous array fields");
            log::debug!(
                "Chunking strategy changed from {previous:?}, invalidating previous array fields to {:?}",
                self.chunking_strategy
            );
            self.array_fields.clear();
        }
        self
    }

    /// GATED ims-chunked: set the TOF→m/z boundary model so a chunked build splits an integer `tof`
    /// axis on m/z bins. Leaves default m/z-axis chunking untouched (this is `None` elsewhere).
    pub fn mz_boundary(
        mut self,
        mz_boundary: Option<crate::chunk_series::TofMzBoundary>,
    ) -> Self {
        self.mz_boundary = mz_boundary;
        self
    }

    /// Whether a chunked layout has been requested for this facet.
    pub fn use_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.chunking_strategy.as_ref()
    }

    pub fn has_chunking(&self) -> bool {
        self.chunking_strategy.is_some()
    }

    /// Register an new rule mapping from one [`BufferName`]-like to another [`BufferName`]-like
    /// when later writing arrays
    pub fn add_override(mut self, from: impl Into<BufferName>, to: impl Into<BufferName>) -> Self {
        let from = from.into();
        let to = to.into();
        if from.context != self.buffer_context || to.context != self.buffer_context {
            return self;
        }
        self.overrides.insert(from, to);
        self.apply_overrides();
        self
    }

    /// A convenience wrapper around [`Self::add_override`] to add an iterator of mappings
    pub fn extend_overrides(
        mut self,
        iter: impl Iterator<Item = (BufferName, BufferName)>,
    ) -> Self {
        for (k, v) in iter {
            self = self.add_override(k, v);
        }
        self
    }

    /// Get a copy of the set of registered array mapping rules
    pub fn overrides(&self) -> BufferOverrideTable {
        self.overrides.clone()
    }

    /// Get the current set of [`arrow::datatypes::Field`] for the set of arrays to be written
    pub fn dtype(&self) -> DataType {
        DataType::Struct(self.array_fields.clone().into())
    }

    /// Register a new [`arrow::datatypes::FieldRef`] with the current schema.
    ///
    /// #1 (one column per logical array): a facet MUST hold at most one column per logical array,
    /// keyed by `(array_accession, buffer_format)`. On a collision, keep the higher-priority column
    /// (primary > secondary > unmarked); on a tie, keep a dtype that holds both ([`holding_field`])
    /// so any write-time coercion widens (lossless) rather than narrows. This deletes
    /// alternate-precision twins (e.g. a sampled `intensity_f64` beside the f32 `intensity`, both
    /// `array_name="intensity array"`, `buffer_format=point`) that would otherwise reuse one
    /// `array_name` and blank readers keyed on it — while leaving a chunked array's distinct-format
    /// component columns (chunk_start/end/values/transform) untouched. Fields with no
    /// `array_accession` (structural columns like the index) fall back to name-based dedup.
    pub fn add_field(mut self, field: FieldRef) -> Self {
        if let Some(key) = logical_array_key(&field) {
            if let Some(pos) =
                self.array_fields.iter().position(|f| logical_array_key(f) == Some(key))
            {
                let existing = &self.array_fields[pos];
                match field_priority_rank(&field).cmp(&field_priority_rank(existing)) {
                    Ordering::Greater => self.array_fields[pos] = field,
                    Ordering::Equal => self.array_fields[pos] = holding_field(self.buffer_context, existing, &field),
                    Ordering::Less => {}
                }
                self.apply_overrides();
                return self;
            }
        }
        if !self.array_fields.iter().any(|f| f.name() == field.name()) {
            log::trace!("Keeping {field:?}");
            self.array_fields.push(field);
        }
        self.apply_overrides();
        self
    }

    pub fn fields_empty(&self) -> bool {
        self.array_fields.is_empty()
    }

    /// Set the grid policies for this array writer
    pub fn grid_policies(mut self, policies: GridPolicyTable) -> Self {
        let _ = self.grid_policies.insert(policies);
        self
    }

    /// Borrow the grid policy table to make configuration decisions with
    pub fn grid_policies_ref(&self) -> Option<&GridPolicyTable> {
        self.grid_policies.as_ref()
    }

    pub(crate) fn add_default_fields_for_context(mut self, buffer_context: BufferContext) -> Self {
        self = match buffer_context {
            BufferContext::Spectrum => self
                .add_field(buffer_context.index_field())
                .add_field(MZ_ARRAY.to_field())
                .add_field(INTENSITY_ARRAY.to_field()),
            BufferContext::Chromatogram => self
                .add_field(buffer_context.index_field())
                .add_field(TIME_ARRAY.to_field())
                .add_field(INTENSITY_ARRAY.to_field()),
            BufferContext::WavelengthSpectrum => self
                .add_field(buffer_context.index_field())
                .add_field(WAVELENGTH_ARRAY.to_field())
                .add_field(
                    INTENSITY_ARRAY
                        .clone()
                        .with_context(BufferContext::WavelengthSpectrum)
                        .to_field(),
                ),
        };
        self
    }

    /// Register all the fields of `T` as given by [`ToMzPeakDataSeries::to_fields`]
    /// with the current schema.
    ///
    /// See [`Self::add_field`]
    pub fn add_peak_type<T: ToMzPeakDataSeries>(mut self) -> Self {
        for f in T::to_fields().iter().cloned() {
            self = self.add_field(f);
        }
        self
    }

    /// Canonicalize the order of array fields
    pub fn canonicalize_field_order(&mut self) {
        self.array_fields.sort_by(|a, b| {
            if BufferContext::is_index_name(a.name()) {
                return Ordering::Less;
            }
            if BufferContext::is_index_name(b.name()) {
                return Ordering::Greater;
            }
            let a_name = BufferName::from_field(BufferContext::Spectrum, a.clone());
            let b_name = BufferName::from_field(BufferContext::Spectrum, b.clone());
            match (a_name, b_name) {
                (Some(a), Some(b)) => a.partial_cmp(&b).unwrap(),
                (Some(_), _) => Ordering::Less,
                (_, Some(_)) => Ordering::Greater,
                (_, _) => a.name().cmp(b.name()),
            }
        });
    }

    fn mark_primary_arrays(&mut self) -> Vec<BufferName> {
        let mut seen = HashSet::new();
        let mut has_priority = Vec::new();
        // VENDORED PATCH (mzPeakConverter, Draft 6): a chromatogram facet's primary `intensity` is
        // the detector-counts one when there is one. Columns of one array type in different units
        // sort by unit, and the first became primary: a counts-per-second TIC sampled beside
        // detector-counts traces took the short name, and the counts column became `intensity_f64`.
        if matches!(self.buffer_context, BufferContext::Chromatogram) {
            let counts = |f: &FieldRef| {
                f.metadata().get("array_accession").is_some_and(|a| a == "MS:1000515")
                    && f.metadata().get("unit").is_some_and(|u| u == "MS:1000131")
            };
            if let Some(at) = self.array_fields.iter().position(counts) {
                let field = self.array_fields.remove(at);
                let first = self.array_fields.iter().position(|f| f.metadata().get("array_accession").is_some_and(|a| a == "MS:1000515"));
                self.array_fields.insert(first.unwrap_or(at.min(self.array_fields.len())), field);
            }
        }
        for f in self.array_fields.iter_mut() {
            if let Some(mut buff) = BufferName::from_field(self.buffer_context, f.clone()) {
                if !seen.contains(&(buff.array_type.clone(), buff.buffer_format)) {
                    seen.insert((buff.array_type.clone(), buff.buffer_format));
                    log::debug!("Setting {buff} {buff:?} to be primary");
                    buff = buff.with_priority(Some(BufferPriority::Primary));
                    has_priority.push(buff.clone());
                    // Merge (not replace) so caller-supplied custom field metadata — e.g. a
                    // `mzpeak:transform_params` coefficient list — survives alongside the
                    // BufferName-derived keys.
                    let mut md = f.metadata().clone();
                    md.extend(buff.as_field_metadata());
                    *f = Arc::new(f.as_ref().clone().with_metadata(md).with_name(buff.to_string()));
                }
            }
        }
        has_priority
    }

    /// Store zero intensity points as nulls in the intensity and coordinate domain
    pub fn null_zeros(mut self, null_zeros: bool) -> Self {
        self.null_zeros = null_zeros;
        self
    }

    /// Add a column to the data file holding the entity's time in addition to the index
    pub fn include_time(mut self, include_time: bool) -> Self {
        self.include_time = include_time;
        self
    }

    /// Inject zero null marking transform post-array schema inference because it complicates hash matching buffer names.
    ///
    /// This special case will be handled by [`ArrowArrayChunk`](crate::chunk_series::ArrowArrayChunk) which is sensitive
    /// to the schema itself. The point layout managed by [`PointBuffers`] doesn't check [`BufferName`] mapping as strictly
    /// and needs no special treatment.
    fn apply_null_zero_transform_modifier(&mut self, mark_coordinates: bool) {
        if self.null_zeros {
            for f in self.array_fields.iter_mut() {
                if let Some(mut name) = BufferName::from_field(self.buffer_context, f.clone()) {
                    match self.buffer_context {
                        BufferContext::Spectrum => match name.array_type {
                            ArrayType::MZArray if mark_coordinates => {
                                if name.transform.is_none() {
                                    let new_name = name
                                        .clone()
                                        .with_transform(Some(BufferTransform::NullInterpolate));
                                    self.overrides.insert(name.clone(), new_name.clone());
                                    let to_replace: Vec<_> = self
                                        .overrides
                                        .iter()
                                        .filter_map(|(k, v)| {
                                            (k.array_type == ArrayType::MZArray)
                                                .then(|| (k.clone(), v.clone()))
                                        })
                                        .collect();
                                    for (k, v) in to_replace {
                                        self.overrides.insert(
                                            k.clone(),
                                            v.clone().with_transform(Some(
                                                BufferTransform::NullInterpolate,
                                            )),
                                        );
                                    }
                                    name = new_name;
                                }
                            }
                            ArrayType::IntensityArray => {
                                if name.transform.is_none() {
                                    let new_name = name
                                        .clone()
                                        .with_transform(Some(BufferTransform::NullZero));
                                    self.overrides.insert(name.clone(), new_name.clone());
                                    let to_replace: Vec<_> = self
                                        .overrides
                                        .iter()
                                        .filter_map(|(k, v)| {
                                            (k.array_type == ArrayType::IntensityArray)
                                                .then(|| (k.clone(), v.clone()))
                                        })
                                        .collect();
                                    for (k, v) in to_replace {
                                        self.overrides.insert(
                                            k.clone(),
                                            v.clone()
                                                .with_transform(Some(BufferTransform::NullZero)),
                                        );
                                    }
                                    name = new_name;
                                }
                            }
                            _ => {}
                        },
                        BufferContext::Chromatogram => match name.array_type {
                            _ => {}
                        },
                        BufferContext::WavelengthSpectrum => match name.array_type {
                            _ => {}
                        },
                    }
                    *f = name.update_field(f.clone());
                }
            }
        }
    }

    /// Build a [`ChunkBuffer`], configuring the underlying schema
    pub fn build_chunked(
        mut self,
        schema: SchemaRef,
        buffer_context: BufferContext,
        mask_zero_intensity_runs: bool,
    ) -> ChunkBuffers {
        if self.fields_empty() {
            // Schema sampling found no signal: a source without any (SRM/MRM chromatogram-only
            // runs), or a facet the source never feeds (the profile facet of a centroid-only Thermo
            // run). DELIBERATE DEVIATION (not upstream), review 2026-09-30 §E: upstream falls back
            // to `add_default_fields_for_context`, whose POINT columns under a `chunk` prefix made
            // the empty facet contradict itself — `point` entries in a chunked file, no
            // `chunk_start`/`chunk_end`/`chunk_encoding`/`chunk_values` (signal-data.md), and a
            // second layout family beside a chunked peaks facet (conformance.md) — in 66 facets of
            // 35 corpus archives. Sample a one-point spectrum of the context's default arrays (its
            // main axis, f32 intensity) instead, through the same overrides and strategy as real
            // data: the facet gets the chunk columns such a spectrum would have. Data reaching it
            // later is chunked against it like against any sampled schema — a float width is
            // aliased onto the declared column, an array it lacks spills to `auxiliary_arrays` —
            // where the point-shaped fallback panicked the writer.
            if let Some(strategy) = self.chunking_strategy.clone() {
                let one_point = |name: BufferName| {
                    let mut array = name.as_data_array(1);
                    array.data.resize(name.dtype.size_of(), 0);
                    array
                };
                let mut arrays = mzdata::spectrum::BinaryArrayMap::new();
                arrays.add(one_point(buffer_context.main_axis()));
                arrays.add(one_point(INTENSITY_ARRAY.with_context(buffer_context)));
                let fields = super::ArrayTypesSampler::new(&self.overrides, Some(&strategy), None)
                    .from_binary_array_map(&arrays, buffer_context)
                    .unwrap_or_default();
                for f in fields {
                    self = self.add_field(f);
                }
            }
        }
        if self.include_time {
            self = self.add_time_field(buffer_context);
        }
        if self.chunking_strategy.is_none() {
            panic!("Requested chunked format, but no chunking strategy given!");
        }
        self.canonicalize_field_order();
        let primaries = self.mark_primary_arrays();
        self.overrides.propagate_priorities(&primaries);
        let mut fields: Vec<FieldRef> = schema.fields().iter().cloned().collect();
        self.prefix = "chunk".to_string();
        let sparse_coordinates = matches!(self.chunking_strategy, Some(ChunkingStrategy::Delta { .. }))
            && self.mz_boundary.is_none();
        let sparse_grid_intensity = matches!(self.chunking_strategy, Some(ChunkingStrategy::Grid { .. }));
        self.null_zeros &= mask_zero_intensity_runs && (sparse_coordinates || sparse_grid_intensity);
        if self.null_zeros {
            self.apply_null_zero_transform_modifier(sparse_coordinates);
        }
        fields.push(Field::new(self.prefix.clone(), self.dtype(), true).into());
        let schema = Arc::new(Schema::new_with_metadata(
            fields.clone(),
            schema.metadata().clone(),
        ));
        let drop_zero_column = if mask_zero_intensity_runs {
            Some(
                fields
                    .iter()
                    .filter(|c| c.name().starts_with("_intensity"))
                    .map(|s| s.to_string())
                    .collect(),
            )
        } else {
            None
        };
        ChunkBuffers::new(
            self.array_fields.clone().into(),
            buffer_context,
            schema,
            self.prefix.clone(),
            Vec::new(),
            self.overrides.clone(),
            drop_zero_column,
            self.null_zeros,
            Vec::new(),
            self.include_time,
            self.chunking_strategy.unwrap(),
            self.mz_boundary,
            self.grid_policies.unwrap_or_default(),
        )
    }

    fn add_time_field(mut self, buffer_context: BufferContext) -> Self {
        self = self.add_field(buffer_context.time_field());
        self
    }

    /// Build a [`PointBuffers`], configuring the underlying schema
    pub fn build(
        mut self,
        schema: SchemaRef,
        buffer_context: BufferContext,
        mask_zero_intensity_runs: bool,
    ) -> PointBuffers {
        if self.fields_empty() {
            self = self.add_default_fields_for_context(buffer_context);
        }
        if self.include_time {
            self = self.add_time_field(buffer_context);
        }
        self.canonicalize_field_order();
        let primaries = self.mark_primary_arrays();
        self.overrides.propagate_priorities(&primaries);
        let mut fields: Vec<FieldRef> = schema.fields().iter().cloned().collect();
        if self.null_zeros {
            self.apply_null_zero_transform_modifier(true)
        };
        fields.push(Field::new(self.prefix.clone(), self.dtype(), true).into());
        let mut buffers: HashMap<String, Vec<ArrayRef>> =
            HashMap::with_capacity(self.array_fields.len());
        let mut drop_zero_column = Vec::new();
        let mut nullable_targets = Vec::new();
        if self.null_zeros {
            for (i, f) in self.array_fields.iter().enumerate() {
                if let Some(buf) = BufferName::from_field(self.buffer_context, f.clone()) {
                    if buf.transform == Some(BufferTransform::NullInterpolate)
                        || buf.transform == Some(BufferTransform::NullZero)
                    {
                        nullable_targets.push(i)
                    }
                }
            }
        }
        let mut drop_zero_columns = Vec::new();
        for (i, f) in self.array_fields.iter().enumerate() {
            let name = f.name();
            if mask_zero_intensity_runs {
                if let Some(bufname) = BufferName::from_field(self.buffer_context, f.clone()) {
                    if matches!(bufname.array_type, ArrayType::IntensityArray) {
                        drop_zero_column.push(name.to_string());
                        drop_zero_columns.push(i);
                    }
                }
            }
            buffers.insert(name.to_string(), Vec::new());
        }

        PointBuffers {
            buffer_context,
            peak_array_fields: self.array_fields.clone().into(),
            schema: Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
            prefix: self.prefix.clone(),
            array_chunks: buffers,
            overrides: self.overrides.clone(),
            null_zeros: self.null_zeros,
            include_time: self.include_time,
            point_count: 0,
            entries: EntryCounter::default(),
            tally: SignalTally::default(),
            nullable_targets,
            drop_zero_columns,
        }
    }

    pub fn view_array_fields(&self) -> &[Arc<Field>] {
        &self.array_fields
    }
}

#[cfg(test)]
mod test {
    use arrow::{
        array::{AsArray, Float32Array, Float64Array, UInt64Array},
        datatypes::Float64Type,
    };
    use mzdata::io::MZFileReader;
    use mzpeaks::CentroidPeak;
    use std::io::{self, prelude::*};

    use super::*;

    #[test_log::test]
    fn test_build() {
        let builder = ArrayBuffersBuilder::default();
        let mut builder = builder
            .prefix("point")
            .add_peak_type::<CentroidPeak>()
            .null_zeros(true)
            .build(Arc::new(Schema::empty()), BufferContext::Spectrum, true);

        let peaks = &[CentroidPeak::new(204.0719, 100.0, 0)];
        assert_eq!(builder.len(), 0);
        assert!(builder.is_empty());
        builder.add(0, None, peaks);
        assert_eq!(builder.len(), 1);
        assert_eq!(builder.array_chunks.len(), 3);
        for (_, v) in builder.array_chunks.iter() {
            assert_eq!(v.len(), 1);
            for vi in v.iter() {
                assert_eq!(vi.len(), 1);
            }
        }

        let batches: Vec<RecordBatch> = builder.drain().collect();
        assert_eq!(batches.len(), 1);
        let batch = batches[0].clone();
        let root = batch.column_by_name("point").unwrap();
        let root = root.as_struct();
        assert!(root.column_by_name("spectrum_index").is_some());
        assert!(root.column_by_name("mz").is_some());
        assert!(root.column_by_name("intensity").is_some());
        let arr = root.column_by_name("mz").unwrap();
        let arr = arr.as_primitive::<Float64Type>();
        let v = arr.value(0);
        assert_eq!(peaks[0].mz, v);
    }

    #[test_log::test]
    fn test_build_profile_null() -> io::Result<()> {
        let reader = io::BufReader::new(std::fs::File::open("test/data/sparse_large_gaps.txt")?);
        let mut mzs = Vec::new();
        let mut intensities = Vec::new();
        for line in reader.lines().flatten() {
            if let Some((a, b)) = line.split_once("\t") {
                mzs.push(a.parse::<f64>().unwrap());
                intensities.push(b.parse::<f32>().unwrap());
            }
        }

        let builder = ArrayBuffersBuilder::default();
        let mut builder = builder
            .prefix("point")
            .add_peak_type::<CentroidPeak>()
            .null_zeros(true)
            .build(Arc::new(Schema::empty()), BufferContext::Spectrum, true);

        let fields_of = vec![
            BufferContext::Spectrum.index_field(),
            builder.fields()[1].clone(),
            builder.fields()[2].clone(),
        ];
        let n = mzs.len();
        let indices =
            Arc::new(UInt64Array::from_iter_values(std::iter::repeat_n(0, n))) as ArrayRef;
        let mzs = Arc::new(Float64Array::from(mzs)) as ArrayRef;
        let intensities = Arc::new(Float32Array::from(intensities)) as ArrayRef;

        assert_eq!(builder.len(), 0);
        assert!(builder.is_empty());
        let m = builder.add_arrays(fields_of.into(), vec![indices, mzs, intensities], n, true);
        assert!(m < n);

        assert!(builder.len() > 1000);
        assert_eq!(builder.len(), m);

        let batches: Vec<RecordBatch> = builder.drain().collect();
        assert_eq!(batches.len(), 1);

        let batch = batches[0].clone();
        let root = batch.column_by_name("point").unwrap();
        let root = root.as_struct();
        assert!(root.column_by_name("spectrum_index").is_some());
        assert!(root.column_by_name("mz").is_some());
        assert!(root.column_by_name("intensity").is_some());

        let mz_array = root.column_by_name("mz").unwrap();
        assert_eq!(mz_array.len(), m);
        assert!(mz_array.null_count() > 0);

        let intensity_array = root.column_by_name("intensity").unwrap();
        assert_eq!(intensity_array.len(), m);
        assert!(intensity_array.null_count() > 0);

        Ok(())
    }

    #[test_log::test]
    fn test_build_chunked() -> std::io::Result<()> {
        let mut builder = ArrayBuffersBuilder::default();
        builder = builder
            .prefix("chunk")
            .null_zeros(true)
            .chunking_strategy(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }));
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let fields = crate::writer::sample_array_types_from_spectrum_source(
            &mut reader,
            &builder.overrides(),
            builder.chunking_strategy.as_ref(),
            false,
            None,
        );
        for f in fields {
            builder = builder.add_field(f)
        }

        let mut builder =
            builder.build_chunked(Arc::new(Schema::empty()), BufferContext::Spectrum, true);

        let peaks = &[CentroidPeak::new(204.0719, 100.0, 0)];

        assert_eq!(builder.len(), 0);
        assert!(builder.is_empty());
        builder.add(0, None, peaks);
        assert_eq!(builder.chunk_buffer.len(), 1);

        let batches: Vec<RecordBatch> = builder.drain().collect();
        assert_eq!(batches.len(), 1);
        let batch = batches[0].clone();
        let root = batch.column_by_name("chunk").unwrap();
        let root = root.as_struct();
        assert!(root.column_by_name("spectrum_index").is_some());
        assert!(root.column_by_name("mz_chunk_start").is_some());
        assert!(root.column_by_name("mz_chunk_end").is_some());
        assert!(root.column_by_name("mz_chunk_values").is_some());
        assert!(root.column_by_name("intensity").is_some());
        let arr = root.column_by_name("mz_chunk_start").unwrap();
        let arr = arr.as_primitive::<Float64Type>();
        let v = arr.value(0);
        assert_eq!(peaks[0].mz, v);
        Ok(())
    }
}
