use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, prelude::*},
    marker::PhantomData,
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayBuilder, AsArray, BooleanArray, RecordBatch},
    datatypes::{Field, FieldRef, Schema},
};
use mzpeaks::{CentroidPeak, DeconvolutedPeak};
use parquet::{
    arrow::{ArrowWriter, arrow_writer::ArrowWriterOptions},
    basic::Compression,
    encryption::encrypt::FileEncryptionProperties,
    file::metadata::KeyValue,
    file::properties::WriterProperties,
};

use mzdata::{
    io::{RandomAccessSpectrumSource, StreamingSpectrumIterator},
    meta::{FileMetadataConfig, MSDataFileMetadata},
    params::ControlledVocabulary,
    prelude::*,
    spectrum::{ArrayType, BinaryArrayMap, Chromatogram, MultiLayerSpectrum, SignalContinuity},
};

use crate::{
    BufferName,
    archive::{DataKind, EntityType, FileEntry, MzPeakArchiveType, ZipArchiveWriter},
    buffer_descriptors::BufferOverrideTable,
    constants::{
        CHROMATOGRAM_COUNT, CHROMATOGRAM_DATA_POINT_COUNT, SPECTRUM_COUNT,
        SPECTRUM_DATA_POINT_COUNT, WAVELENGTH_SPECTRUM_COUNT, WAVELENGTH_SPECTRUM_DATA_ARRAYS_NAME,
    },
    grid::GridPolicyTable,
    param::ControlledVocabularyEntry,
    peak_series::{ArrayIndex, BufferContext, ToMzPeakDataSeries, array_map_to_schema_arrays},
    validation::DigestSummary,
    writer::{base::{GenericDataArrayWriter, centroid_arrays_beyond_peaks}, builder::SpectrumFieldVisitors},
};
use crate::{
    chunk_series::{ArrowArrayChunk, ChunkingStrategy},
    constants::{
        CHROMATOGRAM_ARRAY_INDEX, SPECTRUM_ARRAY_INDEX, WAVELENGTH_SPECTRUM_ARRAY_INDEX,
        WAVELENGTH_SPECTRUM_DATA_POINT_COUNT,
    },
    validation::SHA512HashingStream,
};

/// A row processing reference is optional even when an old Parquet writer made it required.
pub fn nullable_entity_processing_schema(schema: &Schema) -> Schema {
    if let Some((index, field)) = schema.column_with_name("data_processing_id").filter(|(_, field)| !field.is_nullable()) {
        let mut fields = schema.fields().to_vec();
        fields[index] = Arc::new(field.clone().with_nullable(true));
        Schema::new_with_metadata(fields, schema.metadata().clone())
    } else {
        schema.clone()
    }
}

/// Entity metadata inherits the run's processing history when its row reference is null.
pub fn omit_default_entity_processing(
    batch: &RecordBatch,
    default: &str,
) -> Result<Option<RecordBatch>, arrow::error::ArrowError> {
    let Some((index, _)) = batch.schema().column_with_name("data_processing_id") else {
        return Ok(None);
    };
    let array = batch.column(index);
    if array.null_count() == array.len() {
        return Ok(None);
    }
    let Some(values) = crate::param::processing_id_strings(array)? else {
        return Ok(None);
    };
    let is_default: BooleanArray = values.as_string::<i64>().iter().map(|id| id == Some(default)).collect();
    if is_default.true_count() == 0 {
        return Ok(None);
    }
    let mut columns = batch.columns().to_vec();
    columns[index] = arrow::compute::nullif(array, &is_default)?;
    let schema = nullable_entity_processing_schema(batch.schema_ref());
    RecordBatch::try_new(Arc::new(schema), columns).map(Some)
}

mod array_buffer;
mod base;
mod builder;
mod mini_peak;
mod row_group;
mod split;
mod visitor;

pub use array_buffer::{
    ArrayBufferWriter, ArrayBufferWriterVariants, ArrayBuffersBuilder, ChunkBuffers, PointBuffers,
    SignalTally,
};
pub use base::{AbstractMzPeakWriter, DATA_PAGE_WRITER_VERSION, METADATA_ZSTD_LEVEL};
pub use builder::{ArrayConversionHelper, ColumnEncoding, DataColumnEncodings, MzPeakWriterBuilder, WriteBatchConfig};
pub use row_group::{
    DEFAULT_ROW_GROUP_BYTES, RowGroupCut, RowGroupCutter, batch_bytes, row_group_max_bytes,
    unbounded_rows, write_row_groups,
};
pub use split::UnpackedMzPeakWriterType;

pub use visitor::{
    ActivationBuilder, AuxiliaryArrayBuilder, CURIEBuilder, ChromatogramBuilder,
    ChromatogramDetailsBuilder, CustomBuilderFromParameter, CustomBuilderFromParameterDerived,
    IsolationWindowBuilder, NO_INSTRUMENT_CONFIGURATION, ParamBuilder, ParamListBuilder, ParamValueBuilder, PrecursorBuilder,
    ScanBuilder, ScanWindowBuilder, SelectedIonBuilder, SpectrumBuilder, SpectrumDetailsBuilder,
    SpectrumVisitor, StructVisitor, StructVisitorBuilder, VisitorBase, WavelengthSpectrumBuilder,
    inflect_cv_term_to_column_name,
};

pub(crate) use base::implement_mz_metadata;
pub(crate) use mini_peak::MiniPeakWriterType;

/*
Internal helper function that, given an iterator over spectra, will
perform the requested overrides and encodings to the data buffers and
construct a Parquet schema.
*/
struct ArrayTypesSampler<'a> {
    overrides: &'a BufferOverrideTable,
    use_chunked_encoding: Option<&'a ChunkingStrategy>,
    is_profile: i32,
    grid_policy: Option<&'a GridPolicyTable>,
}

/// Mirrors the routing test in `AbstractMzPeakWriter::write_spectrum`: a non-MS spectrum that carries
/// the wavelength axis is written to the wavelength facet, whose schema is fixed
/// (`add_default_fields_for_context`), never to `spectra_data` / `spectra_peaks`. Sampling it against
/// the m/z main axis finds no axis, spills its intensity array to `auxiliary_arrays`, and trips the
/// `guard_not_signal_array` debug assertion (a logged BUG per spectrum per pass in release).
fn is_wavelength_spectrum<C: CentroidLike, D: DeconvolutedCentroidLike>(
    s: &impl SpectrumLike<C, D>,
) -> bool {
    s.spectrum_type().is_some_and(|t| !t.is_mass_spectrum())
        && s.raw_arrays().is_some_and(|m| {
            m.has_array(&BufferContext::WavelengthSpectrum.default_sorted_array())
        })
}

impl<'a> ArrayTypesSampler<'a> {
    fn new(
        overrides: &'a BufferOverrideTable,
        use_chunked_encoding: Option<&'a ChunkingStrategy>,
        grid_policy: Option<&'a GridPolicyTable>,
    ) -> Self {
        Self {
            overrides,
            use_chunked_encoding,
            is_profile: 0,
            grid_policy,
        }
    }

    fn from_binary_array_map(
        &mut self,
        map: &BinaryArrayMap,
        context: BufferContext,
    ) -> Option<Vec<FieldRef>> {
        // generate a schema for this chunked
        if let Some(use_chunked_encoding) = self.use_chunked_encoding {
            let local_policy: Option<GridPolicyTable> = self.grid_policy.map(|policies| {
                policies
                    .iter()
                    .map(|(k, v)| {
                        let mut local_v = v.clone();
                        local_v.maximum_error_tolerance = None;
                        local_v.set_current_grid(local_v.model_from_array_map(map, None));
                        if local_v.current_grid().is_none() {
                            log::error!("Failed to produce a grid for {k} from {:?}", map.get(k));
                        }
                        (k.clone(), local_v)
                    })
                    .collect()
            });
            ArrowArrayChunk::from_arrays(
                0,
                None,
                context.main_axis(),
                map,
                use_chunked_encoding,
                self.overrides,
                false,
                false,
                None,
                None,
                local_policy.as_ref(),
            )
            .ok()
            .and_then(|(chunks, _aux_arrays, _)| {
                chunks.first().map(|c| {
                    c.to_schema(
                        context,
                        &[
                            use_chunked_encoding.clone(),
                            ChunkingStrategy::Basic { chunk_size: 50.0 },
                        ],
                        false,
                    )
                    .fields
                    .to_vec()
                })
            })
        } else {
            array_map_to_schema_arrays(
                context,
                map,
                map.get(&context.default_sorted_array())
                    .and_then(|a| a.data_len().ok())
                    .unwrap_or_default(),
                0,
                None,
                self.overrides,
            )
            .map(|r| r.0.to_vec())
            .ok()
        }
    }

    fn from_peak_type<T: ToMzPeakDataSeries + BuildFromArrayMap>(
        &mut self,
        peaks: &[T],
    ) -> Option<Vec<FieldRef>> {
        if self.use_chunked_encoding.is_some() {
            self.from_binary_array_map(
                &BuildArrayMapFrom::as_arrays(peaks),
                BufferContext::Spectrum,
            )
        } else {
            let fields: Vec<Arc<Field>> = T::to_fields()
                .into_iter()
                .cloned()
                .map(|field| {
                    if let Some(name) =
                        BufferName::from_field(BufferContext::Spectrum, field.clone())
                    {
                        self.overrides.map(&name).to_field()
                    } else {
                        field
                    }
                })
                .collect();

            Some(fields)
        }
    }

    fn visit_chromatogram(&mut self, chromatogram: &Chromatogram) -> Option<Vec<FieldRef>> {
        self.from_binary_array_map(&chromatogram.arrays, BufferContext::Chromatogram)
    }

    fn visit_spectrum<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    >(
        &mut self,
        s: MultiLayerSpectrum<C, D>,
        prefer_peaks: bool,
    ) -> Option<Vec<FieldRef>> {
        log::trace!("Sampling arrays from {}", s.id());
        if is_wavelength_spectrum(&s) {
            return None;
        }
        if s.signal_continuity() == SignalContinuity::Profile {
            self.is_profile += 1;
        }

        if prefer_peaks {
            // DELIBERATE DEVIATION (not upstream): a spectrum the write path routes to the data
            // facet alone — profile or unknown continuity without a centroid peak set
            // (`AbstractMzPeakWriter::write_spectrum`) — describes nothing of the peak facet, and
            // is left out of its sample. Upstream sampled its raw arrays into the peak facet's
            // schema, so a profile spectrum's 64-bit intensity array typed the peak column of a
            // run whose centroid spectra reach it as float32 peak-set values: a float64 column
            // holding float32 values, larger and no more exact (every DDA run with profile MS1 and
            // centroid MS2 whose first sampled spectrum was profile; with the sampled types merging
            // in `holding_field`, every such run). A profile spectrum carrying a centroid peak set
            // is written to both facets, and its peak set is sampled here as it is written.
            let has_peak_set = matches!(
                s.peaks(),
                mzdata::spectrum::RefPeakDataLevel::Centroid(_)
                    | mzdata::spectrum::RefPeakDataLevel::Deconvoluted(_)
            );
            if s.signal_continuity() != SignalContinuity::Centroid && !has_peak_set {
                log::trace!("{} does not reach the peak facet; not sampled for it", s.id());
                return None;
            }
            // Same rule as the write path: a centroid peak set that is only part of the raw
            // arrays is sampled from the raw arrays, so the extra dimension gets a column.
            if let Some(map) = centroid_arrays_beyond_peaks(&s) {
                return self.from_binary_array_map(map, BufferContext::Spectrum);
            }
            match s.peaks() {
                mzdata::spectrum::RefPeakDataLevel::Missing => None,
                mzdata::spectrum::RefPeakDataLevel::RawData(map) => {
                    self.from_binary_array_map(map, BufferContext::Spectrum)
                }
                mzdata::spectrum::RefPeakDataLevel::Centroid(peak_set_vec) => {
                    self.from_peak_type(peak_set_vec.as_slice())
                }
                mzdata::spectrum::RefPeakDataLevel::Deconvoluted(peak_set_vec) => {
                    self.from_peak_type(peak_set_vec.as_slice())
                }
            }
        } else {
            // DELIBERATE DEVIATION (not upstream), the data-facet twin of the rule above: a
            // centroid spectrum is written to the peak facet alone (`write_spectrum_data` routes
            // every `SignalContinuity::Centroid` spectrum there, raw arrays or peak set), so its
            // arrays describe nothing of `spectra_data` and are left out of its sample. Upstream
            // sampled them, so a centroid spectrum's intensity type or extra per-peak arrays typed
            // or added data-facet columns the facet never fills (a centroid-only run's empty
            // `spectra_data` took its whole schema from them).
            if s.signal_continuity() == SignalContinuity::Centroid {
                log::trace!("{} does not reach the data facet; not sampled for it", s.id());
                return None;
            }
            s.raw_arrays()
                .and_then(|map| self.from_binary_array_map(map, BufferContext::Spectrum))
        }
    }

    fn sample_chromatogram_array_types(
        &mut self,
        iter: impl Iterator<Item = Chromatogram>,
    ) -> Vec<FieldRef> {
        let mut arrays: Vec<Arc<Field>> = Vec::new();

        let field_it = iter.flat_map(|s| self.visit_chromatogram(&s)).flatten();

        for field in field_it {
            if !arrays.iter().any(|f| f.name() == field.name()) {
                if let Some(buffer) =
                    BufferName::from_field(BufferContext::Chromatogram, field.clone())
                {
                    log::trace!("Adding {buffer:?} to schema")
                }
                arrays.push(field);
            }
        }

        arrays
    }

    fn sample_spectrum_array_types<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    >(
        &mut self,
        iter: impl Iterator<Item = MultiLayerSpectrum<C, D>>,
        prefer_peaks: bool,
    ) -> Vec<FieldRef> {
        let mut arrays: Vec<Arc<Field>> = Vec::new();

        let field_it = iter
            .flat_map(|s| self.visit_spectrum(s, prefer_peaks))
            .flatten();

        for field in field_it {
            if !arrays.iter().any(|f| f.name() == field.name()) {
                if let Some(buffer) = BufferName::from_field(BufferContext::Spectrum, field.clone())
                {
                    log::trace!("Adding {buffer:?} to schema")
                }
                arrays.push(field);
            }
        }

        if self.is_profile > 0 {
            log::debug!("Detected profile spectra");
        }
        arrays
    }
}

/// Collect arrays fields from an iterator of chromatograms to prepare the data file schema.
///
/// This consumes the entire iterator.
///
/// # Arguments
/// `reader`: The stream of chromatograms to read from
/// `overrides`: The array mapping rules override array data types.
/// `use_chunked_encoding`: The chunk encoding format to use, if any
pub fn sample_array_types_from_chromatograms<I: Iterator<Item = Chromatogram>>(
    iter: I,
    overrides: &BufferOverrideTable,
    use_chunked_encoding: Option<&ChunkingStrategy>,
) -> Vec<Arc<Field>> {
    ArrayTypesSampler::new(overrides, use_chunked_encoding, None)
        .sample_chromatogram_array_types(iter)
}

/// Collect arrays fields from spectra in a [`StreamingSpectrumIterator`] to prepare
/// the data file schema.
///
/// This consumes only the next 10 spectra.
///
/// # Arguments
/// `reader`: The stream of spectra to read from
/// `overrides`: The array mapping rules override array data types.
/// `use_chunked_encoding`: The chunk encoding format to use, if any
pub fn sample_array_types_from_spectrum_stream<
    C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    I: Iterator<Item = MultiLayerSpectrum<C, D>>,
>(
    reader: &mut StreamingSpectrumIterator<C, D, MultiLayerSpectrum<C, D>, I>,
    overrides: &BufferOverrideTable,
    use_chunked_encoding: Option<&ChunkingStrategy>,
    grid_policies: Option<&GridPolicyTable>,
) -> Vec<Arc<Field>>
where
    MultiLayerSpectrum<C, D>: Clone,
{
    reader.populate_buffer(10);
    let mut sampler = ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies);
    sampler.sample_spectrum_array_types(reader.iter_buffer().cloned(), false)
}

/// Collect arrays fields from spectra in a [`RandomAccessSpectrumSource`] to prepare
/// the data file schema.
///
/// For sources with more than 50 spectra this examines five fixed control points
/// (first, 100th, quarter, half, three-quarter). If every one of them is empty -- routine
/// for ion-mobility data, which is mostly zero-length ramp slots -- it falls back to scanning
/// forward for the first few spectra that actually carry data, because an empty array schema
/// leaves a chunked buffer with only the default arrays (f64 m/z, f32 intensity) as chunk
/// columns, and every other array of the real spectra spills to `auxiliary_arrays`. Smaller
/// sources are read in full.
///
/// # Arguments
/// `reader`: The stream of spectra to read from
/// `overrides`: The array mapping rules override array data types.
/// `use_chunked_encoding`: The chunk encoding format to use, if any
/// `prefer_peaks`: Try to build array information from the most refined peak data representation available, falling
/// back to
pub fn sample_array_types_from_spectrum_source<
    C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
>(
    reader: &mut R,
    overrides: &BufferOverrideTable,
    use_chunked_encoding: Option<&ChunkingStrategy>,
    prefer_peaks: bool,
    grid_policies: Option<&GridPolicyTable>,
) -> Vec<Arc<Field>> {
    let n = reader.len();
    if n == 0 {
        return Vec::new();
    }

    if n > 50 {
        let pts = [0, 100.min(n - 1), n / 4, n / 2, (n / 2 + n / 4)];
        log::trace!("{n} spectra detected, sampling arrays from control points {pts:?}");
        let it = pts
            .into_iter()
            .flat_map(|i| reader.get_spectrum_by_index(i));
        let fields = ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies)
            .sample_spectrum_array_types(it, prefer_peaks);
        if !fields.is_empty() {
            return fields;
        }

        // Every control point was a zero-length spectrum, so the sample described nothing.
        //
        // This is routine for ion-mobility data: a PASEF/IMS mzML is mostly empty ramp slots
        // (~80% of `Hela_QC_PASEF_Slot1-first-6-frames.mzML` has `defaultArrayLength="0"`), and
        // the control points are fixed positions that can all miss the data. An empty field set
        // is NOT harmless: `ArrayBufferBuilder::build_chunked` then declares only the default
        // arrays (f64 m/z, f32 intensity), and every other array of the real spectra spills to
        // `auxiliary_arrays`. (Until review 2026-09-30 it installed POINT-shaped scalars, and the
        // writer panicked — "expected Float32 but found LargeList(Float32)" — on the first real
        // spectrum.)
        //
        // Widening or reshuffling `pts` cannot fix this — a file whose only non-empty spectrum
        // sits at an unprobed index still defeats any fixed probe set. Scan instead, and stop as
        // soon as enough spectra with data have been seen to describe the arrays. This is lazy:
        // on the happy path above we never get here, and here we read only up to the first few
        // non-empty spectra.
        log::debug!(
            "control points {pts:?} yielded no array fields (all sampled spectra empty, or none \
             this facet stores); scanning forward for spectra with data"
        );
        let it = (0..n)
            .flat_map(|i| reader.get_spectrum_by_index(i))
            .filter(|s| !s.peaks().is_empty() && !is_wavelength_spectrum(s))
            .take(pts.len());
        let fields = ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies)
            .sample_spectrum_array_types(it, prefer_peaks);
        if fields.is_empty() {
            // The file genuinely has no signal anywhere. No chunk batch is ever produced;
            // `build_chunked` gives the empty facet a default-typed chunk schema.
            log::debug!("no spectrum in this source carries any data; array schema left empty");
        }
        fields
    } else {
        log::trace!("{n} spectra detected, sampling arrays from all entries");
        let it = reader.iter();
        let fields = ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies)
            .sample_spectrum_array_types(it, prefer_peaks);
        reader.reset();
        fields
    }
}

/// Backstop (Option E) for the spectra-peaks facet: drop any `point`-struct child column that is
/// **100% null across the whole file** AND shares its `array_name` with another (populated) sibling.
///
/// The schema sampler can add an alternate-precision twin (e.g. an `intensity_f64` alongside the f32
/// `intensity`, both `array_name = "intensity array"`) that the fixed-precision peak write path never
/// fills. Such a null twin reusing a primary's `array_name` blanks the spectrum in readers that
/// resolve arrays by `array_name` without honoring `buffer_priority`.
///
/// This runs AFTER the peak parquet is finished, so it never changes the write-time schema (which the
/// point-layout write routing depends on) — it just rewrites the finished facet without the dead
/// column. Detection is metadata-only (row-group null counts); the rewrite happens ONLY when a twin
/// is actually present, so the common case pays nothing but a stats scan.
///
/// `props` MUST be the properties the facet was originally encoded with. Re-encoding with parquet's
/// defaults instead silently drops compression, byte-stream-split, delta packing and any file
/// encryption — a numpress-linear facet (which always carries an all-null `mz_chunk_values` twin, so
/// the rewrite always fires) came out UNCOMPRESSED on every column, ~15% larger than the same data
/// with `--no-numpress`. Column paths of the surviving children are unchanged by the prune, so the
/// per-column overrides in `props` still apply; the entries for the dropped column are simply never
/// looked up.
fn prune_all_null_dup_point_columns(
    mut peak_file: fs::File,
    props: &WriterProperties,
    max_row_group_bytes: usize,
) -> Result<fs::File, parquet::errors::ParquetError> {
    use arrow::array::{Array, ArrayRef, StructArray};
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use std::io::Seek;

    peak_file.rewind()?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(peak_file.try_clone()?)?;
    let arrow_schema = builder.schema().clone();
    let pq_meta = builder.metadata().clone();

    // The peak facet is a single top-level `point` struct; bail (leave untouched) on any other shape.
    let Some((point_idx, point_field)) = arrow_schema
        .fields()
        .iter()
        .enumerate()
        .find(|(_, f)| matches!(f.data_type(), DataType::Struct(_)))
        .map(|(i, f)| (i, f.clone()))
    else {
        peak_file.rewind()?;
        return Ok(peak_file);
    };
    let DataType::Struct(children) = point_field.data_type().clone() else { unreachable!() };
    // A chunk facet is out of scope: numpress-linear chunks carry an all-null `mz_chunk_values`
    // beside `mz_numpress_linear_bytes` BY DESIGN (same `array_name`, different buffer format),
    // and pruning it rewrote every numpress archive — ~1 GB re-encoded for nothing — and left the
    // array index pointing at a column that no longer existed.
    if point_field.name() != "point" {
        peak_file.rewind()?;
        return Ok(peak_file);
    }
    let n = children.len();
    let total_rows = pq_meta.file_metadata().num_rows();

    // Per-child null counts from row-group statistics (one struct => leaf columns align 1:1 with
    // children, in order). If any stat is missing or the shape is unexpected, skip pruning entirely.
    let mut null_counts = vec![0i64; n];
    let mut have_stats = total_rows > 0;
    'rg: for rg in pq_meta.row_groups() {
        if rg.num_columns() != n {
            have_stats = false;
            break;
        }
        for (i, col) in rg.columns().iter().enumerate() {
            match col.statistics().and_then(|s| s.null_count_opt()) {
                Some(nc) => null_counts[i] += nc as i64,
                None => {
                    have_stats = false;
                    break 'rg;
                }
            }
        }
    }

    let array_name = |f: &Field| f.metadata().get("array_name").cloned();
    let mut drop: Vec<usize> = Vec::new();
    if have_stats {
        for (i, ch) in children.iter().enumerate() {
            if null_counts[i] != total_rows {
                continue; // not all-null
            }
            let Some(an) = array_name(ch) else { continue };
            // keep it unless a DIFFERENT, populated sibling already owns this array_name
            let shadowed = children.iter().enumerate().any(|(j, o)| {
                j != i && null_counts[j] != total_rows && array_name(o).as_deref() == Some(an.as_str())
            });
            if shadowed {
                drop.push(i);
            }
        }
    }
    if drop.is_empty() {
        peak_file.rewind()?;
        return Ok(peak_file);
    }
    log::debug!(
        "spectra_peaks: pruning {} all-null duplicate column(s): {:?}",
        drop.len(),
        drop.iter().map(|&i| children[i].name()).collect::<Vec<_>>()
    );

    // Rewrite the facet with the surviving children only.
    let kept: Vec<usize> = (0..n).filter(|i| !drop.contains(i)).collect();
    let kept_fields: Fields = kept.iter().map(|&i| children[i].clone()).collect();
    let mut out_fields: Vec<_> = arrow_schema.fields().iter().cloned().collect();
    out_fields[point_idx] = Arc::new(
        Field::new(point_field.name(), DataType::Struct(kept_fields.clone()), point_field.is_nullable())
            .with_metadata(point_field.metadata().clone()),
    );
    let out_schema = Arc::new(Schema::new_with_metadata(out_fields, arrow_schema.metadata().clone()));

    let out = tempfile::tempfile()?;
    let mut w = ArrowWriter::try_new_with_options(
        out.try_clone()?,
        out_schema.clone(),
        ArrowWriterOptions::new().with_properties(unbounded_rows(props.clone())),
    )?;
    let mut row_groups = RowGroupCutter::new(props.max_row_group_row_count(), max_row_group_bytes);
    let dropped: Vec<String> = drop.iter().map(|&i| format!("{}.{}", point_field.name(), children[i].name())).collect();
    if let Some(kvs) = pq_meta.file_metadata().key_value_metadata() {
        for kv in kvs {
            if kv.key == "ARROW:schema" {
                continue;
            }
            // The array index was written before the prune: drop the entries of the removed
            // columns or readers resolve a path that no longer exists.
            if kv.key == "spectrum_array_index" {
                if let Some(mut idx) = kv.value.as_deref().and_then(|v| serde_json::from_str::<crate::buffer_descriptors::SerializedArrayIndex>(v).ok()) {
                    idx.entries.retain(|e| !dropped.contains(&e.path));
                    w.append_key_value_metadata(KeyValue::new(kv.key.clone(), serde_json::to_string(&idx).ok()));
                    continue;
                }
            }
            w.append_key_value_metadata(kv.clone());
        }
    }
    for batch in builder.build()? {
        let batch = batch?;
        let point = batch
            .column(point_idx)
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("point column is a struct");
        let kept_arrays: Vec<ArrayRef> = kept.iter().map(|&i| point.column(i).clone()).collect();
        let new_point = StructArray::new(kept_fields.clone(), kept_arrays, point.nulls().cloned());
        let mut cols: Vec<ArrayRef> = batch.columns().to_vec();
        cols[point_idx] = Arc::new(new_point);
        let new_batch = arrow::record_batch::RecordBatch::try_new(out_schema.clone(), cols)
            .map_err(|e| parquet::errors::ParquetError::General(e.to_string()))?;
        // The facet's byte cap holds for the rewrite too (DELIBERATE DEVIATION, see `row_group`).
        write_row_groups(&mut w, &mut row_groups, new_batch, None)?;
    }
    w.close()?;

    let mut out = out;
    out.rewind()?;
    Ok(out)
}

/// Array type inference from inputs
impl MzPeakWriterBuilder {
    /// Check the kinds of arrays to expect from sampled spectra *without* updating any configurations.
    ///
    /// This is useful for planning how to extract certain higher order configuration states like grid
    /// encoding policies.
    pub fn check_spectrum_array_types<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
    >(
        &self,
        reader: &mut R,
    ) -> HashSet<ArrayType> {
        let fields =
            sample_array_types_from_spectrum_source(reader, &Default::default(), None, false, None);
        fields
            .into_iter()
            .flat_map(|f| BufferName::from_field(BufferContext::Spectrum, f))
            .map(|b| b.array_type)
            .collect()
    }

    /// Collect arrays fields from spectra in a [`RandomAccessSpectrumSource`] to prepare
    /// the data file schema.
    ///
    /// For sources with more than 50 spectra this examines five fixed control points
    /// (first, 100th, quarter, half, three-quarter). If every one of them is empty -- routine
    /// for ion-mobility data, which is mostly zero-length ramp slots -- it falls back to scanning
    /// forward for the first few spectra that actually carry data, because an empty array schema
    /// leaves a chunked buffer with only the default arrays (f64 m/z, f32 intensity) as chunk
    /// columns, and every other array of the real spectra spills to `auxiliary_arrays`. Smaller
    /// sources are read in full.
    ///
    /// # Arguments
    /// `reader`: The stream of spectra to read from
    pub fn sample_array_types_from_spectrum_source<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        reader: &mut R,
    ) -> Self {
        let fields = sample_array_types_from_spectrum_source(
            reader,
            &self.spectrum_overrides(),
            self.chunked_encoding.as_ref(),
            false,
            self.spectrum_arrays.grid_policies_ref(),
        );

        for f in fields {
            log::debug!("Adding field spectrum array field {f:?}");
            self = self.add_spectrum_field(f);
        }

        self
    }

    /// Like [`Self::sample_array_types_from_spectrum_source`] but driven by an explicit iterator of
    /// sample spectra, for vendor readers that are NOT a [`RandomAccessSpectrumSource`] (SciEX,
    /// Waters, Bruker TSF). Honors the configured chunking strategy so the derived data-facet schema
    /// matches the chunked record batches — without this, dense profile spectra chunk into
    /// `LargeList(Float32)` while a scalar-derived schema expects `Float32`, panicking the writer.
    pub fn sample_array_types_from_spectra<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        I: Iterator<Item = MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        spectra: I,
    ) -> Self {
        let fields = ArrayTypesSampler::new(&self.spectrum_overrides(), self.chunked_encoding.as_ref(), self.spectrum_arrays.grid_policies_ref())
            .sample_spectrum_array_types(spectra, false);
        for f in fields {
            self = self.add_spectrum_field(f);
        }
        self
    }


    pub fn register_spectrum_peak_type<T: ToMzPeakDataSeries>(mut self) -> Self {
        self.spectrum_peak_arrays = self.spectrum_peak_arrays.add_peak_type::<T>();
        self
    }

    /// Populate the PEAK facet schema from an iterator of sample spectra, chunk-awarely.
    ///
    /// The sibling `sample_array_types_for_peaks_from_spectrum_source` needs a
    /// `RandomAccessSpectrumSource`, which the vendor lanes do not have — they hand the writer
    /// spectra through a closure. Without this the peak facet schema stays empty, and a CHUNKED
    /// peak facet then panics in `add_arrays` ("expected Float32 but found LargeList(Float32)")
    /// because the buffer's declared schema is scalar while the chunked data is list-typed.
    pub fn sample_array_types_for_peaks_from_spectra<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        I: Iterator<Item = MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        spectra: I,
    ) -> Self {
        let fields = ArrayTypesSampler::new(&self.spectrum_overrides(), self.peaks_chunked_encoding.as_ref(), self.spectrum_peak_arrays.grid_policies_ref())
            .sample_spectrum_array_types(spectra, true);
        for f in fields {
            self.spectrum_peak_arrays = self.spectrum_peak_arrays.add_field(f);
        }
        self
    }

    pub fn sample_array_types_for_peaks_from_spectrum_source<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        reader: &mut R,
    ) -> Self {
        for f in sample_array_types_from_spectrum_source(
            reader,
            &self.spectrum_peak_overrides(),
            self.peaks_chunked_encoding.as_ref(),
            true,
            self.spectrum_peak_arrays.grid_policies_ref(),
        ) {
            log::debug!("Adding field spectrum peak field {f:?}");
            self.spectrum_peak_arrays = self.spectrum_peak_arrays.add_field(f);
        }
        self
    }

    /// Collect arrays fields from spectra in a [`StreamingSpectrumIterator`] to prepare
    /// the data file schema.
    ///
    /// This consumes only the next 10 spectra.
    ///
    /// # Arguments
    /// `reader`: The stream of spectra to read from
    pub fn sample_array_types_from_spectrum_stream<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        I: Iterator<Item = MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        reader: &mut StreamingSpectrumIterator<C, D, MultiLayerSpectrum<C, D>, I>,
    ) -> Self
    where
        MultiLayerSpectrum<C, D>: Clone,
    {
        let fields = sample_array_types_from_spectrum_stream(
            reader,
            &self.spectrum_overrides(),
            self.chunked_encoding.as_ref(),
            self.spectrum_arrays.grid_policies_ref(),
        );

        for f in fields {
            self = self.add_spectrum_field(f);
        }

        self
    }

    /// Collect arrays fields from an iterator of chromatograms to prepare the data file schema.
    ///
    /// This consumes the entire iterator.
    ///
    /// # Arguments
    /// `reader`: The stream of chromatograms to read from
    pub fn sample_array_types_from_chromatograms<I: Iterator<Item = Chromatogram>>(
        mut self,
        iter: I,
    ) -> Self {
        let fields = sample_array_types_from_chromatograms(
            iter,
            &self.chromatogram_overrides(),
            self.chromatogram_chunked_encoding.as_ref(),
        );
        for f in fields {
            self = self.add_chromatogram_field(f);
        }
        self
    }
}

/// Write an mzPeak archive to an uncompressed ZIP archive
pub struct MzPeakWriterType<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries = CentroidPeak,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries = DeconvolutedPeak,
> {
    archive_writer: Option<ArrowWriter<SHA512HashingStream<ZipArchiveWriter<W>>>>,
    spectrum_data_buffers: ArrayBufferWriterVariants,
    /// Where `spectra_data`'s row groups end (row cap or byte cap). DELIBERATE DEVIATION, see
    /// `row_group`.
    spectrum_data_row_groups: RowGroupCutter,
    spectrum_peaks_writer: Option<MiniPeakWriterType<fs::File>>,

    chromatogram_data_buffers: ArrayBufferWriterVariants,
    chromatogram_array_processing: HashMap<ArrayType, Box<str>>,
    wavelength_spectrum_data_buffers: Option<GenericDataArrayWriter>,

    spectrum_metadata_buffer: SpectrumBuilder,
    /// Temp-parquet spool for spectrum metadata. The metadata facet can't be written into the
    /// single-stream zip until finish, so for high-spectrum-count files its builder would otherwise
    /// hold every spectrum in RAM (~7 GB at 307k spectra). Lazily created once the builder is first
    /// drained on the buffer_size cadence; streamed back batch-by-batch into the metadata entry at
    /// finish. Small files (< buffer_size spectra) never spool and keep the single in-RAM batch path.
    chromatogram_metadata_buffer: ChromatogramBuilder,
    wavelength_spectrum_metadata_buffer: WavelengthSpectrumBuilder,

    use_chunked_encoding: Option<ChunkingStrategy>,
    use_chromatogram_chunked_encoding: Option<ChunkingStrategy>,

    buffer_size: usize,
    shuffle_mz: bool,
    compression: Compression,
    encryption_properties: HashMap<String, Arc<FileEncryptionProperties>>,

    #[allow(unused)]
    write_batch_config: WriteBatchConfig,
    mz_metadata: FileMetadataConfig,
    controlled_vocabularies: Vec<ControlledVocabularyEntry>,
    _t: PhantomData<(C, D)>,
    digest_summaries: Vec<DigestSummary>,
    /// CV prefixes of the footer JSON written so far (audit #3, see [`crate::cv_scope`]).
    cv_usage: crate::cv_scope::CvUsage,
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> AbstractMzPeakWriter for MzPeakWriterType<W, C, D>
{
    fn append_key_value_metadata(&mut self, key: String, value: Option<String>) {
        if let Some(json) = value.as_deref().filter(|v| key != "cv_list" && v.starts_with(['{', '['])) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(json) {
                self.cv_usage.json(&json, &format!("footer `{key}`"));
            }
        }
        self.archive_writer
            .as_mut()
            .unwrap()
            .append_key_value_metadata(KeyValue::new(key, value));
    }

    fn use_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.use_chunked_encoding.as_ref()
    }

    fn use_chromatogram_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.use_chromatogram_chunked_encoding.as_ref()
    }

    fn use_chunked_encoding_for_peaks(&self) -> Option<&ChunkingStrategy> {
        self.spectrum_peaks_writer
            .as_ref()
            .and_then(|v| v.buffers().chunking_strategy())
    }

    fn spectrum_entry_buffer_mut(&mut self) -> &mut SpectrumBuilder {
        &mut self.spectrum_metadata_buffer
    }

    fn spectrum_data_buffer_mut(&mut self) -> &mut ArrayBufferWriterVariants {
        &mut self.spectrum_data_buffers
    }

    fn check_data_buffer(&mut self) -> io::Result<()> {
        // Flush on the spectrum-count threshold, OR a buffered-point ceiling, OR the measured
        // byte size of the buffered arrays — whichever trips first. (A pure byte trigger is not
        // reliable alone: arrow's get_array_memory_size under-reports compressed/chunked buffers, so
        // the count/point thresholds remain the load-bearing bound.)
        if self.spectrum_counter() % (self.buffer_size as u64) == 0
            || self.spectrum_data_buffer_mut().len() >= 4_000_000
            || self.spectrum_data_buffer_mut().memory_size() >= *crate::writer::array_buffer::FLUSH_MEM_BYTES
        {
            self.flush_data_arrays()?;
        }
        Ok(())
    }

    fn spectrum_counter(&self) -> u64 {
        self.spectrum_metadata_buffer.index_counter()
    }

    fn spectrum_precursor_counter(&self) -> u64 {
        self.spectrum_metadata_buffer.precursor_index_counter()
    }

    fn spectrum_peak_writer(&mut self) -> Option<&mut MiniPeakWriterType<fs::File>> {
        self.spectrum_peaks_writer.as_mut()
    }

    fn chromatogram_counter(&self) -> u64 {
        self.chromatogram_metadata_buffer.index_counter()
    }

    fn chromatogram_entry_buffer_mut(&mut self) -> &mut ChromatogramBuilder {
        &mut self.chromatogram_metadata_buffer
    }

    fn chromatogram_data_buffer_mut(&mut self) -> &mut ArrayBufferWriterVariants {
        &mut self.chromatogram_data_buffers
    }

    fn wavelength_data_buffer_mut(&mut self) -> &mut GenericDataArrayWriter {
        if self.wavelength_spectrum_data_buffers.is_some() {
            return self.wavelength_spectrum_data_buffers.as_mut().unwrap();
        } else {
            let writer = self.make_wavelength_data_writer();
            self.wavelength_spectrum_data_buffers = Some(writer);
            self.wavelength_spectrum_data_buffers.as_mut().unwrap()
        }
    }

    fn wavelength_entry_buffer_mut(&mut self) -> &mut WavelengthSpectrumBuilder {
        &mut self.wavelength_spectrum_metadata_buffer
    }

    fn set_spectrum_peak_writer(&mut self, writer: MiniPeakWriterType<fs::File>) {
        self.spectrum_peaks_writer = Some(writer);
    }

    fn write_batch_config(&self) -> WriteBatchConfig {
        self.write_batch_config
    }

    fn compression(&self) -> Compression {
        self.compression
    }

    fn shuffle_mz(&self) -> bool {
        self.shuffle_mz
    }

    fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    fn encryption_properties(&self) -> &HashMap<String, Arc<FileEncryptionProperties>> {
        &self.encryption_properties
    }

    fn add_index_metadata(
        &mut self,
        key: &str,
        value: &impl serde::Serialize,
    ) -> Result<(), serde_json::Error> {
        if let Some(v) = self.archive_writer.as_mut() {
            v.inner_mut().get_mut().add_index_metadata(key, value)
        } else {
            Ok(())
        }
    }

    fn mz_metadata(&self) -> &FileMetadataConfig {
        &self.mz_metadata
    }

    fn controlled_vocabularies(&self) -> &[ControlledVocabularyEntry] {
        &self.controlled_vocabularies
    }

    fn controlled_vocabularies_mut(&mut self) -> &mut Vec<ControlledVocabularyEntry> {
        &mut self.controlled_vocabularies
    }
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> MSDataFileMetadata for MzPeakWriterType<W, C, D>
{
    mzdata::delegate_impl_metadata_trait!(mz_metadata);
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> MzPeakWriterType<W, C, D>
{
    pub fn builder() -> MzPeakWriterBuilder {
        MzPeakWriterBuilder::default()
    }

    pub fn new(
        writer: W,
        spectrum_buffers_builder: ArrayBuffersBuilder,
        chromatogram_buffers_builder: ArrayBuffersBuilder,
        buffer_size: usize,
        mask_zero_intensity_runs: bool,
        shuffle_mz: bool,
        use_chunked_encoding: Option<ChunkingStrategy>,
        use_chromatogram_chunked_encoding: Option<ChunkingStrategy>,
        compression: Compression,
        spectrum_peak_buffers_builder: ArrayBuffersBuilder,
        write_batch_config: WriteBatchConfig,
        spectrum_fields: SpectrumFieldVisitors,
        encryption_properties: HashMap<String, Arc<FileEncryptionProperties>>,
    ) -> Self {
        Self::try_new(
            writer,
            spectrum_buffers_builder,
            chromatogram_buffers_builder,
            buffer_size,
            mask_zero_intensity_runs,
            shuffle_mz,
            use_chunked_encoding,
            use_chromatogram_chunked_encoding,
            compression,
            spectrum_peak_buffers_builder,
            write_batch_config,
            spectrum_fields,
            encryption_properties,
        ).expect("opening mzPeak archive writer")
    }

    pub fn try_new(
        writer: W,
        spectrum_buffers_builder: ArrayBuffersBuilder,
        chromatogram_buffers_builder: ArrayBuffersBuilder,
        buffer_size: usize,
        mask_zero_intensity_runs: bool,
        shuffle_mz: bool,
        use_chunked_encoding: Option<ChunkingStrategy>,
        use_chromatogram_chunked_encoding: Option<ChunkingStrategy>,
        compression: Compression,
        spectrum_peak_buffers_builder: ArrayBuffersBuilder,
        write_batch_config: WriteBatchConfig,
        spectrum_fields: SpectrumFieldVisitors,
        encryption_properties: HashMap<String, Arc<FileEncryptionProperties>>,
    ) -> Result<Self, parquet::errors::ParquetError> {
        let mut spectrum_metadata_buffer = SpectrumBuilder::default();
        spectrum_metadata_buffer.add_visitors_from(spectrum_fields);

        let spectrum_buffers: ArrayBufferWriterVariants = if use_chunked_encoding.is_some() {
            spectrum_buffers_builder
                .build_chunked(
                    Arc::new(Schema::empty()),
                    BufferContext::Spectrum,
                    mask_zero_intensity_runs,
                )
                .into()
        } else {
            let spectrum_buffers = spectrum_buffers_builder.build(
                Arc::new(Schema::empty()),
                BufferContext::Spectrum,
                mask_zero_intensity_runs,
            );
            spectrum_buffers.into()
        };

        let chromatogram_buffers: ArrayBufferWriterVariants =
            if use_chromatogram_chunked_encoding.is_some() {
                chromatogram_buffers_builder
                    .build_chunked(
                        Arc::new(Schema::empty()),
                        BufferContext::Chromatogram,
                        false,
                    )
                    .into()
            } else {
                chromatogram_buffers_builder
                    .build(
                        Arc::new(Schema::empty()),
                        BufferContext::Chromatogram,
                        false,
                    )
                    .into()
            };

        let mut writer = ZipArchiveWriter::new(writer);
        writer.start_spectrum_data().map_err(io::Error::from)?;

        let spectrum_data_encryption_props = encryption_properties
            .get(&FileEntry::from(MzPeakArchiveType::SpectrumDataArrays).name)
            .cloned();

        let data_props = Self::spectrum_data_writer_props(
            &spectrum_buffers,
            spectrum_buffers.index_path(),
            shuffle_mz,
            use_chunked_encoding.as_ref(),
            compression,
            write_batch_config,
            spectrum_data_encryption_props,
        );

        let peak_buffer_file =
            tempfile::tempfile()?;
        let separate_peak_writer = Self::make_peaks_writer(
            peak_buffer_file,
            spectrum_buffers.prefix(),
            spectrum_peak_buffers_builder,
            write_batch_config,
            compression,
            spectrum_buffers.include_time(),
            shuffle_mz,
            buffer_size,
            &encryption_properties,
        )
        ?;
        let separate_peak_writer = Some(separate_peak_writer);
        let spectrum_data_row_groups = RowGroupCutter::new(
            data_props.max_row_group_row_count(),
            row_group_max_bytes(write_batch_config.row_group_bytes),
        );

        let mut this = Self {
            archive_writer: Some(
                ArrowWriter::try_new_with_options(
                    SHA512HashingStream::new(writer),
                    spectrum_buffers.schema().clone(),
                    ArrowWriterOptions::new().with_properties(unbounded_rows(data_props)),
                )?,
            ),
            spectrum_peaks_writer: separate_peak_writer,
            use_chunked_encoding,
            use_chromatogram_chunked_encoding,
            spectrum_metadata_buffer,
            spectrum_data_buffers: spectrum_buffers,
            spectrum_data_row_groups,
            chromatogram_data_buffers: chromatogram_buffers,
            chromatogram_array_processing: HashMap::new(),
            chromatogram_metadata_buffer: Default::default(),
            buffer_size,
            shuffle_mz,
            mz_metadata: Default::default(),
            compression,
            write_batch_config,
            wavelength_spectrum_data_buffers: None,
            wavelength_spectrum_metadata_buffer: Default::default(),
            _t: PhantomData,
            encryption_properties,
            controlled_vocabularies: vec![
                ControlledVocabulary::MS.into(),
                ControlledVocabulary::UO.into(),
            ],
            digest_summaries: Vec::new(),
            cv_usage: Default::default(),
        };
        this.add_spectrum_array_metadata();
        Ok(this)
    }

    implement_mz_metadata!();

    /// The run metadata as the index will hold it, serialized now: the converter reads which
    /// obsolete terms it rewrites ([`crate::param::take_obsolete_rewrites`]) before it declares
    /// the archive's transformations.
    pub fn wire_metadata_preview(&self) -> serde_json::Map<String, serde_json::Value> {
        crate::writer::base::wire_run_metadata(&self.mz_metadata, &[])
    }

    fn add_spectrum_array_metadata(&mut self) {
        let spectrum_array_index: ArrayIndex = self.spectrum_data_buffers.as_array_index();
        self.append_key_value_metadata(
            SPECTRUM_ARRAY_INDEX.into(),
            spectrum_array_index.to_json().into(),
        );
    }

    /// Processing references shared by every chromatogram using each indexed array column.
    pub fn set_chromatogram_array_processing(&mut self, references: HashMap<ArrayType, Box<str>>) {
        self.chromatogram_array_processing = references;
    }

    fn add_chromatogram_array_metadata(&mut self) {
        let chromatogram_array_index = self.chromatogram_data_buffers.as_array_index()
            .with_processing_references(&self.chromatogram_array_processing);
        self.append_key_value_metadata(
            CHROMATOGRAM_ARRAY_INDEX.into(),
            Some(chromatogram_array_index.to_json()),
        );
    }

    /// Write a `spectrum` to the MzPeak file
    ///
    /// Data may be buffered until the spectrum data file is ready to be written, but the spectrum data file
    /// is likely being actively written out as the the buffer grows.
    ///
    /// # See also
    /// [`AbstractMzPeakWriter::write_spectrum`]
    pub fn write_spectrum<
        A: ToMzPeakDataSeries + CentroidLike,
        B: ToMzPeakDataSeries + DeconvolutedCentroidLike,
        S: SpectrumLike<A, B> + 'static,
    >(
        &mut self,
        spectrum: &S,
    ) -> io::Result<()> {
        AbstractMzPeakWriter::write_spectrum(self, spectrum)
    }

    /// Write a `spectrum` whose peak-facet rows are supplied as `peak_arrays` — a profile spectrum
    /// can thereby carry a custom-schema centroid list (integer `tof_index` lattice) in
    /// `spectra_peaks` while its raw arrays go to `spectra_data`.
    ///
    /// # See also
    fn flush_data_arrays(&mut self) -> io::Result<()> {
        for batch in self.spectrum_data_buffers.drain() {
            if let Some(writer) = self.archive_writer.as_mut() {
                // Bound the in-progress row group by size for EVERY layout (not just chunked) so a
                // point/non-chunked file can't grow an unbounded row group in RAM: 16 MB of the
                // writer's compressed estimate, and (DELIBERATE DEVIATION, see `row_group`) the
                // uncompressed byte cap, which a well-compressing chunk facet reaches first — one
                // Shimadzu profile facet sat in a single 85 MiB group under the 16 MB alone.
                write_row_groups(
                    writer,
                    &mut self.spectrum_data_row_groups,
                    batch,
                    Some(16_000_000),
                )?;
            } else {
                panic!("Attempted to write spectrum data but writer does not exist");
            }
        }
        Ok(())
    }

    /// VENDORED PATCH (mzPeakConverter D15): what the writer has changed in the spectrum signal so
    /// far, over both spectrum facets: spectra the zero-run mask shortened, numpress chunks stored,
    /// and spectra its m/z re-sort backstop reordered. Read before `finish_parquet` consumes it.
    pub fn spectrum_signal_tally(&self) -> crate::writer::array_buffer::SignalTally {
        let mut tally = self.spectrum_data_buffers.tally();
        if let Some(peaks) = self.spectrum_peaks_writer.as_ref() {
            tally += peaks.buffers().tally();
        }
        tally
    }

    /// DELIBERATE DEVIATION (mzPeakConverter, fidelity declarations): [`Self::spectrum_signal_tally`]
    /// per facet, `[spectra_data, spectra_peaks]`. The converter decides its `delta-ulp` declaration
    /// facet by facet (a facet whose source m/z are 32-bit is exact). Read before `finish_parquet`.
    pub fn spectrum_signal_tally_by_facet(&self) -> [crate::writer::array_buffer::SignalTally; 2] {
        [
            self.spectrum_data_buffers.tally(),
            self.spectrum_peaks_writer.as_ref().map(|peaks| peaks.buffers().tally()).unwrap_or_default(),
        ]
    }

    /// DELIBERATE DEVIATION (mzPeakConverter, fidelity declarations): the Arrow schema of each
    /// spectrum facet as it is being written, `[spectra_data, spectra_peaks]`; `None` for a peak
    /// facet no spectrum has opened. A facet's column types are fixed here, from the spectra the
    /// builder sampled, and an array of another type is cast into its column: the converter reads
    /// the intensity column's type to say which casts changed a value, before `finish_parquet`.
    pub fn spectrum_facet_schemas(&self) -> [Option<arrow::datatypes::SchemaRef>; 2] {
        [
            Some(self.spectrum_data_buffers.schema().clone()),
            self.spectrum_peaks_writer.as_ref().map(|peaks| peaks.buffers().schema().clone()),
        ]
    }

    /// VENDORED PATCH (mzPeakConverter D15): what the writer has changed in the chromatogram signal
    /// so far: chromatograms its time re-sort backstop reordered. Read before `finish_parquet`.
    pub fn chromatogram_signal_tally(&self) -> crate::writer::array_buffer::SignalTally {
        self.chromatogram_data_buffers.tally()
    }

    /// VENDORED PATCH (mzPeakConverter D15): what the writer has changed in the wavelength-spectrum
    /// signal so far: spectra its wavelength re-sort backstop reordered. Zero when no wavelength
    /// spectrum was written. Read before `finish_parquet`.
    pub fn wavelength_signal_tally(&self) -> crate::writer::array_buffer::SignalTally {
        self.wavelength_spectrum_data_buffers
            .as_ref()
            .map(|w| w.buffers().tally())
            .unwrap_or_default()
    }

    /// Get the count of waiting spectrum data rows
    pub fn buffered_spectrum_data(&self) -> usize {
        self.spectrum_data_buffers.len()
    }

    fn write_struct_arrays(&mut self, arrays: Arc<dyn Array>) -> io::Result<()> {
        let batch = RecordBatch::from(arrays.as_struct());
        self.archive_writer.as_mut().unwrap().write(&batch)?;
        Ok(())
    }

    fn write_entity_metadata(&mut self, arrays: Arc<dyn Array>) -> io::Result<()> {
        let batch = RecordBatch::from(arrays.as_struct());
        let batch = if let Some(default) = self.run_description().and_then(|run| run.default_data_processing_id.as_deref()) {
            omit_default_entity_processing(&batch, default).map_err(io::Error::other)?.unwrap_or(batch)
        } else {
            batch
        };
        self.archive_writer.as_mut().unwrap().write(&batch)?;
        Ok(())
    }

    /// `row_groups`: the facet's row and byte caps (DELIBERATE DEVIATION, see `row_group`).
    fn flush_chromatogram_data_records(&mut self, row_groups: &mut RowGroupCutter) -> io::Result<()> {
        for batch in self.chromatogram_data_buffers.drain() {
            if let Some(writer) = self.archive_writer.as_mut() {
                write_row_groups(writer, row_groups, batch, None)?;
                // if writer.in_progress_size() > 16_000_000 && use_chunks {
                //     log::debug!(
                //         "Flushing row group buffer with approximately {} bytes",
                //         writer.in_progress_size()
                //     );
                //     writer.flush()?;
                // }
            } else {
                panic!("Attempted to write spectrum data but writer does not exist");
            }
        }
        Ok(())
    }

    fn wrap_writer(
        writer: ZipArchiveWriter<W>,
        metadata_fields: Arc<Schema>,
        encryption_props: Option<Arc<FileEncryptionProperties>>,
    ) -> io::Result<ArrowWriter<SHA512HashingStream<ZipArchiveWriter<W>>>> {
        Ok(ArrowWriter::try_new_with_options(
            SHA512HashingStream::new(writer),
            metadata_fields.clone(),
            ArrowWriterOptions::new().with_properties(Self::spectrum_metadata_writer_props(
                &metadata_fields,
                encryption_props,
            )),
        )?)
    }

    fn take_writer(
        &mut self,
    ) -> Result<Option<(DigestSummary, ZipArchiveWriter<W>)>, parquet::errors::ParquetError> {
        self.archive_writer
            .take()
            .map(|v| v.into_inner())
            .transpose()
            .map(|v| {
                v.and_then(|v| {
                    let checksum = v.digest();
                    let mut v = v.into_inner();
                    v.index_mut()
                        .last_entry_mut()
                        .map(|v| v.checksum = Some(checksum.digest.clone()));
                    Some((checksum, v))
                })
            })
    }

    fn finish_parquet_inner(
        &mut self,
    ) -> Result<ZipArchiveWriter<W>, parquet::errors::ParquetError> {
        if self.archive_writer.is_some() {
            self.flush_data_arrays()?;
            self.spectrum_metadata_buffer.selected_ion_mut().omit_unused_precursor_ordinal();
            self.state_native_id_format();
            // Before the first metadata table is written, so every footer copy of `cv_list` is the
            // index's.
            self.reconcile_cv_scope().map_err(parquet::errors::ParquetError::General)?;
            // Per-facet counts (mzPeakConverter issue #1): `spectrum_count` on a DATA facet is one
            // past the largest spectrum index with a row in THIS file (0 when it has none), and
            // `spectrum_data_point_count` the points in THIS file — never the run total (which stays
            // on `spectra_metadata`) and never the sum of both data facets. A centroid-only run
            // therefore declares 0 / 0 on its empty `spectra_data`, and a reader bounding by the
            // count still reaches the last profile spectrum of a mixed run.
            self.append_key_value_metadata(
                SPECTRUM_COUNT.into(),
                Some(self.spectrum_data_buffers.entry_count().to_string()),
            );
            self.append_key_value_metadata(
                SPECTRUM_DATA_POINT_COUNT.into(),
                Some(self.spectrum_data_buffers.point_count().to_string()),
            );

            let (mut checksum, mut writer) = self.take_writer()?.unwrap();
            self.digest_summaries.push(checksum);

            if let Some(peak_file_writer) = self.spectrum_peaks_writer.take() {
                let peak_props = peak_file_writer.properties().clone();
                let peak_file = peak_file_writer.finish()?;
                // Option E backstop: drop any all-null column that duplicates a populated sibling's
                // `array_name` (e.g. a spurious `intensity_f64` twin). No-op unless one is present.
                let mut peak_file = prune_all_null_dup_point_columns(
                    peak_file,
                    &peak_props,
                    row_group_max_bytes(self.write_batch_config.row_group_bytes),
                )?;
                log::trace!("Copying peaks file into zip archive");
                peak_file.rewind()?;
                writer.add_file_from_read(
                    &mut peak_file,
                    Some(&MzPeakArchiveType::SpectrumPeakDataArrays.tag_file_suffix()),
                    Some(MzPeakArchiveType::SpectrumPeakDataArrays.into()),
                )?;
            }

            // ----------------------------------------------
            {
                writer.start_spectrum_metadata().map_err(io::Error::from)?;
                let metadata_fields = self.spectrum_metadata_buffer.spectrum().schema();
                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();

                writer.current_entry_mut().unwrap().column_mapping = self
                    .spectrum_metadata_buffer
                    .spectrum_metadata_columns()
                    .into();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);
                let s = self.spectrum_metadata_buffer.finish_spectrum();
                self.write_entity_metadata(s)?;
                self.append_metadata();
                self.append_key_value_metadata(
                    SPECTRUM_COUNT.into(),
                    Some(self.spectrum_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------

            {
                writer
                    .start_for_entry(FileEntry::from(MzPeakArchiveType::SpectrumMetadataScans)).map_err(io::Error::from)?;
                writer.current_entry_mut().unwrap().column_mapping =
                    self.spectrum_metadata_buffer.scan_metadata_columns().into();

                let metadata_fields = self.spectrum_metadata_buffer.scan().schema();

                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();

                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.spectrum_metadata_buffer.finish_scan();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                // The secondaries carry no entity count (issue #1, decision D2): neither their rows
                // nor their parents is a count a reader can plan from.
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------
            {
                writer
                    .start_for_entry(FileEntry::from(
                        MzPeakArchiveType::SpectrumMetadataPrecursors,
                    )).map_err(io::Error::from)?;
                writer.current_entry_mut().unwrap().column_mapping = self
                    .spectrum_metadata_buffer
                    .precursor_metadata_columns()
                    .into();

                let metadata_fields = self.spectrum_metadata_buffer.precursor().schema();

                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.spectrum_metadata_buffer.finish_precursor();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                // The secondaries carry no entity count (issue #1, decision D2): neither their rows
                // nor their parents is a count a reader can plan from.
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------
            {
                writer
                    .start_for_entry(FileEntry::from(
                        MzPeakArchiveType::SpectrumMetadataSelectedIons,
                    )).map_err(io::Error::from)?;
                writer.current_entry_mut().unwrap().column_mapping = self
                    .spectrum_metadata_buffer
                    .selected_ion_metadata_columns()
                    .into();

                let metadata_fields = self.spectrum_metadata_buffer.selected_ion().schema();

                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.spectrum_metadata_buffer.finish_selected_ion();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                // The secondaries carry no entity count (issue #1, decision D2): neither their rows
                // nor their parents is a count a reader can plan from.
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // VENDORED PATCH (mzPeakConverter, Draft 6): the spectrum SRM/MRM products (Q3
            // windows), only when a spectrum has one — the spec: "usually empty or absent".
            if self.spectrum_metadata_buffer.product().len() > 0 {
                let mut entry = FileEntry::from(MzPeakArchiveType::SpectrumMetadataProducts);
                entry.column_mapping = self.spectrum_metadata_buffer.product_metadata_columns().into();
                let encryption_props = self.encryption_properties.get(&entry.name).cloned();
                writer.start_for_entry(entry).map_err(io::Error::from)?;
                let metadata_fields = self.spectrum_metadata_buffer.product().schema();
                self.archive_writer = Some(Self::wrap_writer(writer, metadata_fields, encryption_props)?);
                let s = self.spectrum_metadata_buffer.finish_product();
                self.write_struct_arrays(s)?;
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------

            if !self.wavelength_spectrum_metadata_buffer.is_empty() {
                // ----------------------------------------------

                let mut entry = FileEntry::from(MzPeakArchiveType::WavelengthSpectrumMetadata);
                entry.column_mapping = self
                    .wavelength_spectrum_metadata_buffer
                    .spectrum_metadata_columns()
                    .into();

                let encryption_props = self.encryption_properties.get(entry.name.as_str()).cloned();

                writer
                    .start_for_entry(entry)
                    .map_err(|e| io::Error::other(e))?;
                let metadata_fields = self.wavelength_spectrum_metadata_buffer.spectrum().schema();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                // Captured BEFORE `finish_spectrum()` drains the builder, after which `len()` is 0.
                let n_wavelength_spectra = self.wavelength_spectrum_metadata_buffer.index_counter();
                self.append_key_value_metadata(
                    WAVELENGTH_SPECTRUM_DATA_POINT_COUNT.into(),
                    Some(
                        self.wavelength_spectrum_data_buffers
                            .as_ref()
                            .unwrap()
                            .point_count()
                            .to_string(),
                    ),
                );

                self.append_key_value_metadata(
                    WAVELENGTH_SPECTRUM_COUNT.into(),
                    Some(n_wavelength_spectra.to_string()),
                );

                self.append_metadata();

                let arrays = self.wavelength_spectrum_metadata_buffer.finish_spectrum();
                self.write_entity_metadata(arrays)?;
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let mut entry = FileEntry::from(MzPeakArchiveType::WavelengthSpectrumMetadataScans);
                entry.column_mapping = self
                    .wavelength_spectrum_metadata_buffer
                    .scan_metadata_columns()
                    .into();

                let encryption_props = self.encryption_properties.get(entry.name.as_str()).cloned();

                writer
                    .start_for_entry(entry)
                    .map_err(|e| io::Error::other(e))?;
                let metadata_fields = self.wavelength_spectrum_metadata_buffer.scan().schema();
                self.archive_writer = Some(ArrowWriter::try_new_with_options(
                    SHA512HashingStream::new(writer),
                    metadata_fields.clone(),
                    ArrowWriterOptions::new().with_properties(
                        Self::spectrum_metadata_writer_props(&metadata_fields, encryption_props),
                    ),
                )?);

                self.append_metadata();

                let arrays = self.wavelength_spectrum_metadata_buffer.finish_scan();
                self.write_struct_arrays(arrays)?;
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let entry = FileEntry::new(
                    WAVELENGTH_SPECTRUM_DATA_ARRAYS_NAME.into(),
                    EntityType::WavelengthSpectrum,
                    DataKind::DataArray,
                );
                writer
                    .start_for_entry(entry)
                    .map_err(|e| io::Error::other(e))?;

                let schema_props =
                    if let Some(buffers) = self.wavelength_spectrum_data_buffers.as_ref() {
                        let encryption_props = self
                            .encryption_properties
                            .get(
                                FileEntry::from(MzPeakArchiveType::WavelengthSpectrumDataArrays)
                                    .name
                                    .as_str(),
                            )
                            .cloned();
                        let schema = buffers.schema().clone();
                        let props = Self::generic_data_writer_props(
                            buffers.buffers(),
                            BufferContext::WavelengthSpectrum
                                .index_field()
                                .name()
                                .to_string(),
                            buffers.use_chunked_encoding(),
                            self.compression,
                            &["wavelength"],
                            encryption_props,
                        );
                        Some((schema, props))
                    } else {
                        None
                    };
                if let Some((schema, props)) = schema_props {
                    let mut row_groups = RowGroupCutter::new(
                        props.max_row_group_row_count(),
                        row_group_max_bytes(self.write_batch_config.row_group_bytes),
                    );
                    self.archive_writer = Some(ArrowWriter::try_new_with_options(
                        SHA512HashingStream::new(writer),
                        schema,
                        ArrowWriterOptions::new().with_properties(unbounded_rows(props)),
                    )?);
                    // Same per-facet definition as `spectra_data` / `chromatograms_data`.
                    self.append_key_value_metadata(
                        WAVELENGTH_SPECTRUM_COUNT.into(),
                        Some(
                            self.wavelength_spectrum_data_buffers
                                .as_ref()
                                .unwrap()
                                .entry_count()
                                .to_string(),
                        ),
                    );
                    self.append_key_value_metadata(
                        WAVELENGTH_SPECTRUM_DATA_POINT_COUNT.into(),
                        Some(
                            self.wavelength_spectrum_data_buffers
                                .as_ref()
                                .unwrap()
                                .point_count()
                                .to_string(),
                        ),
                    );
                    self.append_key_value_metadata(
                        WAVELENGTH_SPECTRUM_ARRAY_INDEX.into(),
                        Some(
                            self.wavelength_spectrum_data_buffers
                                .as_ref()
                                .unwrap()
                                .as_array_index()
                                .to_json(),
                        ),
                    );

                    let buffers = self.wavelength_spectrum_data_buffers.as_mut().unwrap();
                    buffers.drain_into(self.archive_writer.as_mut().unwrap(), &mut row_groups)?;

                    (checksum, writer) = self.take_writer()?.unwrap();
                    self.digest_summaries.push(checksum);
                }
            }

            // VENDORED PATCH (mzPeakConverter): a run without a chromatogram gets no chromatogram
            // facets at all (owner decision 2026-12-04; 0.19.0-0.19.4 wrote them present and empty,
            // which the HUPO Python reader cannot open, and through 0.18.x a placeholder row). The
            // spec makes them optional; the run metadata goes to the index either way.
            if self.chromatogram_counter() == 0 {
                for (key, value) in base::wire_run_metadata(&self.mz_metadata, &self.controlled_vocabularies) {
                    writer.add_index_metadata(&key, &value).map_err(io::Error::from)?;
                }
                writer.add_index_metadata(crate::constants::VERSION_KEY, &crate::constants::MZPEAK_VERSION).map_err(io::Error::from)?;
                writer.flush()?;
            } else {
                // ----------------------------------------------

                writer.start_chromatogram_metadata().map_err(io::Error::from)?;
                let metadata_fields = self.chromatogram_metadata_buffer.chromatogram().schema();
                writer.current_entry_mut().unwrap().column_mapping = self
                    .chromatogram_metadata_buffer
                    .chromatogram_metadata_columns()
                    .into();
                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name).cloned());

                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.chromatogram_metadata_buffer.finish_chromatogram();
                self.write_entity_metadata(s)?;

                self.append_key_value_metadata(
                    CHROMATOGRAM_COUNT.into(),
                    Some(self.chromatogram_counter().to_string()),
                );
                self.append_key_value_metadata(
                    CHROMATOGRAM_DATA_POINT_COUNT.into(),
                    Some(self.chromatogram_data_buffers.point_count().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let mut entry = FileEntry::from(MzPeakArchiveType::ChromatogramMetadataPrecursors);
                entry.column_mapping = self
                    .chromatogram_metadata_buffer
                    .precursor_metadata_columns()
                    .into();
                let encryption_props = self.encryption_properties.get(&entry.name).cloned();

                writer.start_for_entry(entry).map_err(io::Error::from)?;

                let metadata_fields = self.chromatogram_metadata_buffer.precursor().schema();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);
                let s = self.chromatogram_metadata_buffer.finish_precursor();
                self.write_struct_arrays(s)?;

                // The secondaries carry no entity count (issue #1, decision D2): neither their rows
                // nor their parents is a count a reader can plan from.
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let mut entry =
                    FileEntry::from(MzPeakArchiveType::ChromatogramMetadataSelectedIons);
                entry.column_mapping = self
                    .chromatogram_metadata_buffer
                    .selected_ion_metadata_columns()
                    .into();
                let encryption_props = self.encryption_properties.get(&entry.name).cloned();

                writer.start_for_entry(entry).map_err(io::Error::from)?;

                let metadata_fields = self.chromatogram_metadata_buffer.selected_ion().schema();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.chromatogram_metadata_buffer.finish_selected_ion();
                self.write_struct_arrays(s)?;

                // The secondaries carry no entity count (issue #1, decision D2): neither their rows
                // nor their parents is a count a reader can plan from.
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // VENDORED PATCH (mzPeakConverter, Draft 6): the SRM/MRM products (Q3 windows),
                // written only when a chromatogram has one — the spec: "usually empty or absent".
                if self.chromatogram_metadata_buffer.product().len() > 0 {
                    let mut entry = FileEntry::from(MzPeakArchiveType::ChromatogramMetadataProducts);
                    entry.column_mapping = self
                        .chromatogram_metadata_buffer
                        .product_metadata_columns()
                        .into();
                    let encryption_props = self.encryption_properties.get(&entry.name).cloned();
                    writer.start_for_entry(entry).map_err(io::Error::from)?;
                    let metadata_fields = self.chromatogram_metadata_buffer.product().schema();
                    self.archive_writer = Some(Self::wrap_writer(
                        writer,
                        metadata_fields,
                        encryption_props,
                    )?);
                    let s = self.chromatogram_metadata_buffer.finish_product();
                    self.write_struct_arrays(s)?;
                    (checksum, writer) = self.take_writer()?.unwrap();
                    self.digest_summaries.push(checksum);
                }

                // ----------------------------------------------

                writer.start_chromatogram_data().map_err(io::Error::from)?;
                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name).cloned());

                let props = Self::chromatogram_data_writer_props(
                    &self.chromatogram_data_buffers,
                    BufferContext::Chromatogram.index_field().name().to_string(),
                    None,
                    self.compression,
                    encryption_props,
                );
                let mut row_groups = RowGroupCutter::new(
                    props.max_row_group_row_count(),
                    row_group_max_bytes(self.write_batch_config.row_group_bytes),
                );
                self.archive_writer = Some(ArrowWriter::try_new_with_options(
                    SHA512HashingStream::new(writer),
                    self.chromatogram_data_buffers.schema().clone(),
                    ArrowWriterOptions::new().with_properties(unbounded_rows(props)),
                )?);
                self.flush_chromatogram_data_records(&mut row_groups)?;
                self.add_chromatogram_array_metadata();
                // Per-facet, like `spectra_data`: chromatograms with rows in this file.
                self.append_key_value_metadata(
                    CHROMATOGRAM_COUNT.into(),
                    Some(self.chromatogram_data_buffers.entry_count().to_string()),
                );
                self.append_key_value_metadata(
                    CHROMATOGRAM_DATA_POINT_COUNT.into(),
                    Some(self.chromatogram_data_buffers.point_count().to_string()),
                );
                self.append_metadata();
                self.copy_metadata_to_index().map_err(std::io::Error::from)?;
                (checksum, writer) = self.take_writer()?.unwrap();
                writer.flush()?;
                self.digest_summaries.push(checksum);
            }

            writer.note_cv_usage(std::mem::take(&mut self.cv_usage));
            Ok(writer)
        } else {
            Err(parquet::errors::ParquetError::EOF(
                "Already closed file".into(),
            ))
        }
    }

    /// DELIBERATE DEVIATION (mzPeakConverter, Draft 6 audit #3): complete `cv_list` for every CV
    /// prefix the archive's tables, array indices and run metadata use, or refuse
    /// ([`crate::cv_scope::reconcile`]). The tables are read in memory, before they are written:
    /// a non-draining copy of each metadata builder, scanned for its CURIE leaves only.
    /// DELIBERATE DEVIATION (Draft 6 spectra.md:96-99, mzPeakConverter #4): the default source
    /// file states the nativeID format of the spectrum ids when the input stated none and every id
    /// follows one format ([`crate::param::native_id_format`]).
    fn state_native_id_format(&mut self) {
        use mzdata::meta::NativeSpectrumIdentifierFormatTerm as IdFormat;
        let Some(default) = self.mz_metadata.run_description().and_then(|r| r.default_source_file_id.clone()) else {
            return;
        };
        let states = |sf: &mzdata::meta::SourceFile| {
            sf.id_format.is_some()
                || sf.params().iter().any(|p| {
                    p.curie().is_some_and(|c| {
                        c.controlled_vocabulary == mzdata::params::ControlledVocabulary::MS
                            && IdFormat::from_accession(c.accession).is_some()
                    })
                })
        };
        if !self.mz_metadata.file_description().source_files.iter().any(|sf| sf.id == default && !states(sf)) {
            return;
        }
        let Some((accession, name)) = crate::param::native_id_format(self.spectrum_metadata_buffer.spectrum_ids()) else {
            return;
        };
        if let Some(sf) = self.mz_metadata.file_description_mut().source_files.iter_mut().find(|sf| sf.id == default) {
            sf.id_format = Some(mzdata::Param::builder().name(name).curie(mzdata::params::CURIE::new(mzdata::params::ControlledVocabulary::MS, accession)).build());
        }
    }

    fn reconcile_cv_scope(&mut self) -> Result<(), String> {
        use crate::cv_scope::term_marker_leaves;
        let mut usage = std::mem::take(&mut self.cv_usage);
        let marked = |columns: Vec<crate::param::MetadataColumn>| {
            term_marker_leaves(&serde_json::to_value(columns).unwrap_or_default())
        };
        let name = |t: MzPeakArchiveType| t.tag_file_suffix().to_string();
        let s = &self.spectrum_metadata_buffer;
        let c = &self.chromatogram_metadata_buffer;
        let w = &self.wavelength_spectrum_metadata_buffer;
        let mut record = |kind, table: arrow::array::ArrayRef, columns| {
            usage.array(table.as_ref(), "", &name(kind), &marked(columns), false);
        };
        record(MzPeakArchiveType::SpectrumMetadata, s.spectrum().finish_cloned(), s.spectrum_metadata_columns());
        record(MzPeakArchiveType::SpectrumMetadataScans, s.scan().finish_cloned(), s.scan_metadata_columns());
        record(MzPeakArchiveType::SpectrumMetadataPrecursors, s.precursor().finish_cloned(), s.precursor_metadata_columns());
        record(MzPeakArchiveType::SpectrumMetadataSelectedIons, s.selected_ion().finish_cloned(), s.selected_ion_metadata_columns());
        record(MzPeakArchiveType::SpectrumMetadataProducts, s.product().finish_cloned(), s.product_metadata_columns());
        record(MzPeakArchiveType::ChromatogramMetadata, c.chromatogram().finish_cloned(), c.chromatogram_metadata_columns());
        record(MzPeakArchiveType::ChromatogramMetadataPrecursors, c.precursor().finish_cloned(), c.precursor_metadata_columns());
        record(MzPeakArchiveType::ChromatogramMetadataSelectedIons, c.selected_ion().finish_cloned(), c.selected_ion_metadata_columns());
        record(MzPeakArchiveType::ChromatogramMetadataProducts, c.product().finish_cloned(), c.product_metadata_columns());
        record(MzPeakArchiveType::WavelengthSpectrumMetadata, w.spectrum().finish_cloned(), w.spectrum_metadata_columns());
        record(MzPeakArchiveType::WavelengthSpectrumMetadataScans, w.scan().finish_cloned(), w.scan_metadata_columns());
        let indices = [
            ("spectra_data array index", Some(self.spectrum_data_buffers.as_array_index().to_json())),
            ("spectra_peaks array index", self.spectrum_peaks_writer.as_ref().map(|p| p.buffers().as_array_index().to_json())),
            ("chromatograms_data array index", Some(self.chromatogram_data_buffers.as_array_index().to_json())),
            ("wavelength_spectra_data array index", self.wavelength_spectrum_data_buffers.as_ref().map(|b| b.as_array_index().to_json())),
        ];
        for (at, json) in indices {
            if let Some(json) = json.and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok()) {
                usage.json(&json, at);
            }
        }
        for (key, value) in base::wire_run_metadata(&self.mz_metadata, &self.controlled_vocabularies) {
            if key != crate::constants::CV_LIST_KEY {
                usage.json(&value, &format!("metadata `{key}`"));
            }
        }
        let mut cvs: Vec<serde_json::Value> = self.controlled_vocabularies.iter().map(|cv| serde_json::json!(cv)).collect();
        crate::cv_scope::reconcile(&mut cvs, &usage)?;
        self.controlled_vocabularies = serde_json::from_value(cvs.into()).map_err(|e| e.to_string())?;
        self.cv_usage = usage;
        Ok(())
    }

    /// Finish writing Parquet files and metadata to the ZIP archive, flush the buffer,
    /// and return the ZIP archive writer.
    ///
    /// Use this method when you want to add additional files to the ZIP archive after
    /// the Parquet entries are finished.
    ///
    /// # Note
    /// Call [`ZipArchiveWriter::finish`] to write the central directory and observe I/O errors.
    pub fn finish_parquet(mut self) -> Result<ZipArchiveWriter<W>, parquet::errors::ParquetError> {
        self.finish_parquet_inner()
    }

    /// Finish writing the mzPeak archive, writing out the Parquet files, file index,
    /// and finalizes the ZIP archive.
    pub fn finish(&mut self) -> Result<(), parquet::errors::ParquetError> {
        if self.archive_writer.is_some() {
            let writer = self.finish_parquet_inner()?;
            writer.finish().map_err(std::io::Error::from)?;
            Ok(())
        } else {
            Err(parquet::errors::ParquetError::EOF(
                "Already closed file".into(),
            ))
        }
    }
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> Drop for MzPeakWriterType<W, C, D>
{
    fn drop(&mut self) {
        if std::thread::panicking() { return; }
        if let Err(e) = self.finish() {
            log::trace!("While dropping MzPeakWriterType: {e}")
        }
    }
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> SpectrumWriter<C, D> for MzPeakWriterType<W, C, D>
{
    fn write<S: SpectrumLike<C, D> + 'static>(&mut self, spectrum: &S) -> io::Result<usize> {
        self.write_spectrum(spectrum).map(|_| 1)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(w) = self.archive_writer.as_mut() {
            w.flush()?;
        }
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        self.finish()?;
        Ok(())
    }
}

pub type MzPeakWriter<W> = MzPeakWriterType<W, CentroidPeak, DeconvolutedPeak>;

#[cfg(test)]
mod test {
    use arrow::datatypes::{DataType, UInt64Type};
    use mzdata::{
        params::Unit,
        spectrum::{ArrayType, BinaryDataArrayType},
    };

    use crate::{
        BufferName, MzPeakReader, archive::FileEntry, buffer_descriptors::BufferPriority,
        peak_series::BufferFormat, reader::MzPeakSpectrumFacet,
    };

    use super::*;
    use std::io;

    #[test_log::test]
    fn test_array_sampling_with_transforms() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;

        let override_table_with_slof =
            ArrayConversionHelper::new(false, true, false, false, true, false)
                .create_type_overrides(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }));

        let fields = sample_array_types_from_spectrum_source(
            &mut reader,
            &override_table_with_slof,
            Some(&ChunkingStrategy::Delta { chunk_size: 50.0 }),
            false,
            None,
        );

        let mut i = 0;
        for f in fields.iter().cloned() {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if name.array_type == ArrayType::IntensityArray {
                    assert_eq!(
                        name.transform,
                        Some(crate::buffer_descriptors::BufferTransform::NumpressSLOF)
                    );
                    i += 1;
                }
            }
        }
        assert!(i > 0, "No intensity arrays found");

        Ok(())
    }

    #[test_log::test]
    fn test_array_type_sampling() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let overrides1 = BufferOverrideTable::default();
        let array_types =
            sample_array_types_from_spectrum_source(&mut reader, &overrides1, None, false, None);

        assert_eq!(array_types.len(), 3);
        let mz_buffer = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float64,
        )
        .with_unit(Unit::MZ);
        let intensity_buffer = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
        )
        .with_unit(Unit::DetectorCounts);
        for f in array_types {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if mz_buffer == name {
                } else if intensity_buffer == name {
                } else {
                    panic!("Unexpected {name:?}");
                }
            }
        }

        let array_types = sample_array_types_from_spectrum_source(
            &mut reader,
            &overrides1,
            Some(ChunkingStrategy::Delta { chunk_size: 50.0 }).as_ref(),
            false,
            None,
        );

        assert_eq!(array_types.len(), 6);
        for f in array_types {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if mz_buffer
                    .clone()
                    .with_format(BufferFormat::ChunkBoundsStart)
                    == name
                {
                } else if mz_buffer.clone().with_format(BufferFormat::ChunkBoundsEnd) == name {
                } else if mz_buffer.clone().with_format(BufferFormat::Chunk) == name {
                } else if mz_buffer.clone().with_format(BufferFormat::ChunkEncoding) == name {
                } else if intensity_buffer
                    .clone()
                    .with_format(BufferFormat::ChunkSecondary)
                    == name
                {
                } else {
                    panic!("Unexpected {name:?}");
                }
            }
        }

        let mut it = StreamingSpectrumIterator::new(reader.iter());

        let array_types = sample_array_types_from_spectrum_stream(&mut it, &overrides1, None, None);
        assert_eq!(array_types.len(), 3);
        for f in array_types {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if mz_buffer == name {
                } else if intensity_buffer == name {
                } else {
                    panic!("Unexpected {name:?}");
                }
            }
        }

        let mut builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();
        builder = builder.sample_array_types_from_spectrum_stream(&mut it);
        if let DataType::Struct(fields) = builder.spectrum_arrays.dtype() {
            assert_eq!(fields.len(), 3);
        }
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_array_building() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();
        builder = builder
            .register_spectrum_peak_type::<CentroidPeak>()
            .sample_array_types_from_spectrum_source(&mut reader)
            // Don't collect ANY chromatogram array types, forcing them into the auxiliary arrays
            // .sample_array_types_from_chromatograms(reader.iter_chromatograms())
            .include_time_with_spectrum_data(true)
            .null_zeros(true)
            .shuffle_mz(true)
            .write_batch_size(Some(5))
            .dictionary_page_size(Some(2usize.pow(16)))
            .row_group_size(Some(2usize.pow(16)))
            .page_size(Some(2usize.pow(16)))
            .add_spectrum_activation_field(
                CustomBuilderFromParameter::from_spec(
                    mzdata::curie!(MS:1000045),
                    "collision energy",
                    DataType::Float64,
                )
                .with_unit_fixed(Unit::Electronvolt.to_curie()),
            );

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));
        writer.write_all_owned(reader.iter())?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }

        let mut zip_writer = writer.finish_parquet()?;

        // Write directly into a member file, but this circumvents the automatic checksum calculation
        zip_writer.start_other(&"example.config")?;
        zip_writer.write_all(b"<config><foo>some XML gobbledygook</foo></config>")?;

        // Create a new entry and add it directly from another `Read` implementer, which *does*
        // automatically checksum
        let job_entry = FileEntry::new(
            "job.sig".into(),
            crate::archive::EntityType::Other("other".into()),
            crate::archive::DataKind::Proprietary,
        );

        zip_writer.add_file_from_read(
            &mut b"some binary sludge".as_slice(),
            None::<&String>,
            Some(job_entry),
        )?;

        zip_writer.finish()?;

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        assert_eq!(reader.len(), new_reader.len());
        assert!(
            new_reader
                .metadata
                .spectra
                .auxiliary_array_counts
                .iter()
                .all(|z| *z == 0)
        );
        assert_eq!(new_reader.list_all_files_in_archive().len(), 13);
        let mut buf = Vec::new();
        new_reader
            .open_stream("example.config")?
            .read_to_end(&mut buf)?;
        assert_eq!(buf, b"<config><foo>some XML gobbledygook</foo></config>");
        reader.reset();
        new_reader.reset();

        for s in new_reader.metadata.spectrum_array_indices().iter() {
            if matches!(s.array_type, ArrayType::MZArray) {
                assert_eq!(s.sorting_rank, Some(1))
            }
        }

        for (a, b) in reader.iter().zip(new_reader.iter()) {
            assert_eq!(a.id(), b.id());
        }

        let chrom = new_reader.get_chromatogram(0).unwrap();
        for (name, arr) in chrom.arrays.iter() {
            assert_eq!(
                arr.data_len(),
                Ok(48),
                "{name:?} was not decoded properly or it did not have 48 points"
            );
        }

        let (state, failed) = new_reader.check_archive_integrity()?;
        assert!(
            state == None,
            "Overall validation status failed: {failed:?}. A file should be missing a checksum"
        );
        assert_eq!(
            failed.len(),
            1,
            "Failed file list is not empty: {failed:?}. Only one file should have failed because of missing checksum"
        );
        let (failed_entry, chk) = &failed[0];
        assert!(chk.is_some());
        assert!(failed_entry.checksum.is_none());
        assert_eq!(failed_entry.name, "example.config");
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_wavelengths() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
        let mut reader = mzdata::MZReader::open_path(
            "test/data/TOFsulfasMS4GHzDualMode+DADSpectra+UVSignal272-NoProfile.mzML",
        )?;
        let builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));
        writer.write_all_owned(reader.iter())?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }

        writer.finish()?;
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        let wl_meta_entry = new_reader.file_index().iter().find(|entry| {
            entry.entity_type == EntityType::WavelengthSpectrum
                && entry.data_kind == DataKind::Metadata
        });
        assert!(wl_meta_entry.is_some());
        let wl_meta_entry = wl_meta_entry.unwrap();
        let batches = new_reader.open_parquet(&wl_meta_entry.name)?.build()?;
        for batch in batches {
            let spectra = batch.unwrap();
            let indices = spectra.column(0).as_primitive::<UInt64Type>();
            assert_eq!(indices.len(), 520);
            assert_eq!(arrow::compute::min(indices).unwrap(), 0);
            assert_eq!(arrow::compute::max(indices).unwrap(), 519);
        }

        let facet = new_reader.wavelength_facet(1).unwrap();
        let entry = facet
            .metadata()
            .array_indices
            .get(&ArrayType::WavelengthArray)
            .unwrap();
        assert_eq!(entry.sorting_rank, Some(1));

        let n = new_reader.len_wavelength_spectra();
        assert_eq!(n, 520);
        for spec in new_reader.iter_wavelength_spectra()? {
            let arrays = spec.raw_arrays().unwrap();
            assert!(arrays.has_array(&ArrayType::WavelengthArray));
        }
        let (state, failed) = new_reader.check_archive_integrity()?;
        assert!(
            state.unwrap(),
            "Overall validation status failed: {failed:?}"
        );
        assert!(
            failed.is_empty(),
            "Failed file list is not empty: {failed:?}"
        );
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_array_building_chunked() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));

        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();
        builder = builder
            .chunked_encoding(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))
            .chromatogram_chunked_encoding(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))
            .sample_array_types_from_spectrum_source(&mut reader)
            .sample_array_types_from_chromatograms(reader.iter_chromatograms())
            .sample_array_types_for_peaks_from_spectrum_source(&mut reader)
            .null_zeros(true)
            .shuffle_mz(true);

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));
        writer.write_all_owned(reader.iter().map(|mut s| {
            if matches!(s.signal_continuity(), SignalContinuity::Profile)
                && s.ms_level() == 1
                && s.index() < 10
            {
                s.pick_peaks(3.0).unwrap();
            }
            s
        }))?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }
        writer.finish()?;
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        assert_eq!(reader.len(), new_reader.len());
        assert!(new_reader.metadata.peak_array_indices().is_some());
        let ranked: Vec<_> = new_reader.metadata.spectrum_array_indices().iter()
            .filter(|array| array.sorting_rank == Some(1))
            .collect();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].array_type, ArrayType::MZArray);
        assert_eq!(ranked[0].buffer_format, BufferFormat::Chunk);
        reader.reset();
        new_reader.reset();
        for (a, b) in reader.iter().zip(new_reader.iter()) {
            assert_eq!(a.id(), b.id());
        }
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_array_building_numpress() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));

        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut builder = MzPeakWriter::<fs::File>::builder();

        let spectrum_overrides = ArrayConversionHelper::new(false, true, false, true, true, false)
            .create_type_overrides(Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }));

        for (k, v) in spectrum_overrides.iter() {
            builder = builder
                .add_spectrum_array_mapping(k.clone(), v.clone())
                .add_spectrum_peak_array_mapping(k.clone(), v.clone())
        }

        builder = builder
            .shuffle_mz(true)
            .chunked_encoding(Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }))
            .chromatogram_chunked_encoding(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))
            .sample_array_types_from_spectrum_source(&mut reader)
            .sample_array_types_from_chromatograms(reader.iter_chromatograms());

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));

        let peak_overrides = writer
            .get_or_create_spectrum_peak_writer()
            .unwrap()
            .buffers()
            .overrides();
        eprintln!("{peak_overrides:?}");

        assert!(
            writer
                .spectrum_data_buffers
                .fields()
                .iter()
                .any(|f| f.name() == "mz_chunk_values")
        );
        assert!(
            writer
                .spectrum_data_buffers
                .fields()
                .iter()
                .any(|f| f.name() == "mz_numpress_linear_bytes")
        );
        assert!(
            writer
                .spectrum_data_buffers
                .fields()
                .iter()
                .any(|f| f.name() == "intensity_numpress_slof_bytes")
        );

        writer.write_all_owned(reader.iter())?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        let array_indices = new_reader.metadata.spectrum_array_indices();
        for arr in array_indices.iter() {
            if arr.path.ends_with("mz_numpress_linear_bytes") {
                assert!(matches!(arr.buffer_format, BufferFormat::ChunkTransform));
            } else if arr.path.ends_with("intensity_numpress_slof_bytes") {
                assert!(matches!(arr.buffer_format, BufferFormat::ChunkTransform));
            } else if arr.path.ends_with("mz_chunk_values") {
                assert!(matches!(arr.buffer_format, BufferFormat::Chunk));
                assert_eq!(arr.sorting_rank, Some(1))
            }
        }
        assert_eq!(reader.len(), new_reader.len());
        reader.reset();
        new_reader.reset();
        for (a, b) in reader.iter().zip(new_reader.iter()) {
            assert_eq!(a.id(), b.id());
        }
        Ok(())
    }
}
