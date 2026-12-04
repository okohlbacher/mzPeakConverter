use std::{collections::HashMap, fs, io, sync::Arc};

use arrow::{
    array::Array,
    datatypes::{Schema, SchemaRef},
};
use mzdata::{
    meta::FileMetadataConfig,
    prelude::*,
    spectrum::{
        ArrayType, BinaryArrayMap, Chromatogram, DataArray, RefPeakDataLevel, SignalContinuity,
        bindata::ArrayRetrievalError,
    },
};
use parquet::{
    arrow::{ArrowSchemaConverter, ArrowWriter, arrow_writer::ArrowWriterOptions}, basic::{Compression, Encoding, ZstdLevel}, encryption::encrypt::FileEncryptionProperties, file::{
        metadata::SortingColumn, properties::{
            DEFAULT_DICTIONARY_PAGE_SIZE_LIMIT, EnabledStatistics, WriterProperties, WriterVersion,
        },
    },
};

use crate::{
    BufferContext, ToMzPeakDataSeries,
    archive::{FileEntry, MzPeakArchiveType},
    chunk_series::{ArrowArrayChunk, ChunkingStrategy},
    constants::{
        CV_LIST_KEY, DATA_PROCESSING_METHOD_LIST_KEY, FILE_DESCRIPTION_KEY,
        INSTRUMENT_CONFIGURATION_LIST_KEY, MS_RUN_KEY, MZPEAK_VERSION, SAMPLE_LIST_KEY,
        SCAN_SETTINGS_LIST_KEY, SOFTWARE_LIST_KEY, VERSION_KEY,
    },
    filter::select_delta_model,
    param::ControlledVocabularyEntry,
    peak_series::{INTENSITY_ARRAY, WAVELENGTH_ARRAY, array_map_to_schema_arrays_and_excess},
    spectrum::AuxiliaryArray,
    writer::{
        ArrayBufferWriter, ArrayBufferWriterVariants, ArrayBuffersBuilder, ChromatogramBuilder,
        MiniPeakWriterType, SpectrumBuilder, WavelengthSpectrumBuilder, WriteBatchConfig, ColumnEncoding,
        row_group::{RowGroupCutter, row_group_max_bytes, write_row_groups},
    },
};

/// The Parquet format version every table of this writer is written in.
///
/// DELIBERATE DEVIATION (mzPeakConverter, size policy): format 1.0 (DataPage V1), parquet's default,
/// where upstream writes 2.0. A V2 page stores its repetition and definition levels uncompressed,
/// a V1 page compresses them with the values: on list columns with short lists (centroid peaks)
/// that is about 1 MB per column on a 50 MB run (LTQ XL −1.9 % of the archive). The spec names no
/// page version; V1 is the most widely read one, and decoding is as fast.
pub const DATA_PAGE_WRITER_VERSION: WriterVersion = WriterVersion::PARQUET_1_0;

/// The zstd level of the metadata tables (spectrum, scan, precursor, selected-ion and chromatogram
/// metadata), whatever level the signal facets are written at.
///
/// DELIBERATE DEVIATION (mzPeakConverter, size policy): 9, where upstream writes 3.
pub const METADATA_ZSTD_LEVEL: i32 = 9;

pub(crate) fn wire_run_metadata(
    metadata: &FileMetadataConfig,
    vocabularies: &[ControlledVocabularyEntry],
) -> serde_json::Map<String, serde_json::Value> {
    use crate::param;
    use serde_json::json;

    let mut instruments: Vec<_> = metadata.instrument_configurations().values().map(param::InstrumentConfiguration::from).collect();
    instruments.sort_by_key(|ic| ic.id);
    let run = metadata.run_description().unwrap();
    let run = json!({
        "id": run.id,
        "default_instrument_configuration_id": run.default_instrument_id,
        "default_data_processing_id": run.default_data_processing_id,
        "default_source_file_id": run.default_source_file_id,
        "start_time": run.start_time,
    });
    let mut wire = serde_json::Map::from_iter([
        (FILE_DESCRIPTION_KEY.into(), json!(param::FileDescription::from(metadata.file_description()))),
        (INSTRUMENT_CONFIGURATION_LIST_KEY.into(), json!(instruments)),
        (DATA_PROCESSING_METHOD_LIST_KEY.into(), json!(metadata.data_processings().iter().map(param::DataProcessing::from).collect::<Vec<_>>())),
        (SOFTWARE_LIST_KEY.into(), json!(metadata.softwares().iter().map(param::Software::from).collect::<Vec<_>>())),
        (SAMPLE_LIST_KEY.into(), json!(metadata.samples().iter().map(param::Sample::from).collect::<Vec<_>>())),
        (SCAN_SETTINGS_LIST_KEY.into(), json!(metadata.scan_settings().into_iter().flatten().map(param::ScanSettings::from).collect::<Vec<_>>())),
        (MS_RUN_KEY.into(), run),
        (CV_LIST_KEY.into(), json!(vocabularies)),
    ]);
    param::normalize_wire_metadata(&mut wire);
    wire
}

macro_rules! implement_mz_metadata {
    () => {
        pub(crate) fn append_metadata(&mut self) {
            let cvs = $crate::writer::base::AbstractMzPeakWriter::controlled_vocabularies(self);
            let metadata = $crate::writer::base::wire_run_metadata(&self.mz_metadata, cvs);
            for (key, value) in metadata {
                self.append_key_value_metadata(key, Some(serde_json::to_string_pretty(&value).unwrap()));
            }
        }
    };
}

pub(crate) use implement_mz_metadata;

#[derive(Default)]
pub struct EntryMetadataDerivedFromData {
    pub mz_delta_model: Option<Vec<f64>>,
    pub auxiliary_arrays: Option<Vec<AuxiliaryArray>>,
    pub data_point_count: Option<usize>,
    pub peak_count: Option<usize>,
}

impl From<Vec<AuxiliaryArray>> for EntryMetadataDerivedFromData {
    fn from(value: Vec<AuxiliaryArray>) -> Self {
        if value.is_empty() {
            Self::default()
        } else {
            Self::new(None, Some(value), None, None)
        }
    }
}

impl EntryMetadataDerivedFromData {
    pub fn new(
        mz_delta_model: Option<Vec<f64>>,
        auxiliary_arrays: Option<Vec<AuxiliaryArray>>,
        data_point_count: Option<usize>,
        peak_count: Option<usize>,
    ) -> Self {
        Self {
            mz_delta_model,
            auxiliary_arrays,
            data_point_count,
            peak_count,
        }
    }
}

pub struct GenericDataArrayWriter {
    data_buffers: ArrayBufferWriterVariants,
}

impl GenericDataArrayWriter {
    pub fn new(data_buffers: ArrayBufferWriterVariants) -> Self {
        Self { data_buffers }
    }

    /// Fit an [`MZDeltaModel`] instance on the provided (sparse) spectrum signal, and return the parameter
    /// buffer.
    ///
    /// If an intensity array is available, it will be used to weight the parameter estimation procedure.
    ///
    /// If no m/z array is available, `None` is returned
    fn build_delta_model(&self, binary_array_map: &BinaryArrayMap) -> Option<Vec<f64>> {
        if let Ok(mzs) = binary_array_map.mzs() {
            let delta_model = if let Ok(ints) = binary_array_map.intensities() {
                let weights: Vec<f64> =
                    ints.iter().map(|i| (*i + 1.0).ln().sqrt() as f64).collect();
                select_delta_model(&mzs, Some(&weights))
            } else {
                select_delta_model(&mzs, None)
            };
            Some(delta_model)
        } else {
            None
        }
    }

    pub fn use_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.data_buffers.chunking_strategy()
    }

    /// Write a [`BinaryArrayMap`] to the data buffer
    pub fn write_data_arrays(
        &mut self,
        binary_array_map: &BinaryArrayMap,
        is_profile: bool,
        series_time: Option<f64>,
        series_index: u64,
    ) -> io::Result<EntryMetadataDerivedFromData> {
        // The sort axis is m/z when the spectrum carries one. A GRID-ENCODED spectrum carries an
        // integer index instead (`tof_index` under SqrtMzFromTof / LinearMz) and no m/z at all —
        // the Shimadzu native lane stores its profile facet that way — so fall back to the first
        // grid-transform column declared in this facet's schema that the map actually holds.
        let default_axis = self.data_buffers.buffer_context().default_sorted_array();
        let axis = if binary_array_map.get(&default_axis).is_some() {
            default_axis
        } else {
            let ctx = self.data_buffers.buffer_context();
            self.data_buffers
                .fields()
                .iter()
                .filter_map(|f| crate::BufferName::from_field(ctx, f.clone()))
                .find(|b| {
                    matches!(
                        b.transform,
                        Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof)
                            | Some(crate::buffer_descriptors::BufferTransform::LinearMz)
                    ) && binary_array_map.get(&b.array_type).is_some()
                })
                .map(|b| b.array_type)
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "{} {series_index} has neither an m/z array nor a grid-index array",
                        self.data_buffers.buffer_context().main_struct_name()
                    ))
                })?
        };
        let main_axis_array = binary_array_map.get(&axis).unwrap();

        let n_points = main_axis_array.data_len()?;
        let sorted = is_data_array_sorted(main_axis_array)?;

        let mut tmp_binary_array_map = BinaryArrayMap::new();
        if !sorted {
            log::warn!(
                "{} {series_index} was not sorted, sorting {n_points} values",
                self.data_buffers.buffer_context().main_struct_name()
            );
            // VENDORED PATCH (mzPeakConverter D15): counted, so the archive can declare the re-sort.
            self.data_buffers.tally_mut().resorted += 1;
            binary_array_map.clone_into(&mut tmp_binary_array_map);
            tmp_binary_array_map.sort_by_array(&axis)?;
        }

        let delta_model = if self.data_buffers.nullify_zero_intensity() {
            self.build_delta_model(if sorted {
                binary_array_map
            } else {
                &tmp_binary_array_map
            })
        } else {
            None
        };

        let (extra_arrays, n_points) =
            if let Some(chunk_encoding) = self.use_chunked_encoding().cloned() {
                let buffer = &mut self.data_buffers;

                let (chunks, auxiliary_arrays, n_pts) = ArrowArrayChunk::build(
                    series_index,
                    series_time,
                    buffer.buffer_context(),
                    if sorted {
                        binary_array_map
                    } else {
                        &tmp_binary_array_map
                    },
                    &chunk_encoding,
                    buffer.overrides(),
                    buffer.drop_zero_intensity(),
                    buffer.nullify_zero_intensity(),
                    buffer.fields(),
                    buffer.grid_policies(),
                )?;

                if let Some(chunks) = chunks {
                    let (fields, arrays, _nulls) = chunks.into_parts();
                    buffer.add_arrays(fields, arrays, n_pts, is_profile);
                }

                (auxiliary_arrays, n_pts)
            } else {
                let buffer = &mut self.data_buffers;
                let (fields, data, auxiliary_arrays) = array_map_to_schema_arrays_and_excess(
                    buffer.buffer_context(),
                    if sorted {
                        binary_array_map
                    } else {
                        &tmp_binary_array_map
                    },
                    n_points,
                    series_index,
                    series_time,
                    Some(buffer.fields()),
                    buffer.overrides(),
                )?;

                let pts_written = buffer.add_arrays(fields, data, n_points, is_profile);
                for aux in auxiliary_arrays.iter() {
                    log::debug!("{:?} {:?} {:?}", aux.name, aux.data_type, aux.unit);
                }
                (auxiliary_arrays, pts_written)
            };

        Ok(EntryMetadataDerivedFromData::new(
            delta_model,
            Some(extra_arrays),
            Some(n_points),
            None,
        ))
    }

    /// Write a peak list to the data buffer.
    pub fn write_peaks<C: ToMzPeakDataSeries>(
        &mut self,
        peaks: &[C],
        series_index: u64,
        series_time: Option<f64>,
    ) -> Result<EntryMetadataDerivedFromData, ArrayRetrievalError> {
        let ctx = self.buffers().buffer_context();
        if let Some(encoding) = self.use_chunked_encoding().cloned() {
            let arrays = C::as_arrays(peaks);
            let buffer_ref = &mut self.data_buffers;

            let (chunks, auxiliary_arrays, n_pts) = ArrowArrayChunk::build(
                series_index,
                series_time,
                ctx,
                &arrays,
                &encoding,
                buffer_ref.overrides(),
                buffer_ref.drop_zero_intensity(),
                buffer_ref.nullify_zero_intensity(),
                buffer_ref.fields(),
                buffer_ref.grid_policies(),
            )?;
            if let Some(chunks) = chunks {
                let (fields, arrays, _nulls) = chunks.into_parts();
                buffer_ref.add_arrays(fields, arrays, n_pts, false);
            }
            Ok(EntryMetadataDerivedFromData::new(
                None,
                Some(auxiliary_arrays),
                None,
                Some(n_pts),
            ))
        } else {
            let (aux, n_pts) = self.data_buffers.add(series_index, series_time, peaks);
            Ok(EntryMetadataDerivedFromData::new(
                None,
                Some(aux),
                None,
                Some(n_pts),
            ))
        }
    }

    pub fn point_count(&self) -> u64 {
        self.data_buffers.point_count()
    }

    /// Entities with at least one row in this facet (see [`ArrayBufferWriter::entry_count`]).
    pub fn entry_count(&self) -> u64 {
        self.data_buffers.entry_count()
    }

    pub fn as_array_index(&self) -> crate::peak_series::ArrayIndex {
        self.data_buffers.as_array_index()
    }

    pub fn schema(&self) -> &Arc<Schema> {
        self.data_buffers.schema()
    }

    pub fn buffers(&self) -> &ArrayBufferWriterVariants {
        &self.data_buffers
    }

    /// `row_groups` cuts the facet's row groups at its row and byte caps (DELIBERATE DEVIATION, see
    /// `row_group`).
    pub fn drain_into<W: io::Write + Send>(
        &mut self,
        writer: &mut ArrowWriter<W>,
        row_groups: &mut RowGroupCutter,
    ) -> io::Result<()> {
        for batch in self.data_buffers.drain() {
            // Bound the in-progress row group by size for EVERY layout (not just chunked).
            write_row_groups(writer, row_groups, batch, Some(16_000_000))?;
        }
        Ok(())
    }
}

/// The raw arrays of a Centroid spectrum when they carry MORE than its peak set does.
///
/// mzdata's mzML reader builds a `CentroidPeak` set eagerly for every centroid spectrum, and
/// [`SpectrumLike::peaks`] then prefers that set — which holds only m/z + intensity. Any further
/// per-peak array (a PASEF `mean inverse reduced ion mobility array`, a charge array, ...) stays
/// behind in `raw_arrays()`, and a writer that follows `peaks()` never sees it: it is neither a
/// column nor spilled to `auxiliary_arrays`. Both the schema sampler and the write path route such
/// a spectrum through its raw arrays instead, which are the same peaks with every dimension.
///
/// `None` for anything else: profile signal, a peak set that is not a copy of the raw arrays
/// (length mismatch), or raw arrays that hold nothing beyond m/z + intensity — those keep the
/// peak-set path and its schema unchanged.
pub(crate) fn centroid_arrays_beyond_peaks<
    C: CentroidLike,
    D: DeconvolutedCentroidLike,
    S: SpectrumLike<C, D>,
>(
    spectrum: &S,
) -> Option<&BinaryArrayMap> {
    if spectrum.signal_continuity() != SignalContinuity::Centroid {
        return None;
    }
    let RefPeakDataLevel::Centroid(peaks) = spectrum.peaks() else {
        return None;
    };
    let raw = spectrum.raw_arrays()?;
    let n_mz = raw.get(&ArrayType::MZArray).and_then(|a| a.data_len().ok())?;
    if n_mz != peaks.len() {
        return None;
    }
    raw.iter()
        .any(|(t, _)| !matches!(t, ArrayType::MZArray | ArrayType::IntensityArray))
        .then_some(raw)
}

/// VENDORED PATCH (Draft 6 spectra.md:16-19): whether a spectrum centroided in m/z reaches the
/// peak facet with a per-peak ion mobility array (not a deconvoluted one), the timsTOF-style frame
/// that SHOULD state `ion_mobility_frame_representation` (MS:1003439).
pub(crate) fn peaks_carry_ion_mobility<
    C: CentroidLike,
    D: DeconvolutedCentroidLike,
    S: SpectrumLike<C, D>,
>(
    spectrum: &S,
) -> bool {
    if spectrum.signal_continuity() != SignalContinuity::Centroid {
        return false;
    }
    let raw = match spectrum.peaks() {
        RefPeakDataLevel::RawData(raw) => raw,
        RefPeakDataLevel::Centroid(_) => match centroid_arrays_beyond_peaks(spectrum) {
            Some(raw) => raw,
            None => return false,
        },
        _ => return false,
    };
    raw.iter().any(|(t, a)| {
        t.is_ion_mobility()
            && !matches!(
                t,
                ArrayType::DeconvolutedIonMobilityArray
                    | ArrayType::DeconvolutedDriftTimeArray
                    | ArrayType::DeconvolutedInverseReducedIonMobilityArray
            )
            && a.data_len().is_ok_and(|n| n > 0)
    })
}

pub(crate) fn is_data_array_sorted(array: &DataArray) -> Result<bool, ArrayRetrievalError> {
    Ok(match array.dtype() {
        mzdata::spectrum::BinaryDataArrayType::Unknown
        | mzdata::spectrum::BinaryDataArrayType::ASCII => true,
        mzdata::spectrum::BinaryDataArrayType::Float64 => array.to_f64()?.is_sorted(),
        mzdata::spectrum::BinaryDataArrayType::Float32 => array.to_f32()?.is_sorted(),
        mzdata::spectrum::BinaryDataArrayType::Int64 => array.to_i64()?.is_sorted(),
        mzdata::spectrum::BinaryDataArrayType::Int32 => array.to_i32()?.is_sorted(),
    })
}

pub trait AbstractMzPeakWriter {
    fn controlled_vocabularies(&self) -> &[ControlledVocabularyEntry];
    fn controlled_vocabularies_mut(&mut self) -> &mut Vec<ControlledVocabularyEntry>;

    fn write_batch_config(&self) -> WriteBatchConfig;

    /// Append an arbitrary key bytestring with an optional value to the (current) Parquet file
    fn append_key_value_metadata(&mut self, key: String, value: Option<String>);

    fn add_index_metadata(
        &mut self,
        key: &str,
        value: &impl serde::Serialize,
    ) -> Result<(), serde_json::Error>;

    /// Access the [`mzdata`] metadata bundle for the data file being written
    fn mz_metadata(&self) -> &FileMetadataConfig;

    /// Copy all run-level metadata to the file index
    fn copy_metadata_to_index(&mut self) -> Result<(), serde_json::Error> {
        for (key, value) in wire_run_metadata(self.mz_metadata(), self.controlled_vocabularies()) {
            self.add_index_metadata(&key, &value)?;
        }

        // Add the version to the index to make sure that it is present
        self.add_index_metadata(VERSION_KEY, &MZPEAK_VERSION)?;
        Ok(())
    }

    /// Whether or not a chunking strategy is being used for spectra data
    fn use_chunked_encoding(&self) -> Option<&ChunkingStrategy>;

    /// Whether or not a chunking strategy is being used for spectra peaks
    fn use_chunked_encoding_for_peaks(&self) -> Option<&ChunkingStrategy>;

    /// Whether or not a chunking strategy is being used for chromatograms
    fn use_chromatogram_chunked_encoding(&self) -> Option<&ChunkingStrategy>;

    /// Get a mutable reference to the buffer of spectrum metadata values,
    /// for appending only
    fn spectrum_entry_buffer_mut(&mut self) -> &mut SpectrumBuilder;

    /// Get a mutable reference to the buffer of chromatogram metadata values,
    /// for appending only
    fn chromatogram_entry_buffer_mut(&mut self) -> &mut ChromatogramBuilder;

    /// Get a mutable reference to the buffer of spectrum signal data values,
    /// for appending only
    fn spectrum_data_buffer_mut(&mut self) -> &mut ArrayBufferWriterVariants;

    /// Get a mutable reference to the buffer of chromatogram signal data values,
    /// for appending only
    fn chromatogram_data_buffer_mut(&mut self) -> &mut ArrayBufferWriterVariants;

    fn wavelength_entry_buffer_mut(&mut self) -> &mut WavelengthSpectrumBuilder;
    fn wavelength_data_buffer_mut(&mut self) -> &mut GenericDataArrayWriter;

    fn make_wavelength_data_writer(&self) -> GenericDataArrayWriter {
        let buffers: ArrayBufferWriterVariants = ArrayBuffersBuilder::default()
            .add_default_fields_for_context(BufferContext::WavelengthSpectrum)
            .with_context(BufferContext::WavelengthSpectrum)
            .add_mapping(
                WAVELENGTH_ARRAY
                    .clone()
                    .with_dtype(mzdata::spectrum::BinaryDataArrayType::Float64),
                WAVELENGTH_ARRAY.clone(),
            )
            .add_mapping(
                INTENSITY_ARRAY
                    .clone()
                    .with_context(BufferContext::WavelengthSpectrum)
                    .with_dtype(mzdata::spectrum::BinaryDataArrayType::Float64),
                INTENSITY_ARRAY
                    .clone()
                    .with_context(BufferContext::WavelengthSpectrum),
            )
            .build(
                Arc::new(Schema::empty()),
                BufferContext::WavelengthSpectrum,
                false,
            )
            .into();
        GenericDataArrayWriter::new(buffers)
    }

    /// Check if the data buffers are full, and flush them if so
    fn check_data_buffer(&mut self) -> io::Result<()>;

    /// The current number of spectra having been written to the MzPeak file
    fn spectrum_counter(&self) -> u64;

    /// The current number of distinct precursors having been written to the MzPeak file
    fn spectrum_precursor_counter(&self) -> u64;

    /// The current number of chromatograms having been written to the MzPeak file or buffer
    fn chromatogram_counter(&self) -> u64;

    /// Write a [`BinaryArrayMap`] to the data buffer for chromatograms.
    ///
    /// If chunked encoding is enabled, the [`ChunkingStrategy`] will be applied, regardless of whether or not the
    /// spectrum is in profile mode. This might change in the future.
    fn write_chromatogram_arrays(
        &mut self,
        chromatogram: &impl ChromatogramLike,
        binary_array_map: &BinaryArrayMap,
    ) -> io::Result<(Option<Vec<AuxiliaryArray>>, usize)> {
        let time = binary_array_map.get(&ArrayType::TimeArray).unwrap();
        let chromatogram_index = self.chromatogram_counter();
        let n_points = time.data_len()?;
        let sorted = is_data_array_sorted(time)?;
        let mut tmp_binary_array_map = BinaryArrayMap::new();
        if !sorted {
            log::warn!(
                "Chromatogram {chromatogram_index} ({}) was not sorted, sorting {n_points} values",
                chromatogram.id()
            );
            // VENDORED PATCH (mzPeakConverter D15): counted, so the archive can declare the re-sort.
            self.chromatogram_data_buffer_mut().tally_mut().resorted += 1;
            binary_array_map.clone_into(&mut tmp_binary_array_map);
            tmp_binary_array_map.sort_by_array(&ArrayType::TimeArray)?;
        }
        let (extra_arrays, n_points) =
            if let Some(chunking) = self.use_chromatogram_chunked_encoding().cloned() {
                let buffer_ref = self.chromatogram_data_buffer_mut();
                let (chunks, auxiliary_arrays, n_pts) = ArrowArrayChunk::build(
                    chromatogram_index,
                    None,
                    BufferContext::Chromatogram,
                    if sorted {
                        binary_array_map
                    } else {
                        &tmp_binary_array_map
                    },
                    &chunking,
                    buffer_ref.overrides(),
                    buffer_ref.drop_zero_intensity(),
                    buffer_ref.nullify_zero_intensity(),
                    buffer_ref.fields(),
                    buffer_ref.grid_policies(),
                )?;

                if let Some(chunks) = chunks {
                    let (fields, arrays, _nulls) = chunks.into_parts();
                    buffer_ref.add_arrays(fields, arrays, n_pts, true);
                }

                (Some(auxiliary_arrays), n_pts)
            } else {
                let buffer = self.chromatogram_data_buffer_mut();

                let (fields, data, extra_arrays) = array_map_to_schema_arrays_and_excess(
                    BufferContext::Chromatogram,
                    if sorted {
                        binary_array_map
                    } else {
                        &tmp_binary_array_map
                    },
                    n_points,
                    chromatogram_index,
                    None,
                    Some(buffer.fields()),
                    buffer.overrides(),
                )?;

                let pts_written = buffer.add_arrays(fields, data, n_points, true);
                (Some(extra_arrays), pts_written)
            };

        Ok((extra_arrays, n_points))
    }

    /// Write a `chromatogram` to the MzPeak file
    ///
    /// Data may be buffered until the chromatogram data file is ready
    /// to be written.
    fn write_chromatogram(&mut self, chromatogram: &Chromatogram) -> io::Result<()> {
        log::trace!("Writing chromatogram {}", chromatogram.id());
        let (aux_arrays, _n_points) =
            self.write_chromatogram_arrays(chromatogram, &chromatogram.arrays)?;
        self.chromatogram_entry_buffer_mut()
            .append_value(chromatogram, aux_arrays);
        self.check_data_buffer()?;
        Ok(())
    }

    /// Write a `spectrum` to the MzPeak file
    ///
    /// Data may be buffered until the spectrum data file is ready to be written, but the spectrum data file
    /// is likely being actively written out as the the buffer grows.
    fn write_spectrum<
        C: ToMzPeakDataSeries + CentroidLike,
        D: ToMzPeakDataSeries + DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &mut self,
        spectrum: &S,
    ) -> io::Result<()> {
        log::trace!("Writing spectrum {}", spectrum.id());
        if let Some(spec_type) = spectrum.spectrum_type() {
            if !spec_type.is_mass_spectrum() {
                log::trace!("Non-MS spectrum {spec_type:?}");
                if let Some(data_arrays) = spectrum.raw_arrays() {
                    let series_index = self.wavelength_entry_buffer_mut().index_counter();
                    if data_arrays
                        .has_array(&BufferContext::WavelengthSpectrum.default_sorted_array())
                    {
                        let writer = self.wavelength_data_buffer_mut();
                        let entry_meta = writer.write_data_arrays(
                            data_arrays,
                            spectrum.signal_continuity() == SignalContinuity::Profile,
                            writer
                                .buffers()
                                .include_time()
                                .then(|| crate::spectrum::stated_start_time(spectrum.acquisition())).flatten(),
                            series_index,
                        )?;
                        let entry_writer = self.wavelength_entry_buffer_mut();
                        entry_writer.append_value(spectrum, entry_meta.auxiliary_arrays);
                        return Ok(());
                    } else {
                        log::warn!(
                            "Non-MS spectrum did not have {:?}. Falling through to MS spectrum writing",
                            BufferContext::WavelengthSpectrum.default_sorted_array()
                        );
                    }
                }
            }
        }
        let entry_derived = self.write_spectrum_data(spectrum)?;
        self.spectrum_entry_buffer_mut()
            .append_value(spectrum, entry_derived);
        self.check_data_buffer()?;
        Ok(())
    }

    /// Fit an [`MZDeltaModel`] instance on the provided (sparse) spectrum signal, and return the parameter
    /// buffer.
    ///
    /// If an intensity array is available, it will be used to weight the parameter estimation procedure.
    ///
    /// If no m/z array is available, `None` is returned
    fn build_delta_model(&self, binary_array_map: &BinaryArrayMap) -> Option<Vec<f64>> {
        if let Ok(mzs) = binary_array_map.mzs() {
            let delta_model = if let Ok(ints) = binary_array_map.intensities() {
                let weights: Vec<f64> =
                    ints.iter().map(|i| (*i + 1.0).ln().sqrt() as f64).collect();
                select_delta_model(&mzs, Some(&weights))
            } else {
                select_delta_model(&mzs, None)
            };
            Some(delta_model)
        } else {
            None
        }
    }

    /// Write a [`BinaryArrayMap`] to the data buffer for spectra.
    ///
    /// If sparse data encoding is enabled ([`ArrayBufferWriter::nullify_zero_intensity`]), and the
    /// `spectrum` is in profile mode, this will fit a delta model with [`AbstractMzPeakWriter::build_delta_model`].
    ///
    /// If chunked encoding is enabled, the [`ChunkingStrategy`] will be applied, regardless of whether or not the
    /// spectrum is in profile mode. This might change in the future.
    ///
    /// This is a helper method for [`AbstractMzPeakWriter::write_spectrum_data`].
    fn write_spectrum_binary_array_map<
        C: ToMzPeakDataSeries + CentroidLike,
        D: ToMzPeakDataSeries + DeconvolutedCentroidLike,
    >(
        &mut self,
        spectrum: &impl SpectrumLike<C, D>,
        spectrum_count: u64,
        binary_array_map: &BinaryArrayMap,
    ) -> Result<EntryMetadataDerivedFromData, ArrayRetrievalError> {
        let mzs = binary_array_map.mzs();
        let (_had_mzs, n_points) = if let Ok(mzs) = mzs.as_ref() {
            (true, mzs.len())
        } else {
            // No m/z array: grid spectra store an integer index axis (e.g. `tof_index`) that the
            // reader reconstructs m/z from. Count the stored points from the widest parallel array so
            // the data-point count — and the reader's profile-load gating — are correct (not 0).
            let n = binary_array_map
                .iter()
                .filter_map(|(_, a)| a.data_len().ok())
                .max()
                .unwrap_or(0);
            (false, n)
        };

        let is_profile = spectrum.signal_continuity() == SignalContinuity::Profile;
        let include_time = self.spectrum_data_buffer_mut().include_time();
        let spectrum_time = if include_time {
            crate::spectrum::stated_start_time(spectrum.acquisition())
        } else {
            None
        };

        let mut tmp_binary_array_map = BinaryArrayMap::new();
        let sorted = mzs.as_ref().map(|v| v.is_sorted()).unwrap_or(true);
        if !sorted {
            log::warn!(
                "Spectrum {spectrum_count} ({}) was not sorted, sorting {n_points} values",
                spectrum.id()
            );
            // VENDORED PATCH (mzPeakConverter D15): counted, so the archive can declare the re-sort.
            self.spectrum_data_buffer_mut().tally_mut().resorted += 1;
            binary_array_map.clone_into(&mut tmp_binary_array_map);
            tmp_binary_array_map.sort_by_array(&ArrayType::MZArray)?;
        }

        log::trace!("Writing {n_points} points for {spectrum_count}");
        let (delta_params, extra_arrays, n_pts) = if let Some(chunking) =
            self.use_chunked_encoding().cloned()
        {
            // If we use the chunked encoding, we pre-encode everything
            let nullify_zero_intensity = self.spectrum_data_buffer_mut().nullify_zero_intensity();
            let delta_model = if is_profile && nullify_zero_intensity {
                self.build_delta_model(if sorted {
                    binary_array_map
                } else {
                    &tmp_binary_array_map
                })
            } else {
                None
            };
            let buffer_ref = self.spectrum_data_buffer_mut();

            let (chunks, auxiliary_arrays, n_pts) = ArrowArrayChunk::build(
                spectrum_count,
                spectrum_time,
                BufferContext::Spectrum,
                if sorted {
                    binary_array_map
                } else {
                    &tmp_binary_array_map
                },
                &chunking,
                buffer_ref.overrides(),
                // The zero-run mask applies to profile signal AND only when the writer was built
                // with it on: `is_profile` alone masked every chunked profile spectrum whatever the
                // caller asked for (found 2026-09-09 by the Waters drift frames, whose bins'
                // zero flanks it deleted; `tests/frame_zero_runs.rs`).
                is_profile && buffer_ref.drop_zero_intensity(),
                nullify_zero_intensity,
                buffer_ref.fields(),
                buffer_ref.grid_policies(),
            )?;

            if let Some(chunks) = chunks {
                let (fields, arrays, _nulls) = chunks.into_parts();
                buffer_ref.add_arrays(fields, arrays, n_pts, is_profile);
            }
            // VENDORED PATCH (mzPeakConverter D15): the zero-run mask is the only step here that
            // shortens a profile (a missing main axis stores 0 points and is not a mask), so a
            // shorter non-empty result is a spectrum the mask changed.
            if is_profile && buffer_ref.drop_zero_intensity() && n_pts > 0 && n_pts < n_points {
                buffer_ref.tally_mut().zero_runs_masked += 1;
            }

            (delta_model, Some(auxiliary_arrays), n_pts)
        } else {
            let nullify_zero_intensity = self.spectrum_data_buffer_mut().nullify_zero_intensity();
            let delta_model = if is_profile && nullify_zero_intensity {
                self.build_delta_model(if sorted {
                    binary_array_map
                } else {
                    &tmp_binary_array_map
                })
            } else {
                None
            };

            let buffer = self.spectrum_data_buffer_mut();

            let (fields, data, extra_arrays) = array_map_to_schema_arrays_and_excess(
                BufferContext::Spectrum,
                if sorted {
                    binary_array_map
                } else {
                    &tmp_binary_array_map
                },
                n_points,
                spectrum_count,
                spectrum_time,
                Some(buffer.fields()),
                buffer.overrides(),
            )?;

            let pts_written = buffer.add_arrays(fields, data, n_points, is_profile);
            // VENDORED PATCH (mzPeakConverter D15): as on the chunked path above.
            if is_profile && buffer.drop_zero_intensity() && pts_written < n_points {
                buffer.tally_mut().zero_runs_masked += 1;
            }
            (delta_model, Some(extra_arrays), pts_written)
        };

        Ok(EntryMetadataDerivedFromData::new(
            delta_params,
            extra_arrays,
            Some(n_pts),
            None,
        ))
    }

    /// Write a peak list to the data buffer.
    fn write_peaks<C: ToMzPeakDataSeries>(
        &mut self,
        spectrum_count: u64,
        mut spectrum_time: Option<f64>,
        peaks: &[C],
    ) -> Result<EntryMetadataDerivedFromData, ArrayRetrievalError> {
        let include_time = self.spectrum_data_buffer_mut().include_time();
        if !include_time {
            spectrum_time = None;
        }
        if let Some(encoding) = self.use_chunked_encoding().cloned() {
            let arrays = C::as_arrays(peaks);
            let buffer_ref = self.spectrum_data_buffer_mut();

            let (chunks, auxiliary_arrays, n_pts) = ArrowArrayChunk::build(
                spectrum_count,
                spectrum_time,
                BufferContext::Spectrum,
                &arrays,
                &encoding,
                buffer_ref.overrides(),
                false,
                false,
                buffer_ref.fields(),
                buffer_ref.grid_policies(),
            )?;

            if let Some(chunks) = chunks {
                let (fields, arrays, _nulls) = chunks.into_parts();
                buffer_ref.add_arrays(fields, arrays, n_pts, false);
            }
            Ok(EntryMetadataDerivedFromData::new(
                None,
                Some(auxiliary_arrays),
                None,
                Some(n_pts),
            ))
        } else {
            let (aux, n_pts) =
                self.spectrum_data_buffer_mut()
                    .add(spectrum_count, spectrum_time, peaks);
            Ok(EntryMetadataDerivedFromData::new(
                None,
                Some(aux),
                None,
                Some(n_pts),
            ))
        }
    }

    fn compression(&self) -> Compression;

    fn shuffle_mz(&self) -> bool;

    fn buffer_size(&self) -> usize;

    fn encryption_properties(&self) -> &HashMap<String, Arc<FileEncryptionProperties>>;

    fn get_or_create_spectrum_peak_writer(
        &mut self,
    ) -> io::Result<&mut MiniPeakWriterType<fs::File>> {
        if self.spectrum_peak_writer().is_none() {
            log::warn!("Initializing default spectrum peak writer");
            let peak_buffer_file = tempfile::tempfile()?;
            let builder = ArrayBuffersBuilder::default()
                .extend_mappings(
                    self.spectrum_data_buffer_mut()
                        .overrides()
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                )
                .with_context(BufferContext::Spectrum);
            let data_facet_prefix = self.spectrum_data_buffer_mut().prefix().to_string();
            let writer = Self::make_peaks_writer(
                peak_buffer_file,
                &data_facet_prefix,
                builder,
                self.write_batch_config(),
                self.compression(),
                self.spectrum_data_buffer_mut().include_time(),
                self.shuffle_mz(),
                self.buffer_size(),
                self.encryption_properties(),
            )?;
            self.set_spectrum_peak_writer(writer);
        }
        self.spectrum_peak_writer()
            .ok_or_else(|| io::Error::other("Cannot create peak writer"))
    }

    fn configure_spectrum_grids_from<
        CI: ToMzPeakDataSeries + CentroidLike,
        DI: ToMzPeakDataSeries + DeconvolutedCentroidLike,
    >(&mut self, spectrum: &impl SpectrumLike<CI, DI>) {
        if self.spectrum_data_buffer_mut().grid_policies().is_some()
            || self
                .get_or_create_spectrum_peak_writer()
                .ok()
                .and_then(|v| v.grid_policies())
                .is_some()
        {
            let mut policy_targets = Vec::new();
            self.spectrum_data_buffer_mut().clear_current_grids();
            if let Some(w) = self.spectrum_peak_writer() {
                w.clear_current_grids();
            }

            if let Some(policies) = self.spectrum_data_buffer_mut().grid_policies_mut() {
                for (_, policy) in policies.iter_mut() {
                    let grid = spectrum
                        .raw_arrays()
                        .and_then(|a| policy.model_from_array_map(a, Some(5e-4)));
                    if grid.is_some() {
                        policy_targets.push((policy.array_type.clone(), grid.clone()));
                        policy.set_current_grid(grid);
                        log::trace!(
                            "Set grid to {grid:?} @ {:?} for {}",
                            policy.array_type,
                            spectrum.id()
                        );
                    } else {
                        let grid = policy.model_from_peaks(spectrum.peaks(), Some(5e-4));
                        log::trace!(
                            "Set grid to {grid:?} @ {:?} for {} from peaks",
                            policy.array_type,
                            spectrum.id()
                        );
                        policy.set_current_grid(grid);
                        policy_targets.push((policy.array_type.clone(), grid.clone()));
                    }
                }
            }

            if let Some(peak_policies) = self
                .spectrum_peak_writer()
                .and_then(|w| w.grid_policies_mut())
            {
                for (_, policy) in peak_policies.iter_mut() {
                    if let Some((_, grid)) = policy_targets
                        .iter()
                        .find(|pair| pair.0 == policy.array_type)
                    {
                        log::trace!(
                            "Set peak grid to {grid:?} @ {:?} for {} from primary arrays (reuse)",
                            policy.array_type,
                            spectrum.id()
                        );
                        policy.set_current_grid(grid.clone());
                    } else {
                        let grid = spectrum
                            .raw_arrays()
                            .and_then(|a| policy.model_from_array_map(a, Some(5e-4)));
                        if grid.is_some() {
                            policy.set_current_grid(grid);
                            log::trace!(
                                "Set peak grid to {grid:?} @ {:?} for {} from primary arrays",
                                policy.array_type,
                                spectrum.id()
                            );
                        } else {
                            let grid = policy.model_from_peaks(spectrum.peaks(), Some(5e-4));
                            log::trace!(
                                "Set peak grid to {grid:?} @ {:?} for {} from peaks",
                                policy.array_type,
                                spectrum.id()
                            );
                            policy.set_current_grid(grid);
                        }
                    }
                }
            }
        }
    }

    /// Write the spectrum data of any dimensions to the data buffer.
    ///
    /// Uses [`SpectrumLike::peaks`] to decide which kind of data to write.
    fn write_spectrum_data<
        CI: ToMzPeakDataSeries + CentroidLike,
        DI: ToMzPeakDataSeries + DeconvolutedCentroidLike,
    >(
        &mut self,
        spectrum: &impl SpectrumLike<CI, DI>,
    ) -> io::Result<EntryMetadataDerivedFromData> {
        let spectrum_index = self.spectrum_counter();

        let peaks = spectrum.peaks();

        let spectrum_time = if self.spectrum_data_buffer_mut().include_time() {
            crate::spectrum::stated_start_time(spectrum.acquisition())
        } else {
            None
        };

        self.configure_spectrum_grids_from(spectrum);

        // A centroid peak set that is only PART of the raw arrays (per-peak ion mobility left
        // behind in `raw_arrays()`): write the raw arrays, so every dimension reaches the peak
        // facet instead of being silently dropped. See `centroid_arrays_beyond_peaks`.
        let peaks = match centroid_arrays_beyond_peaks(spectrum) {
            Some(raw) => RefPeakDataLevel::RawData(raw),
            None => peaks,
        };
        let entry_derived = if matches!(
            spectrum.peaks(),
            RefPeakDataLevel::Centroid(_) | RefPeakDataLevel::Deconvoluted(_)
        ) && spectrum.raw_arrays().is_some()
            && spectrum.signal_continuity() == SignalContinuity::Profile
        {
            log::trace!("Writing both profile signal and peaks for {spectrum_index}");
            let raw_arrays = spectrum.raw_arrays().unwrap();
            let entry_derived =
                self.write_spectrum_binary_array_map(spectrum, spectrum_index, raw_arrays)?;
            self.get_or_create_spectrum_peak_writer()?.write_peaks(
                spectrum_index,
                spectrum_time,
                peaks,
            )?;
            entry_derived
        } else {
            let entry_derived = match peaks {
                mzdata::spectrum::RefPeakDataLevel::Missing => {
                    log::trace!("No signal data for {spectrum_index}");
                    EntryMetadataDerivedFromData::default()
                }
                mzdata::spectrum::RefPeakDataLevel::RawData(binary_array_map) => {
                    match spectrum.signal_continuity() {
                        // UNKNOWN routes here with Profile, not with Centroid below. The metadata
                        // side already assumes profile for Unknown -- it logs "assuming profile",
                        // writes `number_of_data_points`, and nulls `number_of_peaks`. Routing the
                        // bytes to the PEAK facet contradicted that: `spectra_data` came out empty
                        // while the counts told a reader to look there, so a reader doing the
                        // spec's count-driven read planning found nothing and the signal was
                        // unreachable. Reproduced on 600 spectra: 0 rows in `spectra_data`, 1,044
                        // in `spectra_peaks`, `number_of_data_points` populated on all 600.
                        SignalContinuity::Profile | SignalContinuity::Unknown => {
                            log::trace!(
                                "Writing {} raw arrays for {spectrum_index}",
                                binary_array_map.len()
                            );
                            self.write_spectrum_binary_array_map(
                                spectrum,
                                spectrum_index,
                                binary_array_map,
                            )?
                        }
                        SignalContinuity::Centroid => {
                            log::trace!(
                                "Writing {} peaks from raw arrays for {spectrum_index}",
                                peaks.len()
                            );
                            let writer = self.get_or_create_spectrum_peak_writer()?;
                            // self.write_spectrum_binary_array_map(spectrum, spectrum_count, binary_array_map)?
                            writer.write_peaks(spectrum_index, spectrum_time, peaks)?
                        }
                    }
                }
                mzdata::spectrum::RefPeakDataLevel::Centroid(_) => self
                    .get_or_create_spectrum_peak_writer()?
                    .write_peaks(spectrum_index, spectrum_time, peaks)?
                    .into(),
                mzdata::spectrum::RefPeakDataLevel::Deconvoluted(_) => self
                    .get_or_create_spectrum_peak_writer()?
                    .write_peaks(spectrum_index, spectrum_time, peaks)?
                    .into(),
            };
            entry_derived
        };

        Ok(entry_derived)
    }

    /// Get the writer for the separate peak list file, if one is available
    fn spectrum_peak_writer(&mut self) -> Option<&mut MiniPeakWriterType<fs::File>>;

    fn set_spectrum_peak_writer(&mut self, writer: MiniPeakWriterType<fs::File>);

    /// Create a specrtum peak writer over the provided stream using the given configuration
    fn make_peaks_writer<S: io::Write + Send + io::Seek + 'static>(
        stream: S,
        data_facet_prefix: &str,
        peak_buffer_builder: ArrayBuffersBuilder,
        write_batch_config: WriteBatchConfig,
        compression: Compression,
        include_time: bool,
        shuffle_mz: bool,
        buffer_size: usize,
        encryption_properties: &HashMap<String, Arc<FileEncryptionProperties>>,
    ) -> io::Result<MiniPeakWriterType<S>> {
        let peak_buffer: ArrayBufferWriterVariants =
            if peak_buffer_builder.use_chunked_encoding().is_some() {
                peak_buffer_builder
                    .include_time(include_time)
                    .build_chunked(Arc::new(Schema::empty()), BufferContext::Spectrum, false)
                    .into()
            } else {
                peak_buffer_builder
                    .include_time(include_time)
                    .build(Arc::new(Schema::empty()), BufferContext::Spectrum, false)
                    .into()
            };

        // ENFORCE the layout-family invariant, at the one choke point every peak writer is born
        // through. `spectra_data` and `spectra_peaks` are both `entity_type: spectrum` and share one
        // `spectrum_array_index`, so the spec requires a single layout family across them
        // (mzPeak-specification docs/conformance.md, "Conformant archive" item 4 + the semantic
        // invariants; scope clarified in HUPO-PSI/mzPeak-specification#21).
        //
        // The defect is conformance, not reachability: readers that resolve the layout PER SOURCE
        // (mzpeakts does) read a mixed archive fine, and the centroids were never actually lost.
        // But the guarantee a reader is entitled to is that one `entity_type` has one family, and
        // an archive that breaks it is only readable by luck of implementation. No validator rule
        // covers this, so nothing downstream would catch it. Fail at write time instead.
        // DELIBERATE DEVIATION from the spec text (2026-09-02, project decision): mixed families
        // ARE accepted. The rule was enforced here as a hard error, which made every profile+centroid
        // archive choose one family for both facets and aborted `--ims-chunked` on timsTOF outright
        // (point data facet beside a chunk peaks facet). Readers that resolve the layout PER SOURCE
        // (mzpeakts, this crate's reader) read mixed archives correctly, and each facet has its own
        // best layout — a TOF-grid profile facet beside an integer-lattice centroid facet is the
        // canonical case. Say so once, loudly, and carry on.
        if peak_buffer.prefix() != data_facet_prefix {
            log::warn!(
                "spectrum facets use different layout families: spectra_data is '{data_facet_prefix}', \
                 spectra_peaks is '{}'. mzPeak-specification docs/conformance.md asks for one family \
                 per entity; this converter deliberately writes the best layout per facet. Readers \
                 that resolve the layout per source read this correctly.",
                peak_buffer.prefix()
            );
        }

        let peak_encrytion_props = encryption_properties
            .get(&FileEntry::from(MzPeakArchiveType::SpectrumPeakDataArrays).name)
            .cloned();
        let is_encrypted = peak_encrytion_props.is_some();

        // VENDORED PATCH (mzPeakConverter): the peaks facet's delta-encoded m/z column gets
        // byte-stream split unless the caller chose an encoding for it. Centroid m/z differences are
        // high-cardinality floats, so the dictionary overflows and falls back to PLAIN; split byte
        // planes are exact and smaller (LTQ XL centroids: 23.5 → 18.4 MB of m/z). The profile data
        // facet keeps the writer's default: regularly spaced deltas there can favour the dictionary.
        let mut peak_batch_config = write_batch_config;
        if peak_batch_config.data_encodings.mz_values == crate::writer::ColumnEncoding::Writer {
            peak_batch_config.data_encodings.mz_values = crate::writer::ColumnEncoding::ByteStreamSplit;
        }
        let peak_data_props = Self::spectrum_data_writer_props(
            &peak_buffer,
            peak_buffer.index_path(),
            shuffle_mz,
            peak_buffer.chunking_strategy(),
            compression,
            peak_batch_config,
            peak_encrytion_props,
        );

        let peak_writer = ArrowWriter::try_new_with_options(
            stream,
            peak_buffer.schema().clone(),
            ArrowWriterOptions::new().with_properties(crate::writer::unbounded_rows(peak_data_props.clone())),
        )?;

        // The peak facet is ~95% of the output bytes; its Arrow-encode + zstd is single-threaded and,
        // on the timsTOF ims-compact path, the entire conversion wall. Encode its row groups across
        // cores by default (byte-identical to serial — same 1_048_576-row boundaries, same encodings;
        // see `mini_peak`). Opt out with MZPC_PARALLEL_ENCODE=0. Encrypted facets stay serial: page
        // nonces would defeat both determinism and the byte-identity guarantee.
        let parallel = !is_encrypted
            && std::env::var("MZPC_PARALLEL_ENCODE")
                .map(|v| v != "0" && !v.is_empty())
                .unwrap_or(true);

        // DELIBERATE DEVIATION (see `row_group`): row groups end at the byte cap as well as the row cap.
        let max_row_group_bytes = row_group_max_bytes(write_batch_config.row_group_bytes);
        if parallel {
            let schema = peak_buffer.schema().clone();
            let (file_writer, factory) = peak_writer.into_serialized_writer()?;
            // Both backends cut row groups from `peak_data_props` (the properties `file_writer` was
            // built with), so their boundaries — and bytes — are the same.
            Ok(MiniPeakWriterType::new_parallel(
                file_writer,
                factory,
                schema,
                peak_buffer,
                buffer_size,
                peak_data_props,
                max_row_group_bytes,
            ))
        } else {
            Ok(MiniPeakWriterType::new(
                peak_writer,
                peak_buffer,
                buffer_size,
                peak_data_props,
                max_row_group_bytes,
            ))
        }
    }

    /// Generate the [`WriterProperties`] for the the spectrum metadata file, based upon
    /// the provided schema.
    ///
    /// This currently uses a constant Zstd compression level ([`METADATA_ZSTD_LEVEL`]).
    fn spectrum_metadata_writer_props(
        metadata_fields: &SchemaRef,
        encryption_properties: Option<Arc<FileEncryptionProperties>>,
    ) -> WriterProperties {
        let parquet_schema = Arc::new(
            ArrowSchemaConverter::new()
                .convert(metadata_fields)
                .unwrap(),
        );

        let mut sorted = Vec::new();
        for (i, c) in parquet_schema.columns().iter().enumerate() {
            match c.path().string().as_ref() {
                "spectrum.index" => {
                    sorted.push(SortingColumn {
                        column_idx: i as i32,
                        descending: false,
                        nulls_first: false,
                    });
                }
                _ => {}
            }
        }

        let mut builder = WriterProperties::builder()
            .set_compression(parquet::basic::Compression::ZSTD(
                ZstdLevel::try_new(METADATA_ZSTD_LEVEL).unwrap(),
            ))
            .set_dictionary_enabled(true)
            .set_sorting_columns(Some(sorted))
            .set_column_bloom_filter_enabled("spectrum.id".into(), true)
            .set_writer_version(DATA_PAGE_WRITER_VERSION)
            .set_statistics_enabled(EnabledStatistics::Page);

        for c in parquet_schema.columns().iter() {
            let integer = matches!(
                c.physical_type(),
                parquet::basic::Type::INT32 | parquet::basic::Type::INT64
            );
            if c.name().ends_with("index") && integer {
                // DELIBERATE DEVIATION (mzPeakConverter, size policy): the global dictionary takes
                // precedence over a column encoding (the same precedence the data facets' `_index`
                // rule works around), so upstream's DELTA_BINARY_PACKED request was only the
                // fallback and every index column shipped as a dictionary of nearly all-distinct
                // values (60-400 kB per column; delta-packed about 250 B).
                builder = builder
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::DELTA_BINARY_PACKED);
            } else if c.name().ends_with("index") {
                builder =
                    builder.set_column_encoding(c.path().clone(), Encoding::DELTA_BINARY_PACKED);
            }
            if matches!(
                c.physical_type(),
                parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT
            ) {
                // DELIBERATE DEVIATION (mzPeakConverter, size policy): a metadata float (time,
                // observed m/z bounds, base peak, TIC, selected-ion m/z, isolation target) is nearly
                // always distinct per row, so a dictionary stores the values a second time.
                // Byte-stream split without the dictionary is 30-55 % smaller on those columns
                // (values identical).
                builder = builder
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
        }

        if let Some(encryption_props) = encryption_properties {
            builder = builder.with_file_encryption_properties(encryption_props);
        }
        builder.build()
    }

    /// Generate the [`WriterProperties`] for a generic data arrays file, based upon
    /// the provided schema and caller configuration.
    ///
    /// If `use_chunked_encoding` is enabled, it can have far-reaching effects on all other
    /// parameters.
    fn generic_data_writer_props(
        data_buffer: &impl ArrayBufferWriter,
        index_path: String,
        use_chunked_encoding: Option<&ChunkingStrategy>,
        compression: Compression,
        byte_shuffle_needles: &[&str],
        encryption_properties: Option<Arc<FileEncryptionProperties>>,
    ) -> WriterProperties {
        let parquet_schema = Arc::new(
            ArrowSchemaConverter::new()
                .convert(data_buffer.schema())
                .unwrap(),
        );

        let mut sorted = Vec::new();
        for (i, c) in parquet_schema.columns().iter().enumerate() {
            match c.path().string().as_ref() {
                x if x == index_path => {
                    sorted.push(SortingColumn {
                        column_idx: i as i32,
                        descending: false,
                        nulls_first: false,
                    });
                }
                _ => {}
            }
        }

        let mut data_props = WriterProperties::builder()
            .set_compression(compression)
            .set_dictionary_enabled(true)
            .set_sorting_columns(Some(sorted))
            .set_column_encoding(index_path.clone().into(), Encoding::DELTA_BINARY_PACKED)
            .set_column_bloom_filter_enabled(index_path.clone().into(), true)
            .set_writer_version(DATA_PAGE_WRITER_VERSION)
            .set_statistics_enabled(EnabledStatistics::Page);

        if use_chunked_encoding.is_some() {
            data_props = data_props.set_max_row_group_row_count(Some(1024 * 100))
        }

        for c in parquet_schema.columns().iter() {
            let colpath = c.path().to_string();
            if byte_shuffle_needles.iter().any(|s| colpath.contains(s))
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT
                )
            {
                log::debug!("{}: shuffling", c.path());
                data_props =
                    data_props.set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT)
                              .set_column_dictionary_enabled(c.path().clone(), false);
            }
            if colpath.contains("intensity") && matches!(c.physical_type(), parquet::basic::Type::INT32) {
                data_props =
                    data_props.set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT)
                              .set_column_dictionary_enabled(c.path().clone(), false);
            }
            if colpath.contains("_grid") && colpath.contains("indices") {
                data_props =
                    data_props.set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
                data_props = data_props.set_column_dictionary_enabled(c.path().clone(), false)
            }
            if colpath.contains("ion_mobility") {
                log::debug!(
                    "{}: ion mobility detected, increasing dictionary size",
                    c.path()
                );
                data_props = data_props
                    .set_dictionary_page_size_limit(DEFAULT_DICTIONARY_PAGE_SIZE_LIMIT * 2);
            }
            if (c.name() == "intensity"
                || c.name() == "tof"
                || c.path().string().ends_with("intensity.list.item")
                || c.path().string().ends_with("tof_chunk_values.list.item"))
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE
                        | parquet::basic::Type::FLOAT
                        | parquet::basic::Type::INT32
                        | parquet::basic::Type::INT64
                )
            {
                log::debug!("{}: byte-stream-split", c.path());
                // MS intensities (detector counts / peak areas) are integer-valued or similar-
                // magnitude floats whose byte planes are highly redundant, so byte-stream-split +
                // zstd beats dictionary encoding (measured: SBA415 −4%, SWATH −13%). The integer TOF
                // axis has the same byte-plane redundancy (its high bytes are near-constant across a
                // frame), so byte-stream-split beats delta-packing there too. Disable the dictionary
                // for these columns so the BSS encoding actually applies.
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
            if c.name().ends_with("_index") {
                log::debug!("{}: delta binary packing", c.path());
                // Dictionary encoding is enabled globally and TAKES PRECEDENCE over an explicit
                // column encoding — so a high-cardinality monotone index (e.g. a `tof_index` TOF
                // grid with ~10^6 distinct values) would silently fall back to a useless dictionary
                // (~2.3 B/value) instead of delta-packing (~0.2 B/value). Disable the dictionary for
                // `_index` columns so the requested DELTA_BINARY_PACKED actually applies.
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::DELTA_BINARY_PACKED);
            }
        }

        if let Some(encryption_props) = encryption_properties {
            data_props = data_props.with_file_encryption_properties(encryption_props);
        }
        data_props.build()
    }

    /// Generate the [`WriterProperties`] for the chromatogram signal data file, based upon
    /// the provided schema and caller configuration.
    ///
    /// If `use_chunked_encoding` is enabled, it can have far-reaching effects on all other
    /// parameters.
    fn chromatogram_data_writer_props(
        data_buffer: &impl ArrayBufferWriter,
        index_path: String,
        use_chunked_encoding: Option<&ChunkingStrategy>,
        compression: Compression,
        encryption_properties: Option<Arc<FileEncryptionProperties>>,
    ) -> WriterProperties {
        Self::generic_data_writer_props(
            data_buffer,
            index_path,
            use_chunked_encoding,
            compression,
            &["_time", ".time"],
            encryption_properties,
        )
    }

    /// Generate the [`WriterProperties`] for the spectrum signal data file, based upon
    /// the provided schema and caller configuration.
    ///
    /// If `use_chunked_encoding` is enabled, it can have far-reaching effects on all other
    /// parameters.
    ///
    /// If an `ion_mobility` array is detected based upon column name, it will increase
    /// the dictionary page size.
    fn spectrum_data_writer_props(
        data_buffer: &impl ArrayBufferWriter,
        index_path: String,
        shuffle_mz: bool,
        use_chunked_encoding: Option<&ChunkingStrategy>,
        compression: Compression,
        write_batch_config: WriteBatchConfig,
        encryption_properties: Option<Arc<FileEncryptionProperties>>,
    ) -> WriterProperties {
        let parquet_schema = Arc::new(
            ArrowSchemaConverter::new()
                .convert(data_buffer.schema())
                .unwrap_or_else(|e| {
                    panic!(
                        "Failed to convert {:?} to a schema: {e}",
                        data_buffer.schema()
                    )
                }),
        );

        let mut sorted = Vec::new();
        for (i, c) in parquet_schema.columns().iter().enumerate() {
            match c.path().string().as_ref() {
                x if x == index_path => {
                    sorted.push(SortingColumn {
                        column_idx: i as i32,
                        descending: false,
                        nulls_first: false,
                    });
                }
                _ => {}
            }
        }

        let max_row_group_size = write_batch_config
            .row_group_size
            // parquet 59 renamed DEFAULT_MAX_ROW_GROUP_SIZE → DEFAULT_MAX_ROW_GROUP_ROW_COUNT
            // (same value, 1024*1024). The parallel peak encoder cuts row groups at exactly this
            // count, so the value must stay 1,048,576 for its byte-identity guarantee to hold.
            // DELIBERATE DEVIATION (mzPeakConverter): `$MZPC_ROW_GROUP_ROWS` (`--row-group-rows`)
            // sets the row cap of every spectrum signal facet when the caller configured none.
            .or_else(|| {
                std::env::var("MZPC_ROW_GROUP_ROWS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0)
            })
            .unwrap_or(parquet::file::properties::DEFAULT_MAX_ROW_GROUP_ROW_COUNT);
        let data_page_size = write_batch_config
            .page_size
            .unwrap_or(parquet::file::properties::DEFAULT_PAGE_SIZE);
        let write_batch_size = write_batch_config
            .write_batch_size
            .unwrap_or(parquet::file::properties::DEFAULT_WRITE_BATCH_SIZE);

        let mut data_props = WriterProperties::builder()
            .set_compression(compression)
            .set_dictionary_enabled(true)
            .set_sorting_columns(Some(sorted))
            .set_column_encoding(index_path.clone().into(), Encoding::DELTA_BINARY_PACKED)
            .set_column_bloom_filter_enabled(index_path.clone().into(), true)
            .set_writer_version(DATA_PAGE_WRITER_VERSION)
            .set_statistics_enabled(EnabledStatistics::Page)
            .set_write_batch_size(write_batch_size);

        if use_chunked_encoding.is_some() {
            // DELIBERATE DEVIATION (mzPeakConverter, size policy): a chunk facet's pages are the
            // whole page size (parquet's 1 MiB unless the caller sets one), not a quarter of it —
            // the spec's own recommendation, and 0.3-5.7 % smaller on the facets measured at zstd 3
            // (fewer pages, each compressing better). Columns that keep a dictionary are the
            // exception and stay at a quarter page (set after the column rules below): on
            // bit-packed dictionary indices a 1 MiB page compresses worse than 256 KiB (imzML delta
            // m/z +2.5 % of the archive).
            data_props = data_props
                .set_max_row_group_row_count(Some(max_row_group_size))
                .set_data_page_size_limit(data_page_size);
        } else {
            data_props = data_props
                .set_max_row_group_row_count(Some(max_row_group_size))
                .set_data_page_row_count_limit(data_page_size);
        }

        // DELIBERATE DEVIATION (mzPeakConverter, wave 4): whether this is a GRID chunk facet, one
        // with an `mz_grid` column beside `mz_chunk_values` (see the rule for that column below).
        let mz_grid_facet = parquet_schema
            .columns()
            .iter()
            .any(|c| c.path().parts().iter().any(|part| part == "mz_grid"));

        for c in parquet_schema.columns().iter() {
            let colpath = c.path().to_string();
            if (colpath.contains("_mz_") || colpath.contains(".mz"))
                && shuffle_mz
                && use_chunked_encoding.is_none()
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT
                )
            {
                log::debug!("{}: shuffling", c.path());
                // Float m/z in a POINT facet: the flat column the SciEX grid lane keeps its off-lattice
                // f64 minority in, the m/z-lattice fallback, `--layout point`. The global dictionary
                // takes precedence over an explicit encoding (see the `_index` rule below), so without
                // disabling it BYTE_STREAM_SPLIT was only the fallback and the column shipped
                // dictionary-encoded. Measured with zstd, values bit-identical: −22 % / −25 % on the
                // m/z of the densest native SciEX row groups, −25 % to −48 % on point-layout
                // mzML/Thermo m/z. Chunk facets are outside this rule; their bounds have their own
                // below.
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
            if colpath.contains("ion_mobility") {
                log::debug!(
                    "{}: ion mobility detected, increasing dictionary size",
                    c.path()
                );
                data_props = data_props
                    .set_dictionary_page_size_limit(DEFAULT_DICTIONARY_PAGE_SIZE_LIMIT * 2);
            }
            let colpath = c.path().string();
            if (c.name() == "intensity"
                || c.name() == "tof"
                || colpath.ends_with("intensity.list.item")
                || colpath.ends_with("tof_chunk_values.list.item")
                || (colpath.contains("_grid") && colpath.contains("indices")))
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE
                        | parquet::basic::Type::FLOAT
                        | parquet::basic::Type::INT32
                        | parquet::basic::Type::INT64
                )
            {
                log::debug!("{}: byte-stream-split", c.path());
                // MS intensities (detector counts / peak areas) are integer-valued or similar-
                // magnitude floats whose byte planes are highly redundant, so byte-stream-split +
                // zstd beats dictionary encoding (measured: SBA415 −4%, SWATH −13%). Integer axes —
                // the TOF column, and a grid's `[first, deltas…]` index list — have the same
                // byte-plane redundancy, so BSS beats delta-packing there too (grid indices: BSS
                // −9.6 % vs dictionary, DELTA_BINARY_PACKED +21 %, measured on PXD059079 2485).
                // Dictionary encoding is enabled globally and takes precedence over a column
                // encoding, so it is disabled for these columns explicitly.
                // DELIBERATE DEVIATION from upstream, which requests DELTA for grid indices but leaves
                // the dictionary on (so its files are RLE_DICTIONARY throughout).
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
            if (colpath.ends_with("_chunk_start") || colpath.ends_with("_chunk_end"))
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT
                )
            {
                log::debug!("{}: byte-stream-split", c.path());
                // DELIBERATE DEVIATION from upstream, which leaves a chunk's bounds to the global
                // dictionary. On an LC-MS run a chunk's first and last m/z are nearly all distinct,
                // so the dictionary holds the values over again, and every row group pays its own:
                // once row groups were bounded by bytes as well as rows, a Lumos peak facet went
                // from 1 to 4 groups, its two bound columns grew by 21 % each and the facet by
                // 1.2 %. Byte-stream-split without the dictionary, the bounds are 23-38 % smaller
                // than with it, that Lumos facet 2.3 % (MFA381's peak facet 3.2 %, PXD059079 2485's
                // grid facet 0.6 %, values identical); plain without the dictionary saves 57-83 %
                // of what this saves. A facet whose bounds repeat grows (re-measured against
                // 0.16.0 after the corpus audit of 0.17.0-rc.1, values identical): QC01's centroid
                // facet +0.06 % (bounds +25-27 %), the ltpmsi-chilli imaging run +0.16 % (169 MB
                // in 7 groups, bounds +55-57 %), and most on a small one: pwiz's ImsSynth_Chrom
                // profile facet, 291 KB in 7,341 chunk rows, +1.67 % (bounds +25 % and +103 %).
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
            if mz_grid_facet
                && colpath.ends_with("mz_chunk_values.list.item")
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT
                )
            {
                log::debug!("{}: byte-stream-split (grid facet)", c.path());
                // DELIBERATE DEVIATION from upstream, which leaves the values column to the global
                // dictionary. In a GRID facet a grid row's values are null, so the column holds
                // only the rows that are not on a grid: raw (`MS:1000576`) f64 m/z, a whole
                // off-lattice spectrum each on the one-chunk-per-spectrum lanes, and nearly all
                // distinct. Raw and nothing else: a facet has an `mz_grid` column exactly when
                // its chunking strategy is `Grid`, and that strategy writes a float m/z slice it
                // has no grid for with `ChunkingStrategy::basic` (`ArrowArrayChunk::build`), never
                // as delta differences; the fitted-lattice lane's peaks facet is such a facet too.
                // The dictionary then holds the values over again until it overflows, and every
                // byte-capped row group pays its own: on the native SciEX facet of
                // PXD011326 (27.5 million off-lattice f64 m/z, 99.94 % distinct) the column was
                // 233.8 MB, about 101 MB of it dictionary pages, and the facet grew 0.8 % when the
                // byte cap doubled its row groups (corpus audit of 0.17.0-rc.1). Byte-stream-split
                // without the dictionary, as the chunk bounds above. A chunk facet WITHOUT a grid
                // column (delta or numpress m/z) keeps the dictionary: its values are differences,
                // and that default is not this rule's to change.
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
            if colpath.contains("_grid.parameters")
                && matches!(
                    c.physical_type(),
                    parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT
                )
            {
                // DELIBERATE DEVIATION (mzPeakConverter, size policy): a grid's coefficients
                // (`<axis>_grid.parameters`) are f64 values that differ per chunk, so the global
                // dictionary holds them a second time (SWATH: 981 kB of dictionary pages in a
                // 1.25 MB column). Byte-stream split without the dictionary.
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::BYTE_STREAM_SPLIT);
            }
            if colpath.ends_with("_index") {
                log::debug!("{}: delta binary packing", c.path());
                // Dictionary encoding is enabled globally and TAKES PRECEDENCE over an explicit
                // column encoding — so a high-cardinality monotone index (e.g. a `tof_index` TOF
                // grid with ~10^6 distinct values) would silently fall back to a useless dictionary
                // (~2.3 B/value) instead of delta-packing (~0.2 B/value). Disable the dictionary for
                // `_index` columns so the requested DELTA_BINARY_PACKED actually applies.
                data_props = data_props
                    .set_column_dictionary_enabled(c.path().clone(), false)
                    .set_column_encoding(c.path().clone(), Encoding::DELTA_BINARY_PACKED);
            }
            // The caller's per-role overrides win over every rule above.
            let overrides = write_batch_config.data_encodings;
            let role = if colpath.contains("_grid.parameters") {
                // A grid's coefficients are not the role's values (size policy, above).
                ColumnEncoding::Writer
            } else if c.name() == "intensity" || colpath.ends_with("intensity.list.item") {
                overrides.intensity
            } else if colpath.contains("ion_mobility") {
                overrides.ion_mobility
            } else if colpath.ends_with("mz_chunk_values.list.item") {
                overrides.mz_values
            } else {
                ColumnEncoding::Writer
            };
            let (dictionary, encoding) = match role {
                ColumnEncoding::Writer => continue,
                ColumnEncoding::Dictionary => (true, Encoding::PLAIN),
                ColumnEncoding::ByteStreamSplit => (false, Encoding::BYTE_STREAM_SPLIT),
                ColumnEncoding::Plain => (false, Encoding::PLAIN),
            };
            data_props = data_props
                .set_column_dictionary_enabled(c.path().clone(), dictionary)
                .set_column_encoding(c.path().clone(), encoding);
        }

        // DELIBERATE DEVIATION (mzPeakConverter, size policy): on a chunk facet, a column that kept
        // its dictionary after every rule and override above keeps the quarter page (see the page
        // size rule above).
        if use_chunked_encoding.is_some() {
            let decided = data_props.clone().build();
            for c in parquet_schema.columns().iter() {
                if decided.dictionary_enabled(c.path()) {
                    data_props = data_props
                        .set_column_data_page_size_limit(c.path().clone(), data_page_size / 4);
                }
            }
        }

        if let Some(encryption_props) = encryption_properties {
            data_props = data_props.with_file_encryption_properties(encryption_props)
        }

        data_props.build()
    }
}
