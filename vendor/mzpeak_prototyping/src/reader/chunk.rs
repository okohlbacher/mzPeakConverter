use std::{collections::HashMap, io, sync::Arc};

use arrow::{
    array::{
        Array, ArrayRef, AsArray, Float32Array, Float64Array, GenericListArray, Int32Array,
        Int64Array, PrimitiveArray, RecordBatch, StructArray, UInt8Array, UInt64Array,
    },
    datatypes::{
        DataType, Field, Fields, Float32Type, Float64Type, Int8Type, Int32Type, Int64Type, Schema,
        UInt8Type, UInt32Type, UInt64Type,
    },
    error::ArrowError,
};
use parquet::{
    arrow::{
        ProjectionMask,
        arrow_reader::{
            ArrowPredicate, ArrowPredicateFn, ParquetRecordBatchReaderBuilder, RowFilter,
            RowSelection,
        },
    },
    file::{metadata::ParquetMetaData, reader::ChunkReader},
    schema::types::SchemaDescriptor,
};

use mzdata::{
    prelude::*,
    spectrum::{ArrayType, BinaryArrayMap, DataArray, bindata::ArrayRetrievalError},
};
use mzpeaks::coordinate::SimpleInterval;

use crate::{
    BufferContext, BufferName, buffer_descriptors::{BufferTransform, GRID_ENCODING}, chunk_series::{
        BufferTransformDecoder, ChunkingStrategy, DELTA_ENCODE, NO_COMPRESSION, NUMPRESS_LINEAR,
    }, filter::RegressionDeltaModel, peak_series::{ArrayIndex, ArrayIndexEntry, BufferFormat, data_array_to_arrow_array}, reader::{
        ReaderMetadata,
        index::{BasicChunkQueryIndex, PageQuery, RangeIndex, SpanDynNumeric},
        point::binary_search_arrow_index,
        utils::MaskSet,
        visitor::AnyCURIEArray,
    },
};

use super::utils::OneCache;

pub struct ChunkDataCacheBlock {
    pub(crate) row_group: RecordBatch,
    pub(crate) index_range: SimpleInterval<u64>,
    pub(crate) array_indices: Arc<ArrayIndex>,
    pub(crate) last_query_index: Option<u64>,
    pub(crate) last_query_span: Option<(usize, usize)>,
    pub(crate) buffer_context: BufferContext,
}

impl ChunkDataCacheBlock {
    pub(crate) fn new(
        row_group: RecordBatch,
        index_range: SimpleInterval<u64>,
        array_indices: Arc<ArrayIndex>,
        last_query_index: Option<u64>,
        last_query_span: Option<(usize, usize)>,
        buffer_context: BufferContext,
    ) -> Self {
        Self {
            row_group,
            index_range,
            array_indices,
            last_query_index,
            last_query_span,
            buffer_context,
        }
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

        let chunks = self.row_group.column(0).as_struct();
        let indices: &UInt64Array = chunks
            .column_by_name(self.buffer_context.index_name())
            .unwrap()
            .as_any()
            .downcast_ref()
            .unwrap();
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
        delta_model: Option<&RegressionDeltaModel<f64>>,
    ) -> io::Result<Option<BinaryArrayMap>> {
        let (start, end) = self.find_span_for_query(index);

        if !(start.is_some() && end.is_some()) {
            let chunks = self.row_group.column(0).as_struct();
            let arr = chunks.column(0).as_primitive::<UInt64Type>();
            let x = arr.value(0);
            let y = arr.value(arr.len() - 1);
            panic!(
                "Could not find start and end in binary search for {index} in {:?} / {:?} / {:?} ({x}, {y})",
                self.index_range, self.last_query_index, self.last_query_span
            );
        }

        log::debug!("Reading {start:?}-{end:?} for {index}");

        let chunks = self.row_group.column(0).as_struct();

        let chunks = match (start, end) {
            (Some(start), Some(end)) => {
                let len = end - start;
                self.last_query_span = Some((start, end));
                self.last_query_index = Some(index);
                chunks.slice(start, len)
            }
            (Some(start), None) => {
                self.last_query_span = Some((start, start + 1));
                self.last_query_index = Some(index);
                chunks.slice(start, 1)
            }
            _ => {
                let mut bin_map = HashMap::new();
                for v in self.array_indices.iter().filter(|v| chunk_signal(v.buffer_format)) {
                    bin_map.insert(&v.name, v.as_buffer_name().as_data_array(0));
                }
                let mut out = BinaryArrayMap::new();
                for v in bin_map.into_values() {
                    out.add(v);
                }
                return Ok(Some(out));
            }
        };

        let subschema = Arc::new(Schema::new(vec![Arc::new(Field::new(
            "chunk",
            DataType::Struct(chunks.fields().clone()),
            false,
        ))]));

        let batch = RecordBatch::from(StructArray::new(
            subschema.fields().clone(),
            vec![Arc::new(chunks)],
            None,
        ));

        let out = ChunkDataReader::<std::fs::File>::decode_chunks(
            [batch].into_iter(),
            &self.array_indices,
            delta_model,
        )?;

        Ok(Some(out))
    }
}

trait ChunkQuerySource {
    fn buffer_context(&self) -> BufferContext;

    fn metadata(&self) -> &ParquetMetaData;

    fn parquet_schema(&self) -> Arc<SchemaDescriptor> {
        self.metadata().file_metadata().schema_descr_ptr()
    }

    fn array_prefix<'a>() -> &'a str {
        BufferFormat::Chunk.prefix()
    }

    fn prepare_predicate_for_index(&self, index_range: MaskSet) -> Box<dyn ArrowPredicate> {
        let sidx = format!(
            "{}.{}",
            Self::array_prefix(),
            self.buffer_context().index_name()
        );
        let proj = ProjectionMask::columns(&self.parquet_schema(), [sidx.as_str()]);

        let predicate = ArrowPredicateFn::new(proj, move |batch| {
            let root = batch.column(0).as_struct();
            let spectrum_index = root.column(0);
            Ok(index_range.contains_dy(spectrum_index))
        });
        Box::new(predicate)
    }

    fn find_chunk_value_arrays_by_buffer_format<'a>(
        &self,
        array_indices: &'a ArrayIndex,
    ) -> Option<(
        &'a ArrayIndexEntry,
        &'a ArrayIndexEntry,
        &'a ArrayIndexEntry,
        Vec<&'a ArrayIndexEntry>,
    )> {
        let mut start_entry = None;
        let mut end_entry = None;
        let mut values_entry = None;
        let mut additional_entries = Vec::new();
        let cache = BufferNameCache::new(array_indices);

        for entry in array_indices.iter() {
            match entry.buffer_format {
                BufferFormat::Point | BufferFormat::Index => {}
                BufferFormat::ChunkBoundsStart => start_entry = Some(entry),
                BufferFormat::ChunkBoundsEnd => end_entry = Some(entry),
                BufferFormat::Chunk => values_entry = Some(entry),
                BufferFormat::ChunkEncoding => {}
                BufferFormat::ChunkSecondary => {}
                BufferFormat::ChunkTransform => {
                    if cache.is_chunk_transform_for_main_chunk(
                        entry.field_name(),
                        &entry.as_buffer_name(),
                    ) {
                        additional_entries.push(entry);
                    }
                }
            }
        }

        match (start_entry, end_entry, values_entry) {
            (Some(start), Some(end), Some(values)) => {
                Some((start, end, values, additional_entries))
            }
            (_, _, _) => None,
        }
    }

    fn find_chunk_values_by_name<'a>(
        &self,
        array_indices: &'a ArrayIndex,
    ) -> Option<&'a ArrayIndexEntry> {
        array_indices
            .iter()
            .find(|e| e.path.ends_with("_chunk_values"))
    }

    fn prepare_predicate_for_chunk_range(
        &self,
        query_range: SimpleInterval<f64>,
        array_indices: &ArrayIndex,
    ) -> Option<Box<dyn ArrowPredicate>> {
        let mut fields = None;
        if let Some((start, end, _values, _)) =
            self.find_chunk_value_arrays_by_buffer_format(array_indices)
        {
            let start_name = start.path.clone();
            let end_name = end.path.clone();
            fields = Some([start_name, end_name])
        } else if let Some(e) = self.find_chunk_values_by_name(array_indices) {
            let prefix = e.path.as_str();
            let prefix = if prefix.ends_with("_chunk_values") {
                prefix.replace("_chunk_values", "")
            } else {
                prefix.to_string()
            };
            fields = Some([
                format!("{prefix}_chunk_start"),
                format!("{prefix}_chunk_end"),
            ]);
        }

        if let Some(fields) = fields {
            let proj =
                ProjectionMask::columns(&self.parquet_schema(), fields.iter().map(|s| s.as_str()));
            // The projection yields the two bounds in FILE order, not request order, and the spec
            // fixes no order between them: take each by its resolved name.
            let leaf = |p: &str| p.rsplit('.').next().unwrap_or(p).to_string();
            let (start_leaf, end_leaf) = (leaf(&fields[0]), leaf(&fields[1]));
            let predicate = ArrowPredicateFn::new(proj, move |batch| {
                let root = batch.column(0).as_struct();
                let (Some(start_array), Some(end_array)) =
                    (root.column_by_name(&start_leaf), root.column_by_name(&end_leaf))
                else {
                    return Err(ArrowError::SchemaError(format!(
                        "chunk bounds {start_leaf}/{end_leaf} not in the facet"
                    )));
                };
                let it2 = query_range.overlaps_dy(start_array, end_array);
                Ok(it2)
            });
            Some(Box::new(predicate))
        } else {
            None
        }
    }

    fn prepare_scan(
        &self,
        index_range: MaskSet,
        query_range: Option<SimpleInterval<f64>>,
        array_indices: &ArrayIndex,
        query_indices: &impl BasicChunkQueryIndex,
    ) -> (RowSelection, Vec<usize>, RowFilter) {
        let mut rows = query_indices
            .primary_data_index()
            .row_selection_overlaps(&index_range);

        let PageQuery {
            row_group_indices,
            pages: _,
        } = query_indices.query_pages_overlaps(&index_range);

        let mut up_to_first_row = 0;
        if !row_group_indices.is_empty() {
            let meta = self.metadata();
            for i in 0..row_group_indices[0] {
                let rg = meta.row_group(i);
                up_to_first_row += rg.num_rows();
            }
        }

        // A grid main axis (0.12.x timsTOF ims-chunked: `tof_chunk_*`) has TOF-bin bounds; an m/z
        // window means nothing against them. Select by spectrum only — the scan decoder reconstructs
        // m/z and applies the window to the decoded points.
        let query_range = if super::point::chunk_grid_axis_entry(array_indices).is_some() {
            None
        } else if array_indices.iter().any(|entry| entry.transform == Some(BufferTransform::GridEncoding)) {
            query_range.map(|r| SimpleInterval::new(
                r.start - crate::grid::grid_bound_query_margin(r.start),
                r.end + crate::grid::grid_bound_query_margin(r.end),
            ))
        } else {
            query_range
        };
        if let Some(query_range) = query_range.as_ref() {
            let chunk_range_idx = RangeIndex::new(
                &query_indices.chunk_start_index(),
                &query_indices.chunk_end_index(),
            );
            rows = rows.intersection(&chunk_range_idx.row_selection_overlaps(query_range));
        }

        rows.split_off(up_to_first_row as usize);

        let sidx = format!(
            "{}.{}",
            Self::array_prefix(),
            self.buffer_context().index_name()
        );

        let mut fields: Vec<String> = Vec::new();

        fields.push(sidx);

        if let Some((start, end, values, additional)) =
            self.find_chunk_value_arrays_by_buffer_format(array_indices)
        {
            let values_name = values.path.clone();
            let start_name = start.path.clone();
            let end_name = end.path.clone();
            fields.extend([values_name, start_name, end_name]);
            for f in additional {
                fields.push(f.path.clone());
            }
        } else if let Some(e) = self.find_chunk_values_by_name(array_indices) {
            let prefix = e.path.as_str();
            let prefix = if prefix.ends_with("_chunk_values") {
                prefix.replace("_chunk_values", "")
            } else {
                prefix.to_string()
            };
            fields.extend([
                e.path.clone(),
                format!("{prefix}_chunk_start"),
                format!("{prefix}_chunk_end"),
            ]);
        }

        for e in array_indices.get_all(&ArrayType::IntensityArray) {
            fields.push(e.path.to_string());
        }

        for v in array_indices.iter() {
            if v.is_ion_mobility() {
                fields.push(v.path.to_string());
                break;
            }
        }

        log::trace!("Executing query on {fields:?}");

        let mut predicates = vec![self.prepare_predicate_for_index(index_range)];

        if let Some(query_range) = query_range {
            predicates.extend(self.prepare_predicate_for_chunk_range(query_range, array_indices));
        }

        let predicate = RowFilter::new(predicates);
        (rows, row_group_indices, predicate)
    }

    fn prepare_chunks_of(
        &self,
        query: u64,
        query_indices: &impl BasicChunkQueryIndex,
        page_query: Option<PageQuery>,
    ) -> Option<(
        RowSelection,
        Vec<usize>,
        ProjectionMask,
        ArrowPredicateFn<
            impl FnMut(RecordBatch) -> Result<arrow::array::BooleanArray, ArrowError> + 'static,
        >,
    )> {
        let PageQuery {
            row_group_indices: rg_idx_acc,
            pages,
        } = page_query.unwrap_or_else(|| query_indices.query_pages(query));

        // Otherwise we must construct a more intricate read plan, first pruning rows and row groups
        // based upon the pages matched
        let first_row = if !pages.is_empty() {
            let mut rg_row_skip = 0;
            for i in 0..rg_idx_acc[0] {
                let rg = self.metadata().row_group(i);
                rg_row_skip += rg.num_rows();
            }
            rg_row_skip
        } else {
            return None;
        };

        let rows = query_indices
            .primary_data_index()
            .pages_to_row_selection(&pages, first_row);

        let sidx = format!(
            "{}.{}",
            Self::array_prefix(),
            self.buffer_context().index_name()
        );

        let predicate_mask = ProjectionMask::columns(&self.parquet_schema(), [sidx.as_str()]);

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let entity_index: &UInt64Array = batch
                .column(0)
                .as_struct()
                .column(0)
                .as_any()
                .downcast_ref()
                .unwrap();

            let it = entity_index
                .iter()
                .map(|val| val.is_some_and(|val| val == query));

            Ok(it.map(Some).collect())
        });

        let proj = ProjectionMask::columns(&self.parquet_schema(), [Self::array_prefix()]);
        Some((rows, rg_idx_acc, proj, predicate))
    }

    fn prepare_cache_block_query(
        &self,
        index_range: SimpleInterval<u64>,
        query_indices: &impl BasicChunkQueryIndex,
    ) -> (
        RowSelection,
        ArrowPredicateFn<
            impl FnMut(RecordBatch) -> Result<arrow::array::BooleanArray, ArrowError> + 'static,
        >,
    ) {
        let rows = query_indices
            .primary_data_index()
            .row_selection_overlaps(&index_range);

        let sidx = format!(
            "{}.{}",
            Self::array_prefix(),
            self.buffer_context().index_name()
        );

        let proj = ProjectionMask::columns(&self.parquet_schema(), vec![sidx.as_str()]);
        let predicate_mask = proj;

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let root = batch.column(0).as_struct();
            let spectrum_index: &UInt64Array = root.column(0).as_any().downcast_ref().unwrap();

            let it = spectrum_index
                .iter()
                .map(|v| v.map(|v| index_range.contains(&v)));

            Ok(it.collect())
        });
        (rows, predicate)
    }
}

/// Chunk bounds with ABSENCE PRESERVED.
///
/// `arr.values()` ignores the null mask, so a null bound arrived as `0.0` and was indistinguishable
/// from a real bound of zero. `decode_arrow` then treated `start == end == 0.0` as "absent chunk" and
/// returned no points — which silently DROPPED a legitimate single-point chunk sitting at coordinate
/// zero. TOF bin 0 occurs in real timsTOF data, and with a small `--chunk-size` such a chunk exists.
/// Returning `Option` lets absence be checked as absence.
fn coerce_bounds_array(arr: &ArrayRef) -> Vec<Option<f64>> {
    if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
        arr.iter().collect()
    } else if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
        arr.iter().map(|v| v.map(f64::from)).collect()
    } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
        arr.iter().map(|v| v.map(f64::from)).collect()
    } else {
        unimplemented!("Bounds array of type {:?} not implemented", arr.data_type());
    }
}

/// The role of a chunk column: its array-index `buffer_format` when the facet's index lists it
/// (conformance: "resolve signal columns via the array index, not by column name"), else — legacy
/// archives whose index omits the column — the conventional name. A column the index lists is never
/// re-roled by its name, so a `chunk_secondary` called `opt_gate_chunk_start` stays a secondary.
fn chunk_column_role(name: Option<&BufferName>, column: &str) -> Option<BufferFormat> {
    if let Some(name) = name {
        return Some(name.buffer_format);
    }
    let legacy = match column {
        "chunk_encoding" => BufferFormat::ChunkEncoding,
        s if s.ends_with("chunk_start") => BufferFormat::ChunkBoundsStart,
        s if s.ends_with("chunk_end") => BufferFormat::ChunkBoundsEnd,
        _ => return None,
    };
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        log::warn!("chunk column {column} has no array-index entry; its role is taken from its name")
    });
    Some(legacy)
}

fn chunk_signal(format: BufferFormat) -> bool {
    matches!(format, BufferFormat::Chunk | BufferFormat::ChunkSecondary | BufferFormat::Point)
}

struct BufferNameCache<'a> {
    buffer_name_cache: HashMap<String, Option<Arc<BufferName>>>,
    array_indices: &'a ArrayIndex,
}

impl<'a> BufferNameCache<'a> {
    fn new(array_indices: &'a ArrayIndex) -> Self {
        Self {
            buffer_name_cache: Default::default(),
            array_indices,
        }
    }

    fn get(&mut self, field_name: &str) -> Option<Arc<BufferName>> {
        if let Some(v) = self.buffer_name_cache.get(field_name) {
            return v.clone();
        }
        let name = self
            .array_indices
            .iter()
            .find(|col| col.path.split(".").last().unwrap() == field_name)
            .and_then(|v| (v.buffer_format != BufferFormat::Index).then_some(v))
            .map(|v| v.as_buffer_name())
            .map(Arc::new);
        self.buffer_name_cache
            .insert(field_name.to_string(), name.clone());
        name
    }

    fn is_chunk_transform_for_main_chunk(
        &self,
        field_name: &str,
        buffer_name: &BufferName,
    ) -> bool {
        self.get_transform(field_name, buffer_name)
            .is_some_and(|f| matches!(f.buffer_format, BufferFormat::Chunk))
    }

    fn get_transform(&self, field_name: &str, buffer_name: &BufferName) -> Option<Arc<BufferName>> {
        for array_index_entry in self.array_indices.iter() {
            if matches!(
                array_index_entry.buffer_format,
                BufferFormat::Chunk | BufferFormat::ChunkSecondary
            ) {
                let qname = array_index_entry.as_buffer_name();
                if qname.array_type == buffer_name.array_type
                    && qname.dtype == buffer_name.dtype
                    && qname.unit == buffer_name.unit
                    && qname.data_processing_id == buffer_name.data_processing_id
                {
                    let qname = Arc::new(qname);
                    log::trace!("Mapping {field_name} to parent {qname}");
                    return Some(qname);
                }
            }
        }
        return None;
    }

    fn array_indices(&self) -> &'a ArrayIndex {
        self.array_indices
    }
}

struct ChunkDecoder<'a> {
    buffers: HashMap<Arc<BufferName>, Vec<ArrayRef>>,
    main_axis_buffers: Vec<(Arc<BufferName>, ArrayRef)>,
    main_axis: Option<DataArray>,
    bin_map: BinaryArrayMap,
    array_indices: &'a ArrayIndex,
    delta_model: Option<&'a RegressionDeltaModel<f64>>,
    buffer_name_cache: BufferNameCache<'a>,
}

impl<'a> ChunkDecoder<'a> {
    fn new(
        array_indices: &'a ArrayIndex,
        delta_model: Option<&'a RegressionDeltaModel<f64>>,
    ) -> Self {
        Self {
            buffers: Default::default(),
            main_axis_buffers: Default::default(),
            main_axis: None,
            bin_map: Default::default(),
            array_indices,
            delta_model,
            buffer_name_cache: BufferNameCache::new(array_indices),
        }
    }

    fn compile_buffers(mut self) -> Result<BinaryArrayMap, ArrayRetrievalError> {
        // If we never populated the main axis, exit early and return empty arrays.
        if self.main_axis.is_none() {
            for k in self.array_indices().iter().filter(
                |v| v.buffer_format == BufferFormat::Chunk || v.buffer_format == BufferFormat::ChunkSecondary
            ) {
                self.bin_map.add(k.as_buffer_name().as_data_array(0));
            }
            return Ok(self.bin_map);
        }

        let main_axis = self.main_axis.unwrap();
        let n = main_axis.data_len()?;
        self.bin_map.add(main_axis);

        'array: for (name, chunks) in self.buffers {
            if name.dtype == mzdata::spectrum::BinaryDataArrayType::Unknown {
                log::warn!("Skipping optional array {name} of an unsupported data type");
                continue;
            }
            let mut store = DataArray::from_name_type_size(
                &name.array_type,
                name.dtype,
                name.dtype.size_of() * n,
            );
            // The column's unit (a drift time in ms, a 1/K0) travels with the array: the mzML export
            // wrote `raw ion mobility array` without a unitAccession before this line existed.
            store.unit = name.unit;
            let decoder: Option<BufferTransformDecoder> = name.transform.try_into().ok();
            let n_chunks_of = chunks.len();
            let total_n_of: usize = chunks.iter().map(|c| c.len()).sum();

            for arr in chunks {
                if let Some(arr) = arr.as_list_opt::<i64>() {
                    if !Self::unpack_secondary_arrays(arr, &name, &mut store, &decoder) {
                        continue 'array;
                    }
                } else if let Some(arr) = arr.as_list_opt::<i32>() {
                    if !Self::unpack_secondary_arrays(arr, &name, &mut store, &decoder) {
                        continue 'array;
                    }
                }  else if let Some(arr) = arr.as_struct_opt() {
                    if let Some(decoder) = &decoder {
                        if decoder.method() == BufferTransform::GridEncoding {
                            Self::unpack_secondary_grid(arr, &name, &mut store, decoder);
                        } else {
                            panic!("Unsupported data type {:?} for secondary chunk collection for name {name:?}", arr.data_type())
                        }
                    }
                }
                else {
                    panic!(
                        "Unsupported data type {:?} for secondary chunk collection for name {name:?}",
                        arr.data_type()
                    );
                }
            }
            log::trace!(
                "Storage for {name:?} had {:?} items from {} bytes from {n_chunks_of} chunks of a total size of {total_n_of}",
                store.data_len(),
                store.raw_len()
            );
            if store.raw_len() == 0 {
                continue;
            }
            self.bin_map.add(store);
        }
        // Reconstruct m/z from an integer main axis carrying a grid transform (the timsTOF
        // ims-compact `tof` array). The point reader has always done this; without it here, a
        // chunked ims-compact archive decodes to raw flight-time indices and every consumer that
        // asks for m/z — including the mzML writer — sees an empty spectrum.
        crate::reader::point::reconstruct_grid_mz(&mut self.bin_map, self.array_indices);
        Ok(self.bin_map)
    }

    fn unpack_secondary_grid(arr: &StructArray, _name: &BufferName, store: &mut DataArray, _decoder: &BufferTransformDecoder) {
        if arr.is_empty() {
            return;
        }
        for i in 0..arr.len() {
            let block = BufferTransformDecoder::grid_decode_at(arr, i, false);
            let block: &Float64Array = block.as_primitive();
            if block.null_count() > 0 {
                match store.dtype() {
                    mzdata::spectrum::BinaryDataArrayType::Float64 => store.extend_iter(block.iter().map(|v| v.unwrap_or_default())).unwrap(),
                    mzdata::spectrum::BinaryDataArrayType::Float32 => store.extend_iter(block.iter().map(|v| v.unwrap_or_default() as f32)).unwrap(),
                    _ => unimplemented!("Storage {:?} for grid is not implemented", store.dtype)
                }
            } else {
                match store.dtype() {
                    mzdata::spectrum::BinaryDataArrayType::Float64 => store.extend(block.values()).unwrap(),
                    mzdata::spectrum::BinaryDataArrayType::Float32 => store.extend_iter(block.values().iter().map(|v| *v as f32)).unwrap(),
                    _ => unimplemented!("Storage {:?} for grid is not implemented", store.dtype)
                }
            };
        }
    }

    fn unpack_secondary_arrays<T: arrow::array::OffsetSizeTrait>(
        arr: &GenericListArray<T>,
        name: &BufferName,
        store: &mut DataArray,
        decoder: &Option<BufferTransformDecoder>,
    ) -> bool {
        if arr.is_empty() {
            return true;
        }
        macro_rules! extend_array {
            ($buf:ident, $tp:ty) => {
                if $buf.null_count() > 0 {
                    let buf: &$tp = $buf.as_primitive();
                    for val in buf.iter() {
                        store.push(val.unwrap_or_default()).unwrap();
                    }
                } else {
                    let buf: &$tp = $buf.as_primitive();
                    store.extend(buf.values()).unwrap();
                }
            };
        }
        // Decode the list if a decoding transform is required, lazily
        let mut arr_iter = arr
            .iter()
            .flatten()
            .map(|arr| {
                decoder
                    .as_ref()
                    .map(|decoder| decoder.decode(&name, &arr))
                    .unwrap_or(arr)
            })
            .peekable();

        if store.dtype == mzdata::spectrum::BinaryDataArrayType::ASCII {
            let supported = arr_iter.all(|arr| super::utils::append_ascii(store, &arr));
            if !supported {
                log::warn!("Skipping optional array {name}: values are not representable as ASCII");
            }
            return supported;
        }

        // Use the first array post-decode here to infer the "real" data type
        if let Some(first) = arr_iter.peek() {
            match first.data_type() {
                DataType::Float32 => {
                    for arr in arr_iter {
                        extend_array!(arr, Float32Array);
                    }
                }
                DataType::Float64 => {
                    for arr in arr_iter {
                        extend_array!(arr, Float64Array);
                    }
                }
                DataType::Int32 => {
                    for arr in arr_iter {
                        extend_array!(arr, Int32Array);
                    }
                }
                DataType::Int64 => {
                    for arr in arr_iter {
                        extend_array!(arr, Int64Array);
                    }
                }
                DataType::UInt8 => {
                    for arr in arr_iter {
                        extend_array!(arr, UInt8Array);
                    }
                }
                dtype => {
                    log::warn!("Skipping optional array {name} with unsupported type {dtype}");
                    return false;
                }
            }
        }
        true
    }

    fn make_axis_sequence(&mut self) -> Vec<Vec<(Arc<BufferName>, Option<Arc<dyn Array>>)>> {
        let mut rows: Vec<Vec<(Arc<BufferName>, Option<Arc<dyn Array>>)>> = Vec::new();
        let n_rows = if let Some((_, block)) = self.main_axis_buffers.first() {
            block.len()
        } else {
            return rows;
        };
        rows.resize(n_rows, Vec::new());
        for (name, view) in self.main_axis_buffers.drain(..) {
            if let Some(view_rows) = view.as_list_opt::<i64>() {
                for (i, row) in view_rows.iter().enumerate() {
                    rows[i].push((name.clone(), row));
                }
            } else if let Some(view_rows) = view.as_list_opt::<i32>() {
                for (i, row) in view_rows.iter().enumerate() {
                    rows[i].push((name.clone(), row));
                }
            } else if view.as_struct_opt().is_some() {
                // A grid struct column (`<array>_grid`): one struct row per chunk row.
                for i in 0..view.len() {
                    rows[i].push((name.clone(), (!view.is_null(i)).then(|| view.slice(i, 1))));
                }
            } else {
                panic!(
                    "Unsupported data type {:?} for main sequence array {name}",
                    view.data_type()
                );
            }
        }
        return rows;
    }

    fn decode_batch(&mut self, batch: RecordBatch) -> io::Result<()> {
        let root = batch.column(0).as_struct();
        let mut chunk_encodings: Vec<_> = Vec::new();
        let mut chunk_starts = Vec::new();
        let mut chunk_ends = Vec::new();
        for (f, arr) in root.fields().iter().zip(root.columns()).skip(1) {
            let name = self.buffer_name_cache.get(f.name());
            match (chunk_column_role(name.as_deref(), f.name()), name) {
                (Some(BufferFormat::ChunkBoundsStart), _) => {
                    chunk_starts = coerce_bounds_array(arr);
                }
                (Some(BufferFormat::ChunkBoundsEnd), _) => {
                    chunk_ends = coerce_bounds_array(arr);
                }
                (Some(BufferFormat::ChunkEncoding), _) => {
                    chunk_encodings = AnyCURIEArray::try_from(arr).unwrap().to_vec();
                }
                (Some(BufferFormat::Index), _) => {}
                (Some(BufferFormat::Chunk), Some(name)) => {
                    log::trace!(
                        "Storing {name} with {:?} and {} entries",
                        arr.data_type(),
                        arr.len()
                    );
                    self.main_axis_buffers.push((name, arr.clone()));
                }
                (Some(BufferFormat::ChunkSecondary | BufferFormat::Point), Some(name)) => {
                    log::trace!(
                        "Storing (secondary) {name} with {:?} and {} entries",
                        arr.data_type(),
                        arr.len()
                    );
                    self.buffers.entry(name).or_default().push(arr.clone());
                }
                (Some(BufferFormat::ChunkTransform), Some(name)) => {
                    if self
                        .buffer_name_cache
                        .get_transform(f.name(), &name)
                        .is_some_and(|qname| matches!(qname.buffer_format, BufferFormat::Chunk))
                    {
                        self.main_axis_buffers.push((name, arr.clone()));
                    } else {
                        self.buffers.entry(name).or_default().push(arr.clone());
                    }
                }
                _ => log::warn!("{f:?} failed to map to a chunk buffer"),
            }
        }

        let chunk_iter = self.make_axis_sequence().into_iter().zip(
            chunk_encodings
                .iter()
                .copied()
                .zip(chunk_starts)
                .zip(chunk_ends),
        );

        // For each chunk row
        for (row, ((encoding, start), end)) in chunk_iter {
            // A chunk row with NULL bounds carries no chunk; skip it. This used to be inferred from
            // `start == end == 0.0` inside `decode_arrow`, which also swallowed real chunks at
            // coordinate zero.
            let (Some(start), Some(end)) = (start, end) else { continue };
            // For each possible main axis array (e.g. BufferFormat::Chunked)
            let mut did_decode = false;
            for (name, chunk_vals) in row {
                if let Some(chunk_vals) = chunk_vals {
                    if self.main_axis.is_none() {
                        self.main_axis =
                            Some(DataArray::from_name_and_type(&name.array_type, name.dtype))
                    }
                    if !chunk_vals.is_empty() {
                        did_decode = true;
                        match encoding {
                            NO_COMPRESSION => {
                                (ChunkingStrategy::Basic { chunk_size: 50.0 }).decode_arrow(
                                    &chunk_vals,
                                    start as f64,
                                    end as f64,
                                    self.main_axis.as_mut().unwrap(),
                                    self.delta_model,
                                );
                            }
                            DELTA_ENCODE => {
                                (ChunkingStrategy::Delta { chunk_size: 50.0 }).decode_arrow(
                                    &chunk_vals,
                                    start as f64,
                                    end as f64,
                                    self.main_axis.as_mut().unwrap(),
                                    self.delta_model,
                                );
                            }
                            NUMPRESS_LINEAR => {
                                (ChunkingStrategy::NumpressLinear { chunk_size: 50.0 })
                                    .decode_arrow(
                                        &chunk_vals,
                                        start as f64,
                                        end as f64,
                                        self.main_axis.as_mut().unwrap(),
                                        self.delta_model,
                                    );
                            },
                            GRID_ENCODING => {
                                let grid = chunk_vals.as_struct_opt().ok_or_else(|| {
                                    io::Error::new(io::ErrorKind::InvalidData, "invalid main-axis grid struct")
                                })?;
                                BufferTransformDecoder::decode_main_grid(
                                    grid, start as f64, end as f64,
                                    self.array_indices().legacy_square_root,
                                    self.main_axis.as_mut().unwrap(),
                                )?;
                            }
                            _ => {
                                unimplemented!("{encoding}")
                            }
                        }
                    }
                }
            }

            if !did_decode && encoding == GRID_ENCODING {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "missing main-axis grid payload"));
            }
            if !did_decode {
                // An EMPTY chunk-values list means a SINGLE-POINT chunk: the start point is excluded
                // from the values array, so a 1-point chunk stores nothing. The empty placeholder
                // below must match the MAIN AXIS dtype — hard-coding Float64 pushed an f64 into the
                // Int32 `tof` accumulator and panicked with DataTypeSizeMismatch, which made EVERY
                // ims-chunked archive unreadable (105 of 415 chunks are single-point at 50 Th).
                let empty_dtype = self
                    .main_axis
                    .as_ref()
                    .map(|a| crate::peak_series::array_to_arrow_type(a.dtype()))
                    .unwrap_or(DataType::Float64);
                match encoding {
                    NO_COMPRESSION => {
                        (ChunkingStrategy::Basic { chunk_size: 50.0 }).decode_arrow(
                            &arrow::array::new_empty_array(&empty_dtype),
                            start as f64,
                            end as f64,
                            self.main_axis.as_mut().unwrap(),
                            self.delta_model,
                        );
                    }
                    DELTA_ENCODE => {
                        (ChunkingStrategy::Delta { chunk_size: 50.0 }).decode_arrow(
                            &arrow::array::new_empty_array(&empty_dtype),
                            start as f64,
                            end as f64,
                            self.main_axis.as_mut().unwrap(),
                            self.delta_model,
                        );
                    }
                    NUMPRESS_LINEAR | GRID_ENCODING => {
                        // This chunk is never empty if it is valid
                    }
                    // A grid row always holds its first index, so it is never empty either.
                    _ => {
                        unimplemented!("{encoding}")
                    }
                }
            }
        }
        Ok(())
    }

    fn array_indices(&self) -> &'a ArrayIndex {
        self.array_indices
    }
}

struct ChunkScanDecoder<'a> {
    buffer_context: BufferContext,
    buffers: HashMap<Arc<BufferName>, Vec<ArrayRef>>,
    main_axis_buffers: Vec<(Arc<BufferName>, ArrayRef)>,
    main_axis: Option<DataArray>,
    metadata: &'a ReaderMetadata,
    query_range: Option<SimpleInterval<f64>>,
    buffer_name_cache: BufferNameCache<'a>,
}

impl<'a> ChunkScanDecoder<'a> {
    fn new(
        buffer_context: BufferContext,
        metadata: &'a ReaderMetadata,
        query_range: Option<SimpleInterval<f64>>,
        array_indices: &'a ArrayIndex,
    ) -> Self {
        Self {
            buffer_context,
            buffers: Default::default(),
            main_axis_buffers: Default::default(),
            main_axis: None,
            metadata,
            query_range,
            buffer_name_cache: BufferNameCache::new(array_indices),
        }
    }

    fn clear(&mut self) {
        self.buffers.clear();
        self.main_axis_buffers.clear();
        self.main_axis = None;
    }

    fn make_axis_sequence(&mut self) -> Vec<Vec<(Arc<BufferName>, Option<Arc<dyn Array>>)>> {
        let mut rows: Vec<Vec<(Arc<BufferName>, Option<Arc<dyn Array>>)>> = Vec::new();
        let n_rows = if let Some((_, block)) = self.main_axis_buffers.first() {
            block.len()
        } else {
            return rows;
        };
        rows.resize(n_rows, Vec::new());
        for (name, view) in self.main_axis_buffers.drain(..) {
            if let Some(view_rows) = view.as_list_opt::<i64>() {
                for (i, row) in view_rows.iter().enumerate() {
                    rows[i].push((name.clone(), row));
                }
            } else if let Some(view_rows) = view.as_list_opt::<i32>() {
                for (i, row) in view_rows.iter().enumerate() {
                    rows[i].push((name.clone(), row));
                }
            } else if view.as_struct_opt().is_some() {
                // A grid struct column (`<array>_grid`): one struct row per chunk row.
                for i in 0..view.len() {
                    rows[i].push((name.clone(), (!view.is_null(i)).then(|| view.slice(i, 1))));
                }
            } else {
                panic!("Unsupported data type {:?} for main sequence array {name}", view.data_type());
            }
        }
        return rows;
    }

    fn decode_batch(&mut self, batch: RecordBatch) -> Result<RecordBatch, ArrowError> {
        let root = batch.column(0).as_struct();
        let mut chunk_encodings: Vec<_> = Vec::new();
        let mut chunk_starts = None;
        let mut chunk_ends = None;
        let mut delta_model_cache = OneCache::default();

        let entity_index = root
            .column(0)
            .as_primitive::<UInt64Type>()
            .values()
            .to_vec();

        for (f, arr) in root.fields().iter().zip(root.columns()).skip(1) {
            let name = self.buffer_name_cache.get(f.name());
            match (chunk_column_role(name.as_deref(), f.name()), name) {
                (Some(BufferFormat::ChunkBoundsStart), _) => {
                    chunk_starts = Some(coerce_bounds_array(arr));
                }
                (Some(BufferFormat::ChunkBoundsEnd), _) => {
                    chunk_ends = Some(coerce_bounds_array(arr));
                }
                (Some(BufferFormat::ChunkEncoding), _) => {
                    chunk_encodings = AnyCURIEArray::try_from(arr).unwrap().to_vec();
                }
                (Some(BufferFormat::Index), _) => {}
                (Some(BufferFormat::Chunk), Some(name)) => {
                    log::trace!(
                        "Storing {name} with {:?} and {} entries",
                        arr.data_type(),
                        arr.len(),
                    );
                    self.main_axis_buffers.push((name, arr.clone()));
                }
                (Some(BufferFormat::ChunkSecondary | BufferFormat::Point), Some(name)) => {
                    self.buffers.entry(name).or_default().push(arr.clone());
                }
                (Some(BufferFormat::ChunkTransform), Some(name)) => {
                    if self
                        .buffer_name_cache
                        .is_chunk_transform_for_main_chunk(f.name(), &name)
                    {
                        self.main_axis_buffers.push((name, arr.clone()));
                    } else {
                        self.buffers.entry(name).or_default().push(arr.clone());
                    }
                }
                _ => log::warn!("{f:?} failed to map to a chunk buffer"),
            }
        }

        // Accumulate the per-point spectrum association
        let mut entity_idx_acc: Vec<u64> = Vec::with_capacity(entity_index.len());

        let chunk_iter = self.make_axis_sequence().into_iter().zip(
            chunk_encodings
                .iter()
                .copied()
                .zip(chunk_starts.unwrap())
                .zip(chunk_ends.unwrap())
                .zip(entity_index),
        );

        // For each chunk row
        for (rows, (((encoding, start), end), entity_index)) in chunk_iter {
            // See the note in `ChunkDecoder::decode_batch`: null bounds mean "no chunk here".
            let (Some(start), Some(end)) = (start, end) else { continue };
            // For each possible main axis array (e.g. BufferFormat::Chunked)
            let mut did_decode = false;
            for (name, chunk_vals) in rows {
                if self.main_axis.is_none() {
                    self.main_axis =
                        Some(DataArray::from_name_and_type(&name.array_type, name.dtype))
                }
                if let Some(chunk_vals) = chunk_vals {
                    if !chunk_vals.is_empty() {
                        did_decode = true;
                        match encoding {
                            NO_COMPRESSION => {
                                let delta_model = delta_model_cache.get(entity_index, || {
                                    self.metadata.model_deltas_for(entity_index as usize)
                                });

                                let n_points_added = (ChunkingStrategy::Basic { chunk_size: 50.0 })
                                    .decode_arrow(
                                        &chunk_vals,
                                        start as f64,
                                        end as f64,
                                        self.main_axis.as_mut().unwrap(),
                                        delta_model.as_ref(),
                                    );
                                entity_idx_acc
                                    .extend(std::iter::repeat_n(entity_index, n_points_added));
                            }
                            DELTA_ENCODE => {
                                let delta_model = delta_model_cache.get(entity_index, || {
                                    self.metadata.model_deltas_for(entity_index as usize)
                                });

                                let n_points_added = (ChunkingStrategy::Delta { chunk_size: 50.0 })
                                    .decode_arrow(
                                        &chunk_vals,
                                        start as f64,
                                        end as f64,
                                        self.main_axis.as_mut().unwrap(),
                                        delta_model.as_ref(),
                                    );
                                entity_idx_acc
                                    .extend(std::iter::repeat_n(entity_index, n_points_added));
                            }
                            NUMPRESS_LINEAR => {
                                let delta_model = delta_model_cache.get(entity_index, || {
                                    self.metadata.model_deltas_for(entity_index as usize)
                                });
                                let n_points_added =
                                    (ChunkingStrategy::NumpressLinear { chunk_size: 50.0 })
                                        .decode_arrow(
                                            &chunk_vals,
                                            start as f64,
                                            end as f64,
                                            self.main_axis.as_mut().unwrap(),
                                            delta_model.as_ref(),
                                        );
                                entity_idx_acc
                                    .extend(std::iter::repeat_n(entity_index, n_points_added));
                            }
                            GRID_ENCODING => {
                                let grid = chunk_vals.as_struct_opt().ok_or_else(|| {
                                    ArrowError::InvalidArgumentError("invalid main-axis grid struct".into())
                                })?;
                                let n_points_added = BufferTransformDecoder::decode_main_grid(
                                    grid, start as f64, end as f64,
                                    self.array_indices().legacy_square_root,
                                    self.main_axis.as_mut().unwrap(),
                                ).map_err(|e| ArrowError::InvalidArgumentError(format!("spectrum/entity {entity_index}: {e}")))?;
                                entity_idx_acc.extend(std::iter::repeat_n(entity_index, n_points_added));
                            }
                            _ => {
                                unimplemented!("{encoding}")
                            }
                        }
                    }
                }
            }
            if !did_decode && encoding == GRID_ENCODING {
                return Err(ArrowError::InvalidArgumentError(format!("spectrum/entity {entity_index}: missing main-axis grid payload")));
            }
            if !did_decode {
                // An EMPTY chunk-values list means a SINGLE-POINT chunk: the start point is excluded
                // from the values array, so a 1-point chunk stores nothing. The empty placeholder
                // below must match the MAIN AXIS dtype — hard-coding Float64 pushed an f64 into the
                // Int32 `tof` accumulator and panicked with DataTypeSizeMismatch, which made EVERY
                // ims-chunked archive unreadable (105 of 415 chunks are single-point at 50 Th).
                let empty_dtype = self
                    .main_axis
                    .as_ref()
                    .map(|a| crate::peak_series::array_to_arrow_type(a.dtype()))
                    .unwrap_or(DataType::Float64);
                // The recovered start point is a REAL point and must be attributed to its entity,
                // exactly as the decoded branches above do. Dropping it here left `entity_idx_acc`
                // one short per single-point chunk while the axis and secondary columns stayed
                // full-length — a StructArray length mismatch at assembly, or, if that validation
                // were bypassed, every later point silently attributed to the wrong spectrum.
                let n_points_added = match encoding {
                    NO_COMPRESSION => (ChunkingStrategy::Basic { chunk_size: 50.0 }).decode_arrow(
                        &arrow::array::new_empty_array(&empty_dtype),
                        start as f64,
                        end as f64,
                        self.main_axis.as_mut().unwrap(),
                        None,
                    ),
                    DELTA_ENCODE => (ChunkingStrategy::Delta { chunk_size: 50.0 }).decode_arrow(
                        &arrow::array::new_empty_array(&empty_dtype),
                        start as f64,
                        end as f64,
                        self.main_axis.as_mut().unwrap(),
                        None,
                    ),
                    // Never legitimately empty.
                    NUMPRESS_LINEAR | GRID_ENCODING => 0,
                    _ => {
                        unimplemented!("{encoding}")
                    }
                };
                entity_idx_acc.extend(std::iter::repeat_n(entity_index, n_points_added));
            }
        }

        // Reuse the same API that builds into a [`DataArray`] incrementally
        let axis = self.main_axis.take().unwrap();
        let buffer_name = self
            .main_axis_buffers
            .first()
            .map(|v| v.0.clone())
            .unwrap_or_else(|| {
                let entry = self
                    .array_indices()
                    .iter()
                    .filter(|e| e.buffer_format == BufferFormat::Chunk)
                    .min_by(|a, b| a.sorting_rank.cmp(&b.sorting_rank))
                    .map(|e| Arc::new(e.as_buffer_name()));
                entry.unwrap_or_else(|| {
                    log::warn!("Failed to infer buffer name");
                    let buffer_name = BufferName::from_data_array(self.buffer_context, &axis);
                    Arc::new(buffer_name)
                })
            });
        let axis = data_array_to_arrow_array(&buffer_name, &axis).unwrap();
        let entity_idx = UInt64Array::from(entity_idx_acc);

        let mut fields = Vec::with_capacity(self.buffers.len() + 1);
        fields.push(buffer_name.context.index_field());
        // Grid main axis: hand back m/z, reconstructed per point, so the window below filters m/z
        // and not TOF bins (the integer axis compared against an m/z window selected garbage).
        let axis = match super::point::chunk_grid_axis_entry(self.array_indices()) {
            Some(grid) => {
                let mz = super::point::GridModel::new(grid).reconstruct(
                    &axis,
                    &entity_idx,
                    None,
                    self.metadata.spectra.grid_coefficients.as_ref(),
                )?;
                fields.push(Arc::new(Field::new("mz", DataType::Float64, true)));
                Arc::new(mz) as ArrayRef
            }
            None => {
                fields.push(Arc::new(
                    Arc::unwrap_or_clone(buffer_name.to_field())
                        .with_name(buffer_name.to_string().replace("_chunk_values", "")),
                ));
                axis
            }
        };

        let mut arrays = Vec::with_capacity(self.buffers.len() + 1);
        arrays.push(Arc::new(entity_idx) as ArrayRef);
        arrays.push(axis);

        for (name, chunks) in self.buffers.drain() {
            // Draft 6: list and large_list are equivalent; a third-party small-offset chunk list is
            // widened here so the i64 views below hold for both (they panicked on `list`).
            let chunks: Vec<ArrayRef> = chunks.iter().map(widen_list).collect::<Result<_, _>>()?;
            let decoder: Option<BufferTransformDecoder> = name.transform.try_into().ok();
            let chunks = match decoder {
                Some(decoder) => {
                    let chunks: Vec<ArrayRef> = chunks
                        .iter()
                        .flat_map(|a| -> Vec<ArrayRef> {
                            if a.as_struct_opt().is_some() {
                                // A secondary grid struct: all of its rows at once.
                                vec![decoder.decode(&name, a)]
                            } else {
                                a.as_list::<i64>()
                                    .iter()
                                    .map(|b| decoder.decode(&name, b.as_ref().unwrap()))
                                    .collect()
                            }
                        })
                        .collect();
                    let chunks: Vec<&dyn Array> = chunks.iter().map(|a| a as &dyn Array).collect();
                    let chunks = arrow::compute::concat(&chunks)?;
                    chunks
                }
                None => {
                    let chunks: Vec<&ArrayRef> = chunks
                        .iter()
                        .map(|a| a.as_ref().as_list::<i64>().values())
                        .collect();

                    macro_rules! fill_null {
                        ($arr:ident, $p:ty, $out:expr) => {
                            if let Some(arr) = $arr.as_primitive_opt::<$p>() {
                                let vals = arr.values().clone();
                                $out.push(
                                    Arc::new(PrimitiveArray::<$p>::new(vals, None)) as ArrayRef
                                );
                                true
                            } else {
                                false
                            }
                        };
                    }

                    let had_nulls = chunks.iter().any(|c| c.null_count() > 0);
                    log::trace!("Found nulls in {name:?}");
                    if had_nulls {
                        let mut chunks_out: Vec<Arc<dyn Array>> = Vec::with_capacity(chunks.len());
                        for chunk in chunks.iter() {
                            if chunk.null_count() == 0 {
                                chunks_out.push((*chunk).clone());
                                continue;
                            }
                            if fill_null!(chunk, Int64Type, &mut chunks_out) {
                            } else if fill_null!(chunk, UInt64Type, &mut chunks_out) {
                            } else if fill_null!(chunk, Float64Type, &mut chunks_out) {
                            } else if fill_null!(chunk, Int32Type, &mut chunks_out) {
                            } else if fill_null!(chunk, UInt32Type, &mut chunks_out) {
                            } else if fill_null!(chunk, Float32Type, &mut chunks_out) {
                            } else if fill_null!(chunk, Int8Type, &mut chunks_out) {
                            } else if fill_null!(chunk, UInt8Type, &mut chunks_out) {
                            } else {
                                chunks_out.push((*chunk).clone());
                            }
                        }
                        let chunks: Vec<_> = chunks_out.iter().map(|v| v.as_ref()).collect();
                        arrow::compute::concat(&chunks)?
                    } else {
                        let chunks: Vec<_> = chunks.iter().map(|v| v.as_ref()).collect();
                        arrow::compute::concat(&chunks)?
                    }
                }
            };
            arrays.push(chunks);
            // A decoded grid column goes out under the array's own name and type
            // (`mean_inverse_reduced_ion_mobility`, float64), not the struct column's.
            let out_name = if matches!(name.transform, Some(crate::buffer_descriptors::BufferTransform::GridEncoding)) {
                (*name).clone().with_format(BufferFormat::ChunkSecondary).with_transform(None)
            } else {
                (*name).clone()
            };
            fields.push(out_name.to_field());
        }

        let fields: Fields = fields.into();

        let mut batch: ArrayRef = Arc::new(StructArray::new(fields.clone(), arrays, None));

        if let Some(query_range) = self.query_range.as_ref() {
            let v = batch.as_struct().column(1);
            let mask = query_range.contains_dy(v);
            batch = arrow::compute::filter(&batch, &mask)?;
        }

        let dt = DataType::Struct(fields.clone());
        let batch = StructArray::new(
            vec![Arc::new(Field::new("chunk", dt, false))].into(),
            vec![batch],
            None,
        );
        self.clear();
        let batch = RecordBatch::from(batch);
        Ok(batch)
    }

    fn array_indices(&self) -> &'a ArrayIndex {
        self.buffer_name_cache.array_indices()
    }
}

#[derive(Debug)]
pub struct ChunkDataReader<T: ChunkReader + 'static> {
    builder: ParquetRecordBatchReaderBuilder<T>,
    buffer_context: BufferContext,
}

impl<T: ChunkReader + 'static> ChunkQuerySource for ChunkDataReader<T> {
    fn metadata(&self) -> &ParquetMetaData {
        self.builder.metadata()
    }

    fn buffer_context(&self) -> BufferContext {
        self.buffer_context
    }
}

impl<T: ChunkReader + 'static> ChunkDataReader<T> {
    pub fn new(builder: ParquetRecordBatchReaderBuilder<T>, buffer_context: BufferContext) -> Self {
        Self {
            builder,
            buffer_context,
        }
    }

    pub(crate) fn load_cache_block(
        self,
        index_range: SimpleInterval<u64>,
        array_indices: Arc<ArrayIndex>,
        query_indices: &impl BasicChunkQueryIndex,
    ) -> io::Result<ChunkDataCacheBlock> {
        let (rows, predicate) = self.prepare_cache_block_query(index_range, query_indices);
        let schema = self.builder.schema().clone();
        let reader = self
            .builder
            .with_row_selection(rows)
            .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
            .build()?;

        let mut batches = Vec::new();
        for bat in reader {
            batches.push(
                bat.inspect_err(|e| log::error!("Failed to load batch for cache block: {e}"))
                    .map_err(io::Error::other)?,
            );
        }

        let batch =
            arrow::compute::concat_batches(&schema, batches.iter()).map_err(io::Error::other)?;

        Ok(ChunkDataCacheBlock::new(
            batch,
            index_range,
            array_indices,
            None,
            None,
            self.buffer_context,
        ))
    }

    pub fn scan_chunks_for<'a>(
        self,
        index_range: MaskSet,
        query_range: Option<SimpleInterval<f64>>,
        metadata: &'a ReaderMetadata,
        array_indices: &'a ArrayIndex,
        query_indices: &impl BasicChunkQueryIndex,
    ) -> io::Result<impl Iterator<Item = Result<RecordBatch, ArrowError>>> {
        let buffer_context = self.buffer_context();
        let (rows, row_group_indices, predicate) =
            self.prepare_scan(
                index_range,
                query_range.filter(|_| !array_indices.legacy_square_root),
                array_indices,
                query_indices,
            );

        let reader = self
            .builder
            .with_row_groups(row_group_indices)
            .with_row_selection(rows)
            .with_row_filter(predicate)
            .with_batch_size(4096)
            .build()?;

        let mut decoder =
            ChunkScanDecoder::new(buffer_context, metadata, query_range, array_indices);

        let it = reader.map(move |batch| -> Result<RecordBatch, ArrowError> {
            batch.and_then(|batch| decoder.decode_batch(batch))
        });

        Ok(Box::new(it))
    }

    pub fn decode_chunks<I: Iterator<Item = RecordBatch>>(
        reader: I,
        array_indices: &ArrayIndex,
        delta_model: Option<&RegressionDeltaModel<f64>>,
    ) -> io::Result<BinaryArrayMap> {
        let mut decoder = ChunkDecoder::new(array_indices, delta_model);
        for batch in reader {
            decoder.decode_batch(batch)?;
        }
        let bin_map = decoder.compile_buffers()?;
        Ok(bin_map)
    }

    pub fn read_chunks_for(
        self,
        query: u64,
        query_indices: &impl BasicChunkQueryIndex,
        array_indices: &ArrayIndex,
        delta_model: Option<&RegressionDeltaModel<f64>>,
        page_query: Option<PageQuery>,
    ) -> io::Result<BinaryArrayMap> {
        if let Some((rows, rg_idx_acc, proj, predicate)) =
            self.prepare_chunks_of(query, query_indices, page_query)
        {
            log::trace!("{query} @ chunk spread across row groups {rg_idx_acc:?}");
            let reader = self
                .builder
                .with_row_groups(rg_idx_acc)
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .with_projection(proj)
                .build()?;

            let mut decoder = ChunkDecoder::new(array_indices, delta_model);
            for batch in reader {
                decoder.decode_batch(batch.map_err(io::Error::other)?)?;
            }
            Ok(decoder.compile_buffers()?)
        } else {
            let mut bin_map = BinaryArrayMap::new();
            for k in array_indices.iter().filter(|k| chunk_signal(k.buffer_format)) {
                bin_map.add(k.as_buffer_name().as_data_array(0));
            }
            Ok(bin_map)
        }
    }
}

#[cfg(feature = "async")]
mod async_impl {
    use super::*;
    use futures::{StreamExt, stream::BoxStream};
    use parquet::arrow::{ParquetRecordBatchStreamBuilder, async_reader::AsyncFileReader};

    use crate::reader::chunk::ChunkQuerySource;

    pub struct AsyncChunkReader<T: AsyncFileReader + 'static + Unpin + Send> {
        builder: ParquetRecordBatchStreamBuilder<T>,
        buffer_context: BufferContext,
    }

    impl<T: AsyncFileReader + 'static + Unpin + Send> AsyncChunkReader<T> {
        pub fn new(
            builder: ParquetRecordBatchStreamBuilder<T>,
            buffer_context: BufferContext,
        ) -> Self {
            Self {
                builder,
                buffer_context,
            }
        }

        pub fn scan_chunks_for<'a>(
            self,
            index_range: MaskSet,
            query_range: Option<SimpleInterval<f64>>,
            metadata: &'a ReaderMetadata,
            array_indices: &'a ArrayIndex,
            query_indices: &'a impl BasicChunkQueryIndex,
        ) -> io::Result<BoxStream<'a, Result<RecordBatch, ArrowError>>> {
            let buffer_context = self.buffer_context();
            let (rows, row_group_indices, predicate) =
                self.prepare_scan(
                index_range,
                query_range.filter(|_| !array_indices.legacy_square_root),
                array_indices,
                query_indices,
            );

            let reader = self
                .builder
                .with_row_groups(row_group_indices)
                .with_row_selection(rows)
                .with_row_filter(predicate)
                .with_batch_size(4096)
                .build()?;

            let mut decoder =
                ChunkScanDecoder::new(buffer_context, metadata, query_range, array_indices);

            let it = reader.map(move |batch| -> Result<RecordBatch, ArrowError> {
                decoder.decode_batch(batch?)
            });

            Ok(it.boxed())
        }

        pub async fn read_chunks_for(
            self,
            query: u64,
            query_indices: &impl BasicChunkQueryIndex,
            array_indices: &ArrayIndex,
            delta_model: Option<&RegressionDeltaModel<f64>>,
            page_query: Option<PageQuery>,
        ) -> io::Result<BinaryArrayMap> {
            if let Some((rows, rg_idx_acc, proj, predicate)) =
                self.prepare_chunks_of(query, query_indices, page_query)
            {
                log::trace!("{query} @ chunk spread across row groups {rg_idx_acc:?}");
                let mut reader = self
                    .builder
                    .with_row_groups(rg_idx_acc)
                    .with_row_selection(rows)
                    .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                    .with_projection(proj)
                    .build()?;

                let mut decoder = ChunkDecoder::new(array_indices, delta_model);

                while let Some(bat) = reader.next().await.transpose()? {
                    decoder.decode_batch(bat)?;
                }

                Ok(decoder.compile_buffers()?)
                // Self::decode_chunks(reader.flatten(), spectrum_array_indices, delta_model)
            } else {
                let mut bin_map = BinaryArrayMap::new();
                for k in array_indices.iter().filter(|k| chunk_signal(k.buffer_format)) {
                    bin_map.add(k.as_buffer_name().as_data_array(0));
                }
                Ok(bin_map)
            }
        }

        pub(crate) async fn load_cache_block(
            self,
            index_range: SimpleInterval<u64>,
            array_indices: Arc<ArrayIndex>,
            query_indices: &impl BasicChunkQueryIndex,
        ) -> io::Result<ChunkDataCacheBlock> {
            let (rows, predicate) = self.prepare_cache_block_query(index_range, query_indices);
            let context = self.buffer_context();
            let schema = self.builder.schema().clone();
            let mut reader = self
                .builder
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .build()?;

            let mut batches = Vec::new();

            while let Some(bat) = reader.next().await.transpose()? {
                batches.push(bat);
            }

            let batch = arrow::compute::concat_batches(&schema, batches.iter())
                .map_err(io::Error::other)?;

            Ok(ChunkDataCacheBlock::new(
                batch,
                index_range,
                array_indices,
                None,
                None,
                context,
            ))
        }
    }

    impl<T: AsyncFileReader + 'static + Unpin + Send> ChunkQuerySource for AsyncChunkReader<T> {
        fn metadata(&self) -> &parquet::file::metadata::ParquetMetaData {
            self.builder.metadata()
        }

        fn buffer_context(&self) -> BufferContext {
            self.buffer_context
        }
    }
}

#[cfg(feature = "async")]
pub use async_impl::AsyncChunkReader;

pub(crate) fn make_ion_mobility_filter<'a>(
    it: Box<dyn Iterator<Item = Result<RecordBatch, ArrowError>> + 'a>,
    ion_mobility_range: SimpleInterval<f64>,
    im_name: &'a ArrayIndexEntry,
) -> Box<dyn Iterator<Item = Result<RecordBatch, ArrowError>> + 'a> {
    let it = it.map(move |bat| -> Result<RecordBatch, ArrowError> {
        let bat = bat?;
        let arr = bat
            .column(0)
            .as_struct()
            .column_by_name(&im_name.name)
            .unwrap();
        let mask = ion_mobility_range.contains_dy(&arr);
        arrow::compute::filter_record_batch(&bat, &mask)
    });
    Box::new(it)
}




/// `arr` as a `LargeList` when it is a `List` (same item field), otherwise unchanged.
pub(crate) fn widen_list(arr: &ArrayRef) -> Result<ArrayRef, ArrowError> {
    match arr.data_type() {
        DataType::List(f) => arrow::compute::cast(arr, &DataType::LargeList(f.clone())),
        _ => Ok(arr.clone()),
    }
}
