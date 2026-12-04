use std::{
    borrow::Cow,
    collections::HashMap,
    fs, io,
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayRef, AsArray, UInt64Array},
    datatypes::{DataType, Float32Type, Float64Type},
};

use identity_hash::BuildIdentityHasher;
use mzdata::{
    curie,
    io::{DetailLevel, OffsetIndex},
    meta::MSDataFileMetadata,
    params::{CURIE, Unit},
    prelude::*,
    spectrum::{
        ArrayType, BinaryArrayMap, Chromatogram, ChromatogramDescription, ChromatogramType,
        DataArray, MultiLayerSpectrum, PeakDataLevel, SignalContinuity, SpectrumDescription,
        bindata::BuildFromArrayMap,
    },
};
use mzpeaks::{
    CentroidPeak, DeconvolutedCentroidLike, DeconvolutedPeak, coordinate::SimpleInterval,
};

use parquet::{
    arrow::{
        ProjectionMask,
        arrow_reader::{
            ArrowPredicateFn, ArrowReaderBuilder, ParquetRecordBatchReader,
            ParquetRecordBatchReaderBuilder, RowFilter, RowSelection,
        },
    },
    file::reader::ChunkReader,
};

use crate::{
    BufferContext,
    archive::{
        ArchiveReader, ArchiveSource, DataKind, DirectorySource, DispatchArchiveSource, EntityType,
        FileEntry, SplittingZipArchiveSource, ZipArchiveBytesSource,
    },
    reader::{
        chunk::ChunkDataReader,
        index::{
            BasicQueryIndex, ChromatogramQueryIndex, PageQuery, QueryIndex, SpanDynNumeric,
            SpectrumDataIndex, SpectrumMetadataIndex, SpectrumMetadataIndexLike,
            WavelengthSpectrumIndex,
        },
        metadata::{
            AuxiliaryArrayCountDecoder, ChromatogramMetadataDecoder,
            ChromatogramMetadataQuerySource, ChromatogramMetadataReader, PeakInfoDecoder,
            ReaderFacetMetadataLike, SpectrumMetadataDecoder, SpectrumMetadataFacet,
            SpectrumMetadataQuerySource, SpectrumMetadataReader, TimeEncodedSeriesDecoder,
            TimeIndexDecoder, WavelengthSpectrumMetadataFacet,
        },
        point::PointDataReader,
        visitor::AuxiliaryArrayVisitor,
    },
};

mod chunk;
mod metadata;
mod point;

pub(crate) mod cache;
#[allow(unused)]
pub(crate) use cache::{CacheBuffer, DataCacheBlock, DataCacheFrontend};
pub(crate) mod utils;

pub use utils::{BatchIterator, IntoQueryRange, MaskSet};

pub mod index;
pub mod visitor;

#[cfg(feature = "async")]
mod object_store_async;

pub use metadata::ReaderMetadata;
use point::PointDataArrayReader;

/// Express a preference for loading profile data, centroid data, or both, when the option
/// is available.
#[derive(Debug, Default, Clone, Copy, Hash)]
pub enum SignalLoadingPreference {
    /// Prefer loading the profile-mode or "continuous" representation of the data
    #[default]
    Profiles,
    /// Prefer loading the centroided peak list representation of the data
    Centroids,
    /// Load both representations of the data
    ProfilesAndCentroids,
}

impl SignalLoadingPreference {
    pub const fn profiles(&self) -> bool {
        matches!(self, Self::Profiles | Self::ProfilesAndCentroids)
    }

    pub const fn centroids(&self) -> bool {
        matches!(self, Self::Centroids | Self::ProfilesAndCentroids)
    }
}

/// A reader for mzPeak files, abstract over the source type.
pub struct MzPeakReaderTypeOfSource<
    T: ArchiveSource = SplittingZipArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap = CentroidPeak,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap = DeconvolutedPeak,
> {
    path: Option<PathBuf>,
    handle: ArchiveReader<T>,
    index: usize,
    detail_level: DetailLevel,
    pub metadata: ReaderMetadata,
    pub query_indices: QueryIndex,
    prefer_spectra_peaks: SignalLoadingPreference,
    spectrum_metadata_cache: Option<Arc<Vec<SpectrumDescription>>>,
    wavelength_spectrum_metadata_cache: Option<Arc<Vec<SpectrumDescription>>>,
    spectrum_metadata_prefetch: HashMap<u64, SpectrumDescription>,
    chromatogram_metadata_cache: Option<Vec<ChromatogramDescription>>,
    spectrum_data_cache: CacheBuffer,
    spectrum_peak_cache: CacheBuffer,
    _t: PhantomData<(C, D)>,
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> ChromatogramSource for MzPeakReaderTypeOfSource<T, C, D>
{
    // VENDORED PATCH (mzPeakConverter audit #4): only stored chromatograms are served here. The
    // TIC/BPC the spectrum table implies are `encoded_tic` / `encoded_bpc`, never invented entities
    // of an archive whose chromatogram facet is empty or absent.
    fn get_chromatogram_by_id(&mut self, id: &str) -> Option<Chromatogram> {
        self.get_chromatogram_by_id(id)
    }

    fn get_chromatogram_by_index(&mut self, index: usize) -> Option<Chromatogram> {
        self.get_chromatogram(index)
    }

    fn count_chromatograms(&self) -> usize {
        self.handle
            .chromatograms_metadata()
            .map(|v| {
                v.metadata()
                    .row_groups()
                    .iter()
                    .map(|rg| rg.num_rows())
                    .sum::<i64>() as usize
            })
            .unwrap_or(0)
    }
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> ExactSizeIterator for MzPeakReaderTypeOfSource<T, C, D>
{
    fn len(&self) -> usize {
        self.len()
    }
}

/// [`MzPeakReaderType`] implements the [`Iterator`] trait, but the first time `next` is called
/// will call [`MzPeakReaderType::load_all_spectrum_metadata`], which may produce a brief delay
/// before the first spectrum is produced.
impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> Iterator for MzPeakReaderTypeOfSource<T, C, D>
{
    type Item = MultiLayerSpectrum<C, D>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.spectrum_metadata_cache.is_none() {
            self.load_all_spectrum_metadata().ok()?;
        }
        if self.index >= self.len() {
            return None;
        }
        let x = self.get_spectrum(self.index);
        self.index += 1;
        x
    }
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> SpectrumSource<C, D> for MzPeakReaderTypeOfSource<T, C, D>
{
    fn reset(&mut self) {
        self.index = 0;
    }

    fn detail_level(&self) -> &mzdata::io::DetailLevel {
        &self.detail_level
    }

    fn set_detail_level(&mut self, detail_level: mzdata::io::DetailLevel) {
        self.detail_level = detail_level
    }

    fn get_spectrum_by_id(&mut self, id: &str) -> Option<MultiLayerSpectrum<C, D>> {
        let description = self.get_spectrum_metadata_by_id(id).ok()??;
        // Delegate to the by-INDEX path once the index is known. This used to call
        // `get_spectrum_arrays` unconditionally, which reads only the `spectra_data` facet -- so a
        // centroid-only archive (every peak in `spectra_peaks`, `number_of_data_points` null)
        // returned an EMPTY spectrum through this API while the same spectrum read fine by index.
        // Going through the by-index path also picks up the loading preference and the per-spectrum
        // TOF-grid reconstruction, which this branch never applied.
        if self.detail_level == DetailLevel::Full {
            return self.get_spectrum_by_index(description.index);
        }
        Some(MultiLayerSpectrum::from_arrays_and_description(
            BinaryArrayMap::new(),
            description,
        ))
    }

    fn get_spectrum_by_index(&mut self, index: usize) -> Option<MultiLayerSpectrum<C, D>> {
        self.get_spectrum(index)
    }

    fn get_index(&self) -> &OffsetIndex {
        &self.metadata.spectra.id_index
    }

    fn set_index(&mut self, index: OffsetIndex) {
        self.metadata.spectra.id_index = index;
    }

    fn iter(&mut self) -> mzdata::io::SpectrumIterator<'_, C, D, MultiLayerSpectrum<C, D>, Self>
    where
        Self: Sized,
    {
        if let Err(e) = self.load_all_spectrum_metadata() {
            log::error!("Failed to eagerly load spectrum metadata: {e}")
        }
        mzdata::io::SpectrumIterator::new(self)
    }
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> RandomAccessSpectrumIterator<C, D> for MzPeakReaderTypeOfSource<T, C, D>
{
    fn start_from_id(&mut self, id: &str) -> Result<&mut Self, SpectrumAccessError> {
        let s = self
            .get_spectrum_metadata_by_id(id)
            .map_err(|e| SpectrumAccessError::IOError(Some(e)))?
            .ok_or_else(|| SpectrumAccessError::SpectrumIdNotFound(id.to_string()))?;
        self.index = s.index;
        Ok(self)
    }

    fn start_from_index(&mut self, index: usize) -> Result<&mut Self, SpectrumAccessError> {
        if index >= self.len() {
            return Err(SpectrumAccessError::SpectrumIndexNotFound(index));
        }
        self.index = index;
        Ok(self)
    }

    fn start_from_time(&mut self, time: f64) -> Result<&mut Self, SpectrumAccessError> {
        let dl = *self.detail_level();
        self.set_detail_level(DetailLevel::MetadataOnly);
        if let Some(spec) = self.get_spectrum_by_time(time) {
            self.index = spec.index();
            self.set_detail_level(dl);
            Ok(self)
        } else {
            self.set_detail_level(dl);
            Err(SpectrumAccessError::SpectrumNotFound)
        }
    }
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> MSDataFileMetadata for MzPeakReaderTypeOfSource<T, C, D>
{
    mzdata::delegate_impl_metadata_trait!(metadata);
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> PointDataArrayReader for MzPeakReaderTypeOfSource<T, C, D>
{
}

impl<
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> MzPeakReaderTypeOfSource<T, C, D>
{
    /// Open an mzPeak archive found at a specified path
    pub fn new<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let path: PathBuf = path.as_ref().into();
        let handle = ArchiveReader::<T>::from_path(path.clone())?;
        let this = Self::from_archive_reader(handle, Some(path))?;

        Ok(this)
    }

    /// Set the size of the spectrum data cache.
    ///
    /// The larger this cache is, the more *regions* of the spectrum index space that will be fast to re-visit.
    pub fn set_spectrum_row_group_cache_size(&mut self, max_size: usize) {
        self.spectrum_data_cache = CacheBuffer::with_max_size(max_size);
    }

    /// Create a new mzPeak reader from an [`ArchiveReader`].
    ///
    /// A [`PathBuf`] may optionally provide a location on the file system that would otherwise be unavailable.
    pub fn from_archive_reader(
        mut handle: ArchiveReader<T>,
        path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let (metadata, query_indices) = Self::load_indices_from(&mut handle)?;

        let mut this = Self {
            path,
            index: 0,
            detail_level: DetailLevel::Full,
            handle,
            prefer_spectra_peaks: SignalLoadingPreference::default(),
            metadata,
            query_indices,
            spectrum_metadata_cache: None,
            wavelength_spectrum_metadata_cache: None,
            spectrum_metadata_prefetch: HashMap::new(),
            chromatogram_metadata_cache: None,
            spectrum_data_cache: Default::default(),
            spectrum_peak_cache: Default::default(),
            _t: Default::default(),
        };

        this.load_delta_models()
            .inspect_err(|e| log::debug!("Failed to load spectrum delta model: {e}"))
            .unwrap_or_default();
        this.metadata.spectra.auxiliary_array_counts = this
            .load_spectrum_auxiliary_array_count()
            .inspect_err(|e| {
                log::debug!("Failed to load spectrum auxiliary array information: {e}")
            })
            .unwrap_or_default();
        this.metadata.chromatograms.auxiliary_array_counts = this
            .load_chromatogram_auxiliary_array_count()
            .inspect_err(|e| {
                log::debug!("Failed to load chromatogram auxiliary array information: {e}")
            })
            .unwrap_or_default();

        if let Ok(c) = this.load_wavelength_spectrum_auxiliary_array_count() {
            if let Some(meta) = this.metadata.wavelength_spectra.as_mut() {
                meta.auxiliary_array_counts = c;
            }
        }
        Ok(this)
    }

    /// Access the saved file index which classifies the files in the archive
    pub fn file_index(&self) -> &crate::archive::FileIndex {
        self.handle.file_index()
    }

    /// Get the list of file names in the archive. This may exceed what is in the file index
    pub fn list_all_files_in_archive(&self) -> &[String] {
        self.handle.list_files()
    }

    /// Open a file stream by it's name
    pub fn open_stream(&self, name: &str) -> Result<<T as ArchiveSource>::File, io::Error> {
        self.handle.open_stream(name)
    }

    /// Check if all the entries in the archive match their checksums.
    ///
    /// ## Returns
    /// - The main status flag: `Some` if all entries have a checksum recorded. `None` otherwise.
    /// - Each failed entry and its computed checksum if it was resolved, None otherwise.
    pub fn check_archive_integrity(
        &self,
    ) -> io::Result<(Option<bool>, Vec<(FileEntry, Option<String>)>)> {
        self.handle.check_archive_integrity()
    }

    /// Open a [`ParquetRecordBatchReaderBuilder`] by it's name
    pub fn open_parquet(
        &self,
        name: &str,
    ) -> Result<ParquetRecordBatchReaderBuilder<<T as ArchiveSource>::File>, io::Error> {
        let stream = self.handle.open_stream(name)?;
        let builder = ArrowReaderBuilder::try_new(stream).map_err(|e| io::Error::other(e))?;
        Ok(builder)
    }

    /// Open a [`ParquetRecordBatchReaderBuilder`] by it's [`EntityType`] and [`DataKind`]
    pub fn open_parquet_entry(
        &self,
        entity_type: &EntityType,
        data_kind: &DataKind,
    ) -> Result<ParquetRecordBatchReaderBuilder<<T as ArchiveSource>::File>, io::Error> {
        self.handle.read_entry(entity_type, data_kind)
    }

    /// Load the descriptive metadata for all spectra
    ///
    /// This method caches the data after its first use.
    pub fn load_all_spectrum_metadata(&mut self) -> io::Result<Option<&[SpectrumDescription]>> {
        if self.spectrum_metadata_cache.is_none() {
            self.spectrum_metadata_cache = Some(
                self.load_all_spectrum_metadata_impl()
                    .inspect_err(|e| log::error!("Failed to load spectrum metadata cache: {e}"))?,
            );
        }
        Ok(self.spectrum_metadata_cache.as_deref().map(|v| &**v))
    }

    /// Load the descriptive metadata for all chromatograms
    ///
    /// This method caches the data after its first use.
    pub fn load_all_chromatogram_metadata(
        &mut self,
    ) -> io::Result<Option<Cow<'_, [ChromatogramDescription]>>> {
        if !self.handle.has_entry(&EntityType::Chromatogram, &DataKind::Metadata) {
            return Ok(None);
        }
        if self.chromatogram_metadata_cache.is_none() {
            self.chromatogram_metadata_cache = Some(self.load_all_chromatgram_metadata_impl()?);
        }
        Ok(self.chromatogram_metadata_cache.as_deref().map(Cow::Borrowed))
    }

    /// Load the descriptive metadata for all wavelength spectra
    ///
    /// This method caches the data after its first use.
    pub fn load_all_wavelength_spectrum_metadata(
        &mut self,
    ) -> io::Result<Option<&[SpectrumDescription]>> {
        if self.wavelength_spectrum_metadata_cache.is_none() {
            self.wavelength_spectrum_metadata_cache = Some(
                self.load_all_wavelength_spectrum_metadata_impl()
                    .inspect_err(|e| {
                        log::error!("Failed to load wavelength spectrum metadata cache: {e}")
                    })?,
            );
        }
        Ok(self
            .wavelength_spectrum_metadata_cache
            .as_deref()
            .map(|v| &**v))
    }

    /// The location of the archive.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Load the various metadata, indices and reference data
    fn load_indices_from(
        handle: &mut ArchiveReader<T>,
    ) -> io::Result<(ReaderMetadata, QueryIndex)> {
        metadata::load_indices_from(handle)
    }

    /// Load the [`SpectrumDataCache`] row group or retrieve the current cache if it matches the request
    fn read_spectrum_data_cache(
        &mut self,
        row_group_index: usize,
        spectrum_index: u64,
    ) -> io::Result<&mut DataCacheBlock> {
        let cache_hit = self
            .spectrum_data_cache
            .contains(row_group_index, spectrum_index);

        if cache_hit {
            log::trace!("Spectrum data cache hit {row_group_index:?}:{spectrum_index}");
            Ok(self
                .spectrum_data_cache
                .get_mut(row_group_index, spectrum_index)
                .unwrap())
        } else {
            log::trace!("Spectrum data cache miss {row_group_index:?}:{spectrum_index}");
            if let Some(cache) =
                DataCacheBlock::load_data_for(self, row_group_index, spectrum_index)?
            {
                self.spectrum_data_cache.accept(cache);
                // Ok(self.spectrum_row_group_cache.as_mut().unwrap())
                Ok(self
                    .spectrum_data_cache
                    .get_mut(row_group_index, spectrum_index)
                    .unwrap())
            } else {
                Err(io::Error::other(format!(
                    "Failed to load data cache for {row_group_index:?} {spectrum_index}"
                )))
            }
        }
    }

    /// Read the complete data arrays for the spectrum at `index`
    pub fn get_spectrum_arrays(&mut self, index: u64) -> io::Result<Option<BinaryArrayMap>> {
        let mut out = self.get_spectrum_arrays_raw(index)?;
        // native-SCIEX per-spectrum sqrt-grid m/z — only when there is a grid array to reconstruct
        if let Some(arrays) = out.as_mut() {
            if self.metadata.spectrum_array_indices().iter().any(|v| {
                matches!(v.transform, Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof))
            }) {
                let params: Vec<_> = self
                    .get_spectrum_metadata(index)
                    .ok()
                    .flatten()
                    .map(|d| d.params().to_vec())
                    .unwrap_or_default();
                crate::reader::point::reconstruct_per_spectrum_grid_mz(
                    arrays,
                    &params,
                    self.metadata.spectrum_array_indices(),
                );
            }
        }
        Ok(out)
    }

    fn get_spectrum_arrays_raw(&mut self, index: u64) -> io::Result<Option<BinaryArrayMap>> {
        let delta_model = self.metadata.model_deltas_for(index as usize);
        let builder = self.handle.spectrum_data()?;

        let PageQuery {
            pages,
            row_group_indices,
        } = self.query_indices.query_pages(index);

        // If there is only one row group in the scan, take the fast path through the cache
        if row_group_indices.len() == 1 {
            let row_group_index = row_group_indices[0];
            let rg = self.read_spectrum_data_cache(row_group_index, index)?;
            let mut arrays = rg
                .slice_to_arrays_of(row_group_index, index, delta_model.as_ref())?
                .unwrap_or_default();
            for v in self.load_auxiliary_arrays_for_spectrum(index)? {
                arrays.add(v);
            }
            return Ok(Some(arrays));
        }

        if let SpectrumDataIndex::Chunk(query_index) = &self.query_indices.spectrum.data_index {
            log::trace!("Using chunk strategy for reading spectrum {index}");
            let mut arrays = ChunkDataReader::new(builder, BufferContext::Spectrum)
                .read_chunks_for(
                    index,
                    query_index,
                    &self.metadata.spectra.array_indices,
                    delta_model.as_ref(),
                    Some(PageQuery::new(row_group_indices, pages)),
                )?;
            for auxiliary in self.load_auxiliary_arrays_for_spectrum(index)? {
                arrays.add(auxiliary);
            }
            return Ok(Some(arrays));
        }

        let reader = PointDataReader(builder, BufferContext::Spectrum);
        let mut out = reader.read_points_of(
            index,
            self.query_indices.spectrum.data_index.as_point().unwrap(),
            &self.metadata.spectra.array_indices,
            delta_model.as_ref(),
        )?.unwrap_or_default();
        for auxiliary in self.load_auxiliary_arrays_for_spectrum(index)? {
            out.add(auxiliary);
        }
        Ok(Some(out))
    }

    pub fn get_spectrum_index_range_for_time_range(
        &self,
        time_range: SimpleInterval<f64>,
        ms_level_range: Option<SimpleInterval<u8>>,
    ) -> io::Result<(HashMap<u64, f64, BuildIdentityHasher<u64>>, MaskSet)> {
        let mut time_indexer = TimeIndexDecoder::new(time_range, ms_level_range);
        if let Some(cache) = self.spectrum_metadata_cache.as_ref() {
            time_indexer.from_descriptions(cache.as_slice());
            return Ok(time_indexer.finish());
        }

        let rows = self
            .query_indices
            .spectrum
            .time_index
            .row_selection_overlaps(&time_range);

        let has_ms_level_range = ms_level_range.is_some();
        let ms_level_range = ms_level_range.unwrap_or_default();
        let builder = self.handle.spectrum_metadata()?;

        let mut columns_for_predicate = vec![String::from("time")];

        if has_ms_level_range {
            if let Some(metadata_map) = self.metadata.spectra.primary_metadata_map() {
                if let Some(col) = metadata_map.find(curie!(MS:1000511)) {
                    let name = col.leaf().unwrap().to_string();
                    columns_for_predicate.push(name);
                } else {
                    return Err(io::Error::other("ms_level column not found"));
                }
            }
        }

        let predicate_mask = ProjectionMask::columns(
            builder.parquet_schema(),
            columns_for_predicate.iter().map(|s| s.as_str()),
        );

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let root = batch;
            let times = root.column_by_name("time").unwrap();
            if has_ms_level_range && columns_for_predicate.len() == 2 {
                let ms_levels = root
                    .column_by_name(columns_for_predicate.last().unwrap())
                    .unwrap();
                arrow::compute::and(
                    &time_range.contains_dy(times),
                    &ms_level_range.contains_dy(ms_levels),
                )
            } else {
                Ok(time_range.contains_dy(times))
            }
        });

        let proj = ProjectionMask::columns(builder.parquet_schema(), ["index", "time"]);

        let reader = builder
            .with_row_selection(rows)
            .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
            .with_projection(proj)
            .build()?;

        for batch in reader {
            let batch = batch.map_err(io::Error::other)?;
            time_indexer.decode_batch(batch)?;
        }

        Ok(time_indexer.finish())
    }

    /// Get the time dimension encoded in the spectrum metadata table
    pub fn spectrum_time_axis(&self) -> Option<ArrayRef> {
        let builder = self.handle.spectrum_metadata().ok()?;

        let schema = builder.parquet_schema();
        let i = schema.columns().iter().position(|c| c.name() == "time")?;

        let mask = ProjectionMask::leaves(schema, [i]);
        let mut reader = builder
            .with_projection(mask)
            .with_batch_size(usize::MAX)
            .build()
            .ok()?;

        let batch = reader.next()?;
        let arr = batch.ok()?.column(0).clone();
        if matches!(arr.data_type(), DataType::Float64) {
            return Some(arr);
        } else {
            return arrow::compute::cast(&arr, &DataType::Float64).ok();
        }
    }

    /// Read all signal data within the specified `time_range`, optionally constrained to `mz_range` m/z values and/or
    /// `ion_mobility_range` IM values. This operates **only** on the profile data. See [`Self::query_peaks`] to do the
    /// same operation on centroids.
    ///
    /// # Arguments
    /// - `time_range`: A time interval to select spectra from, or an index range that will be resolved to the same.
    /// - `mz_range`: An optional m/z range to filter within.
    /// - `ion_mobility_range`: An optional ion mobility range to filter within.
    /// - `ms_level_range`: An optional MS level to filter within
    ///
    /// # Returns
    /// - An iterator over record batches covering the spectrum data: `BatchIterator<'_>`.
    /// - A mapping from spectrum index to scan start time.
    pub fn extract_signal(
        &mut self,
        time_range: impl Into<IntoQueryRange>,
        mz_range: Option<SimpleInterval<f64>>,
        ion_mobility_range: Option<SimpleInterval<f64>>,
        ms_level_range: Option<SimpleInterval<u8>>,
    ) -> io::Result<(
        BatchIterator<'_>,
        HashMap<u64, f64, BuildIdentityHasher<u64>>,
    )> {
        self.ensure_grid_coefficients()?;
        let (time_index, index_range) = match time_range.into() {
            IntoQueryRange::TimeRange(time_range) => {
                self.get_spectrum_index_range_for_time_range(time_range, ms_level_range)?
            }
            IntoQueryRange::IndexRange(index_range) => {
                if let Some(time_axis) = self.spectrum_time_axis() {
                    let time_axis = time_axis.as_primitive::<Float64Type>();
                    let start = time_axis.value(index_range.start() as usize);
                    let end = time_axis.value(index_range.end() as usize);
                    self.get_spectrum_index_range_for_time_range(
                        SimpleInterval::new(start, end),
                        ms_level_range,
                    )?
                } else {
                    return Ok((Box::new(std::iter::empty()), Default::default()));
                }
            }
        };
        let builder = self.handle.spectrum_data()?;
        let ion_mobility_range = if !self.metadata.spectrum_array_indices().has_ion_mobility() {
            None
        } else {
            ion_mobility_range
        };

        if let Some(query_index) = self.query_indices.spectrum.data_index.as_chunked() {
            let reader = ChunkDataReader::new(builder, BufferContext::Spectrum);

            let query = query_index.query_pages_overlaps(&index_range);

            let it: BatchIterator<'_> = if query.can_split() && self.handle.can_split() {
                let mut index_range1 = index_range.clone();
                if let Some(index_range2) = index_range1.split() {
                    log::trace!("Splitting chunk query");
                    let builder2 = self.handle.spectrum_data()?;
                    let reader2 = ChunkDataReader::new(builder2, BufferContext::Spectrum);
                    std::thread::scope(|ctx| -> io::Result<_> {
                        let handle = ctx.spawn(|| {
                            reader.scan_chunks_for(
                                index_range1,
                                mz_range,
                                &self.metadata,
                                self.metadata.spectrum_array_indices(),
                                query_index,
                            )
                        });
                        let handle2 = ctx.spawn(|| {
                            reader2.scan_chunks_for(
                                index_range2,
                                mz_range,
                                &self.metadata,
                                self.metadata.spectrum_array_indices(),
                                query_index,
                            )
                        });
                        let reader = handle.join().unwrap()?;
                        let reader2 = handle2.join().unwrap()?;
                        Ok(Box::new(reader.chain(reader2)))
                    })?
                } else {
                    Box::new(reader.scan_chunks_for(
                        index_range,
                        mz_range,
                        &self.metadata,
                        self.metadata.spectrum_array_indices(),
                        query_index,
                    )?)
                }
            } else {
                Box::new(reader.scan_chunks_for(
                    index_range,
                    mz_range,
                    &self.metadata,
                    self.metadata.spectrum_array_indices(),
                    query_index,
                )?)
            };

            let it: BatchIterator<'_> = if let Some(ion_mobility_range) = ion_mobility_range {
                // If there is an ion mobility array constraint, the chunked encoding doesn't support filtering on this
                // dimension directly.
                if let Some(im_name) = self
                    .metadata
                    .spectra
                    .array_indices
                    .iter()
                    .find(|v| v.is_ion_mobility())
                {
                    chunk::make_ion_mobility_filter(it, ion_mobility_range, im_name)
                } else {
                    it
                }
            } else {
                it
            };
            return Ok((it, time_index));
        }

        let reader = PointDataReader(builder, BufferContext::Spectrum);

        let query = self.query_indices.query_pages_overlaps(&index_range);

        if query.can_split() && self.handle.can_split() {
            let mut index_range1 = index_range.clone();
            if let Some(index_range2) = index_range1.split() {
                log::trace!("Splitting point query");
                {
                    let builder2 = self.handle.spectrum_data()?;
                    let reader2 = PointDataReader(builder2, BufferContext::Spectrum);

                    let reader = std::thread::scope(|ctx| -> io::Result<_> {
                        let handle = ctx.spawn(|| {
                            reader.query_points(
                                index_range1,
                                mz_range,
                                ion_mobility_range,
                                &self.query_indices,
                                &self.metadata.spectra.array_indices,
                                &self.metadata,
                                None,
                            )
                        });
                        let handle2 = ctx.spawn(|| {
                            reader2.query_points(
                                index_range2,
                                mz_range,
                                ion_mobility_range,
                                &self.query_indices,
                                &self.metadata.spectra.array_indices,
                                &self.metadata,
                                None,
                            )
                        });
                        let reader = handle.join().unwrap()?;
                        let reader2 = handle2.join().unwrap()?;
                        Ok(Box::new(reader.chain(reader2)))
                    });

                    return Ok((reader?, time_index));
                }
            }
        }
        let reader = reader.query_points(
            index_range,
            mz_range,
            ion_mobility_range,
            &self.query_indices,
            &self.metadata.spectra.array_indices,
            &self.metadata,
            Some(query),
        )?;
        Ok((reader, time_index))
    }

    /// Get the number of mass spectra in the archive
    pub fn len(&self) -> usize {
        self.metadata.spectra.id_index.len()
    }

    /// Get the number of chromatograms in the archive
    pub fn len_chromatograms(&self) -> usize {
        self.count_chromatograms()
    }

    /// Get the number of wavelength spectra in the archive
    pub fn len_wavelength_spectra(&self) -> usize {
        self.metadata
            .wavelength_spectra
            .as_ref()
            .map(|s| s.id_index.len())
            .unwrap_or_default()
    }

    /// Test if there are no mass spectra in the archive
    pub fn is_empty(&self) -> bool {
        self.metadata.spectra.id_index.is_empty()
    }

    /// Check if a specific [`CURIE`] has been mapped to a column
    pub fn has_column_for_accession(
        &self,
        entity_type: &EntityType,
        data_kind: &DataKind,
        accession: CURIE,
    ) -> Option<&crate::param::MetadataColumn> {
        self.file_index()
            .find_entry(entity_type, data_kind)
            .and_then(|v| v.column_mapping.find(accession))
    }

    /// Read a specific [`MetadataColumn`] from an [`EntityType`] and [`DataKind`] into Arrow [`ParquetRecordBatchReaderBuilder`]
    ///
    /// The builder may be customized further before invoking [`ParquetRecordBatchReaderBuilder::build`] and processing the
    /// resulting [`Iterator`] of [`RecordBatch`](arrow::array::RecordBatch)
    pub fn extract_column_for(
        &self,
        entity_type: &EntityType,
        data_kind: &DataKind,
        metadata_column: &crate::param::MetadataColumn,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<T::File>> {
        let builder = self.open_parquet_entry(entity_type, data_kind)?;
        let mask = metadata_column.as_projection_mask(
            &builder,
            match data_kind {
                DataKind::Metadata | DataKind::DataArray | DataKind::Peaks => 1,
                _ => 2,
            },
        );
        let reader = builder.with_projection(mask);
        Ok(reader)
    }

    /// Read a specific [`MetadataColumn`] from an [`EntityType`] and [`DataKind`] into Arrow [`ArrayRef`] of
    /// row group minimum and maximum values.
    pub fn extract_row_group_statistics_for(
        &self,
        entity_type: &EntityType,
        data_kind: &DataKind,
        metadata_column: &crate::param::MetadataColumn,
    ) -> io::Result<(Option<ArrayRef>, Option<ArrayRef>)> {
        let builder = self.open_parquet_entry(entity_type, data_kind)?;
        Ok(metadata_column.parquet_statistics(&builder))
    }

    /// Query the spectrum metadata to obtain the lowest and highest scan start times as reported
    /// by the column mapped to `MS:1000016`.
    ///
    /// This queries Parquet row group statistics.
    pub fn observed_time_range(&self) -> (Option<f64>, Option<f64>) {
        let arc = match self.handle.spectrum_metadata_scans() {
            Ok(arc) => arc,
            Err(e) => {
                log::error!("Failed to locate spectrum metadata file in archive: {e}");
                return (None, None);
            }
        };
        if let Some(fentry) = self
            .file_index()
            .find_entry(&EntityType::Spectrum, &DataKind::Scans)
        {
            if let Some(col) = fentry.column_mapping_for(curie!(MS:1000016)) {
                let (min, max) = col.parquet_statistics(&arc);

                let min = min.and_then(|min| match min.data_type() {
                    DataType::Float32 => {
                        arrow::compute::min(min.as_primitive::<Float32Type>()).map(|v| v as f64)
                    }
                    DataType::Float64 => arrow::compute::min(min.as_primitive::<Float64Type>()),
                    dtype => {
                        unimplemented!("Lowest scan start time type {dtype:?} not yet implemented")
                    }
                });
                let max = max.and_then(|max| match max.data_type() {
                    DataType::Float32 => {
                        arrow::compute::max(max.as_primitive::<Float32Type>()).map(|v| v as f64)
                    }
                    DataType::Float64 => arrow::compute::max(max.as_primitive::<Float64Type>()),
                    dtype => {
                        unimplemented!("Highest scan start time type {dtype:?} not yet implemented")
                    }
                });
                (min, max)
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    }

    /// Query the spectrum metadata to obtain the lowest and highest observed m/z as reported
    /// by columns mapped to `MS:1000528` and `MS:1000527`.
    ///
    /// This queries Parquet row group statistics.
    pub fn observed_mz_range(&self) -> (Option<f64>, Option<f64>) {
        let arc = match self.handle.spectrum_metadata() {
            Ok(arc) => arc,
            Err(e) => {
                log::error!("Failed to locate spectrum metadata file in archive: {e}");
                return (None, None);
            }
        };
        if let Some(fentry) = self
            .file_index()
            .find_entry(&EntityType::Spectrum, &DataKind::Metadata)
        {
            let lowest_obs = fentry
                .column_mapping_for(curie!(MS:1000528))
                .and_then(|c| c.parquet_statistics(&arc).0);
            let highest_obs = fentry
                .column_mapping_for(curie!(MS:1000527))
                .and_then(|c| c.parquet_statistics(&arc).1);
            let mut min_mz: Option<f64> = None;
            let mut max_mz: Option<f64> = None;
            if let Some(lowest_obs) = lowest_obs {
                min_mz = match lowest_obs.data_type() {
                    DataType::Float32 => {
                        arrow::compute::min(lowest_obs.as_primitive::<Float32Type>())
                            .map(|v| v as f64)
                    }
                    DataType::Float64 => {
                        arrow::compute::min(lowest_obs.as_primitive::<Float64Type>())
                    }
                    dtype => {
                        unimplemented!("Lowest observed m/z type {dtype:?} not yet implemented")
                    }
                };
            }

            if let Some(highest_obs) = highest_obs {
                max_mz = match highest_obs.data_type() {
                    DataType::Float32 => {
                        arrow::compute::max(highest_obs.as_primitive::<Float32Type>())
                            .map(|v| v as f64)
                    }
                    DataType::Float64 => {
                        arrow::compute::max(highest_obs.as_primitive::<Float64Type>())
                    }
                    dtype => {
                        unimplemented!("Lowest observed m/z type {dtype:?} not yet implemented")
                    }
                };
            }

            (min_mz, max_mz)
        } else {
            (None, None)
        }
    }

    /// Get an iterator over wavelength spectra
    pub fn iter_wavelength_spectra(
        &mut self,
    ) -> io::Result<impl Iterator<Item = MultiLayerSpectrum>> {
        let descr = self
            .load_all_wavelength_spectrum_metadata()?
            .unwrap()
            .to_vec();
        Ok(descr.into_iter().enumerate().map(|(i, desc)| {
            if let Ok(arrays) = self.get_wavelength_spectrum_arrays(i as u64) {
                MultiLayerSpectrum::new(desc, arrays, None, None)
            } else {
                MultiLayerSpectrum::new(desc, None, None, None)
            }
        }))
    }

    /// Test if the underlying archive supports concurrent independent reading or not.
    ///
    /// If this is `false`, the reader does not support concurrent reading. Currently, all drivers support split reading
    /// but not all are guaranteed to.
    pub fn can_split(&self) -> bool {
        self.handle.can_split()
    }

    /// Open a [`MzPeakWavelengthSpectrumFacet`] if the data are present.
    ///
    /// This method creates a separate reading entrypoint into the archive. See [`Self::can_split`] for consequences.
    pub fn wavelength_facet(
        &self,
        cache_capacity: usize,
    ) -> Option<MzPeakWavelengthSpectrumFacet<'_, T, C, D>> {
        let facet = MzPeakWavelengthSpectrumFacet(
            self,
            CacheBuffer::with_max_size(cache_capacity),
            self.wavelength_spectrum_metadata_cache.clone(),
        );
        facet.has_facet().then(|| facet)
    }

    /// Read peak data for a spectrum.
    ///
    /// # Returns
    /// - If this mzPeak archive does not have a peak data file, this method will return an Err([`io::Error`])
    /// - If this mzPeak archive does have a peak data file, but does not have an entry for the requested
    ///   spectrum index, this method will return `Ok(None)`. There may still be signal data available in the main
    ///   spectrum data file.
    pub fn get_spectrum_peaks_for(
        &mut self,
        index: u64,
    ) -> io::Result<Option<PeakDataLevel<C, D>>> {
        self.get_spectrum_peaks_with_params(index, None)
    }

    /// Read the peak-facet ARRAYS of a spectrum (before they collapse into a [`PeakDataLevel`]):
    /// for a TOF-grid / ims-compact facet that is the integer `tof` column plus intensity and ion
    /// mobility, with m/z reconstructed — from the spectrum's own `tof_c0`/`tof_c1` when the facet's
    /// grid column is stamped `mzpeak:transform_params_per_spectrum` (one spectrum-metadata row
    /// read; none otherwise), else from the run-wide chord. Same return contract as
    /// [`Self::get_spectrum_peaks_for`].
    pub fn get_spectrum_peak_arrays_for(
        &mut self,
        index: u64,
    ) -> io::Result<Option<BinaryArrayMap>> {
        self.get_spectrum_peak_arrays_with_params(index, None)
    }

    /// [`Self::get_spectrum_peaks_for`] with the spectrum's already-read description params, so
    /// [`Self::get_spectrum`] does not fetch the metadata row twice.
    fn get_spectrum_peaks_with_params(
        &mut self,
        index: u64,
        params: Option<&[mzdata::params::Param]>,
    ) -> io::Result<Option<PeakDataLevel<C, D>>> {
        match self.get_spectrum_peak_arrays_with_params(index, params)? {
            Some(arrays) => PeakDataLevel::try_from(&arrays).map(Some).map_err(io::Error::from),
            None => Ok(None),
        }
    }

    fn get_spectrum_peak_arrays_with_params(
        &mut self,
        index: u64,
        params: Option<&[mzdata::params::Param]>,
    ) -> io::Result<Option<BinaryArrayMap>> {
        let builder = self.handle.spectrum_peaks()?;
        // Per-spectrum sqrt TOF-grid m/z (3c) on the PEAKS facet: the point/chunk readers below
        // materialize the run-wide `(a + b·tof)²` chord; a facet whose grid column declares
        // per-spectrum coefficients (`tof_c0`/`tof_c1` on the description — the timsTOF ims-compact
        // exact lane, the SciEX/Agilent sqrt grids; the same contract `get_spectrum_arrays` honours
        // on the profile facet) gets that overridden with the spectrum's own pair BEFORE the arrays
        // collapse into a peak list, where the `tof` column is gone. Without this every ims-compact
        // consumer (`get_spectrum`, the mzML export) stayed on the chord no matter what the archive
        // declared. Gated on the writer's `mzpeak:transform_params_per_spectrum` stamp on the grid
        // column (read from the facet's footer schema already in hand), so a legacy chord-only
        // ims-compact archive neither re-reads the metadata row per spectrum nor changes output.
        let per_spectrum_grid = self.metadata.spectra.peak_indices.as_ref().is_some_and(|m| {
            m.array_indices.iter().any(|v| {
                matches!(v.transform, Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof))
            })
        }) && crate::reader::point::schema_declares_per_spectrum_grid(builder.schema());
        let owned_params: Option<Vec<mzdata::params::Param>> = if per_spectrum_grid && params.is_none() {
            self.get_spectrum_metadata(index)
                .ok()
                .flatten()
                .map(|d| d.params().to_vec())
        } else {
            None
        };

        let meta_index = self
            .metadata
            .spectra
            .peak_indices
            .as_ref()
            .ok_or(io::Error::new(
                io::ErrorKind::NotFound,
                "peak data index was not found",
            ))?;

        let PageQuery {
            pages,
            row_group_indices,
        } = meta_index.query_index.query_pages(index);

        // A CHUNKED peaks facet (timsTOF --ims-chunked) must go through the chunk reader. The peak
        // cache below is point-layout only, so this dispatch has to come first — otherwise a chunked
        // archive decodes to nothing and every consumer sees empty spectra.
        let mut out: Option<BinaryArrayMap> = if let SpectrumDataIndex::Chunk(query_index) = &meta_index.query_index {
            Some(ChunkDataReader::new(builder, BufferContext::Spectrum).read_chunks_for(
                index,
                query_index,
                &meta_index.array_indices,
                None,
                Some(PageQuery::new(row_group_indices, pages)),
            )?)
        } else if row_group_indices.len() == 1 {
            // If there is only one row group in the scan, take the fast path through the cache
            let row_group_index = row_group_indices[0];
            if self.spectrum_peak_cache.contains(row_group_index, index) {
                self.spectrum_peak_cache
                    .slice_to_arrays_of(row_group_index, index, None)?
            } else {
                let block = match DataCacheBlock::load_data_from_parts(
                    builder,
                    &meta_index.query_index,
                    meta_index.array_indices.clone(),
                    row_group_index,
                    index,
                    BufferContext::Spectrum,
                )? {
                    Some(block) => block,
                    None => {
                        log::trace!(
                            "No peak cache block retrieved for {index} @ {row_group_index}"
                        );
                        return Ok(None);
                    }
                };
                self.spectrum_peak_cache.accept(block);
                self.spectrum_peak_cache
                    .slice_to_arrays_of(row_group_index, index, None)?
            }
        } else {
            match meta_index.query_index {
                index::GenericDataIndex::Point(ref query_index) => {
                    PointDataReader(builder, BufferContext::Spectrum).read_points_of(
                        index,
                        query_index,
                        &meta_index.array_indices,
                        None,
                    )?
                }
                index::GenericDataIndex::Chunk(ref query_index) => {
                    let reader = ChunkDataReader::new(builder, BufferContext::Spectrum);
                    Some(reader.read_chunks_for(
                        index,
                        query_index,
                        &meta_index.array_indices,
                        None,
                        None,
                    )?)
                }
            }
        };

        if per_spectrum_grid {
            if let Some(arrays) = out.as_mut() {
                let params: &[mzdata::params::Param] =
                    params.or(owned_params.as_deref()).unwrap_or(&[]);
                crate::reader::point::reconstruct_per_spectrum_grid_mz(
                    arrays,
                    params,
                    &meta_index.array_indices,
                );
            }
        }
        if let Some(arrays) = out.as_mut().filter(|arrays| !arrays.is_empty()) {
            for auxiliary in self.load_auxiliary_arrays_for_spectrum(index)? {
                if arrays.get(&auxiliary.name).is_none() {
                    arrays.add(auxiliary);
                }
            }
        }
        Ok(out)
    }

    /// Perform slicing random access over the peak data for spectra in this file.
    ///
    /// If there are no stored peaks for a given spectrum, there will be gaps.
    ///
    /// # Arguments
    /// - `time_range`: A time interval to select spectra from, or an index range that will be resolved to the same.
    /// - `mz_range`: An optional m/z range to filter within.
    /// - `ion_mobility_range`: An optional ion mobility range to filter within.
    ///
    /// # Returns
    /// - If this mzPeak archive does not have a peak data file, this method will return an Err([`io::Error`])
    /// - An iterator over record batches covering the spectrum data: `BatchIterator<'_>`.
    /// - A mapping from spectrum index to scan start time.
    pub fn query_peaks(
        &mut self,
        time_range: impl Into<IntoQueryRange>,
        mz_range: Option<SimpleInterval<f64>>,
        ion_mobility_range: Option<SimpleInterval<f64>>,
        ms_level_range: Option<SimpleInterval<u8>>,
    ) -> io::Result<(
        BatchIterator<'_>,
        HashMap<u64, f64, BuildIdentityHasher<u64>>,
    )> {
        self.ensure_grid_coefficients()?;
        let builder = self.handle.spectrum_peaks()?;
        let meta_index = self
            .metadata
            .spectra
            .peak_indices
            .as_ref()
            .ok_or(io::Error::new(
                io::ErrorKind::NotFound,
                "peak metadata was not found",
            ))?;

        let ion_mobility_range = if !meta_index.array_indices.has_ion_mobility() {
            None
        } else {
            ion_mobility_range
        };

        let (time_index, index_range) = match time_range.into() {
            IntoQueryRange::TimeRange(time_range) => {
                self.get_spectrum_index_range_for_time_range(time_range, ms_level_range)?
            }
            IntoQueryRange::IndexRange(index_range) => {
                if let Some(time_axis) = self.spectrum_time_axis() {
                    let time_axis = time_axis.as_primitive::<Float64Type>();
                    let start = time_axis.value(index_range.start() as usize);
                    let end = time_axis.value(index_range.end() as usize);
                    self.get_spectrum_index_range_for_time_range(
                        SimpleInterval::new(start, end),
                        ms_level_range,
                    )?
                } else {
                    return Ok((Box::new(std::iter::empty()), Default::default()));
                }
            }
        };

        match meta_index.query_index {
            index::GenericDataIndex::Point(ref query_index) => {
                let reader = PointDataReader(builder, BufferContext::Spectrum);
                let query = query_index.query_pages_overlaps(&index_range);

                if query.can_split() && self.handle.can_split() {
                    let mut index_range1 = index_range.clone();
                    if let Some(index_range2) = index_range1.split() {
                        log::trace!("Splitting point query");
                        {
                            let builder2 = self.handle.spectrum_peaks()?;
                            let reader2 = PointDataReader(builder2, BufferContext::Spectrum);

                            let reader = std::thread::scope(|ctx| -> io::Result<_> {
                                let handle = ctx.spawn(|| {
                                    reader.query_points(
                                        index_range1,
                                        mz_range,
                                        ion_mobility_range,
                                        query_index,
                                        &meta_index.array_indices,
                                        &self.metadata,
                                        None,
                                    )
                                });
                                let handle2 = ctx.spawn(|| {
                                    reader2.query_points(
                                        index_range2,
                                        mz_range,
                                        ion_mobility_range,
                                        query_index,
                                        &meta_index.array_indices,
                                        &self.metadata,
                                        None,
                                    )
                                });
                                let reader = handle.join().unwrap()?;
                                let reader2 = handle2.join().unwrap()?;
                                Ok(Box::new(reader.chain(reader2)))
                            });

                            return Ok((reader?, time_index));
                        }
                    }
                }
                {
                    let reader = reader.query_points(
                        index_range,
                        mz_range,
                        ion_mobility_range,
                        &meta_index.query_index,
                        &meta_index.array_indices,
                        &self.metadata,
                        Some(query),
                    )?;
                    return Ok((reader, time_index));
                }
            }
            index::GenericDataIndex::Chunk(ref query_index) => {
                let reader = ChunkDataReader::new(builder, BufferContext::Spectrum);
                let query = query_index.query_pages_overlaps(&index_range);
                let it: BatchIterator<'_> = if query.can_split() && self.handle.can_split() {
                    let mut index_range1 = index_range.clone();
                    if let Some(index_range2) = index_range1.split() {
                        log::trace!("Splitting chunk query");
                        let builder2 = self.handle.spectrum_peaks()?;
                        let reader2 = ChunkDataReader::new(builder2, BufferContext::Spectrum);
                        std::thread::scope(|ctx| -> io::Result<_> {
                            let handle = ctx.spawn(|| {
                                reader.scan_chunks_for(
                                    index_range1,
                                    mz_range,
                                    &self.metadata,
                                    &meta_index.array_indices,
                                    query_index,
                                )
                            });
                            let handle2 = ctx.spawn(|| {
                                reader2.scan_chunks_for(
                                    index_range2,
                                    mz_range,
                                    &self.metadata,
                                    &meta_index.array_indices,
                                    query_index,
                                )
                            });
                            let reader = handle.join().unwrap()?;
                            let reader2 = handle2.join().unwrap()?;
                            Ok(Box::new(reader.chain(reader2)))
                        })?
                    } else {
                        Box::new(reader.scan_chunks_for(
                            index_range,
                            mz_range,
                            &self.metadata,
                            &meta_index.array_indices,
                            query_index,
                        )?)
                    }
                } else {
                    Box::new(reader.scan_chunks_for(
                        index_range,
                        mz_range,
                        &self.metadata,
                        &meta_index.array_indices,
                        query_index,
                    )?)
                };

                let it: BatchIterator<'_> = if let Some(ion_mobility_range) = ion_mobility_range {
                    // If there is an ion mobility array constraint, the chunked encoding doesn't support filtering on this
                    // dimension directly.
                    if let Some(im_name) = meta_index
                        .array_indices
                        .iter()
                        .find(|v| v.is_ion_mobility())
                    {
                        chunk::make_ion_mobility_filter(it, ion_mobility_range, im_name)
                    } else {
                        it
                    }
                } else {
                    it
                };
                return Ok((it, time_index));
            }
        }
    }

    /// Read load descriptive metadata for the mass spectrum at `index`
    pub fn get_spectrum_metadata(&mut self, index: u64) -> io::Result<Option<SpectrumDescription>> {
        if let Some(cache) = self.spectrum_metadata_cache.as_ref() {
            return Ok(cache.get(index as usize).cloned());
        }

        if let Some(description) = self.spectrum_metadata_prefetch.get(&index) {
            return Ok(Some(description.clone()));
        }
        MzPeakMassSpectrumFacet(self, CacheBuffer::with_max_size(0), self.spectrum_metadata_cache.clone()).get_metadata(index)
    }

    /// Replace the bounded read-ahead buffer with metadata for nearby spectrum IDs.
    /// Indices must be sorted. Leave a very sparse or singleton request on the indexed path.
    pub fn prefetch_spectrum_metadata(&mut self, indices: &[u64]) -> io::Result<()> {
        self.spectrum_metadata_prefetch.clear();
        let (Some(&first), Some(&last)) = (indices.first(), indices.last()) else {
            return Ok(());
        };
        if indices.len() > 512 || !indices.is_sorted() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid spectrum metadata read-ahead window"));
        }
        if indices.len() <= 1 || last - first > 8192 {
            return Ok(());
        }
        let facet = MzPeakMassSpectrumFacet(self, CacheBuffer::with_max_size(0), self.spectrum_metadata_cache.clone());
        let indices: std::sync::Arc<[u64]> = indices.into();
        let descriptions = facet.load_metadata_matching(first, last, move |id| indices.binary_search(&id).is_ok())?;
        for description in descriptions {
            self.spectrum_metadata_prefetch.entry(description.index as u64).or_insert(description);
        }
        Ok(())
    }

    /// VENDORED PATCH (mzPeakConverter, Draft 6): the spectrum SRM/MRM products
    /// (`spectra_metadata_products.parquet`) row by row, in table order; empty when the archive has
    /// none. mzdata's `SpectrumDescription` has no products, so they are handed over beside the
    /// spectra. The window is read as stored (target and offsets, no bounds arithmetic). Whatever a
    /// row states in optional extension columns is named in `uninterpreted`. This projection
    /// keeps standard parameter lists and their literal accession and unit strings.
    pub fn spectrum_products(&mut self) -> io::Result<SpectrumProducts> {
        use arrow::array::{Array, AsArray, ListArray, LargeListArray, StructArray};
        use arrow::datatypes::{DataType, Float64Type, UInt64Type};
        let mut out = SpectrumProducts::default();
        let builder = match self.handle.spectra_metadata_products() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        let u64s = |c: Option<&arrow::array::ArrayRef>| -> io::Result<Option<arrow::array::UInt64Array>> {
            c.map(|c| arrow::compute::cast(c, &DataType::UInt64).map(|a| a.as_primitive::<UInt64Type>().clone()))
                .transpose()
                .map_err(io::Error::other)
        };
        let f64s = |c: Option<&arrow::array::ArrayRef>| -> io::Result<Option<arrow::array::Float64Array>> {
            c.map(|c| arrow::compute::cast(c, &DataType::Float64).map(|a| a.as_primitive::<Float64Type>().clone()))
                .transpose()
                .map_err(io::Error::other)
        };
        let mut note = |name: String| {
            if !out.uninterpreted.contains(&name) {
                out.uninterpreted.push(name);
            }
        };
        let mut rows = Vec::new();
        for batch in builder.build()? {
            let batch = batch.map_err(io::Error::other)?;
            let source = u64s(batch.column_by_name("source_index"))?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "spectrum products: no source_index column"))?;
            let precursor = u64s(batch.column_by_name("precursor_index"))?;
            let product = u64s(batch.column_by_name("product_index"))?;
            let window: Option<&StructArray> = batch.column_by_name("isolation_window").and_then(|c| c.as_struct_opt());
            let child = |n: &str| window.and_then(|w| w.column_by_name(n)).cloned();
            let target = f64s(child("isolation_window_target").as_ref())?;
            let lower = f64s(child("isolation_window_lower_offset").as_ref())?;
            let upper = f64s(child("isolation_window_upper_offset").as_ref())?;
            let non_empty = |c: &arrow::array::ArrayRef, r: usize| -> bool {
                if c.is_null(r) {
                    return false;
                }
                if let Some(l) = c.as_any().downcast_ref::<ListArray>() {
                    l.value_length(r) > 0
                } else if let Some(l) = c.as_any().downcast_ref::<LargeListArray>() {
                    l.value_length(r) > 0
                } else {
                    true
                }
            };
            for (name, col) in batch.schema().fields().iter().zip(batch.columns()) {
                if !matches!(name.name().as_str(), "source_index" | "precursor_index" | "product_index" | "isolation_window" | "parameters") {
                    if (0..col.len()).any(|r| non_empty(col, r)) {
                        note(name.name().clone());
                    }
                }
            }
            if let Some(w) = window {
                for (f, col) in w.fields().iter().zip(w.columns()) {
                    if !matches!(f.name().as_str(), "isolation_window_target" | "isolation_window_lower_offset" | "isolation_window_upper_offset" | "parameters")
                        && (0..col.len()).any(|r| w.is_valid(r) && non_empty(col, r))
                    {
                        note(format!("isolation_window.{}", f.name()));
                    }
                }
            }
            let opt = |a: &Option<arrow::array::Float64Array>, r: usize| a.as_ref().filter(|a| a.is_valid(r)).map(|a| a.value(r));
            let product_parameters = batch.column_by_name("parameters");
            let window_parameters = child("parameters");
            for r in 0..batch.num_rows() {
                if source.is_null(r) {
                    note("source_index (null)".into());
                    continue;
                }
                let window_present = window.is_some_and(|w| w.is_valid(r));
                let window_parameters = if window_present { product_parameters_at(window_parameters.as_ref(), r)? } else { Vec::new() };
                rows.push(SpectrumProduct {
                    source_index: source.value(r),
                    precursor_index: precursor.as_ref().filter(|a| a.is_valid(r)).map(|a| a.value(r)),
                    product_index: product.as_ref().filter(|a| a.is_valid(r)).map(|a| a.value(r)),
                    window_present,
                    target: window_present.then(|| opt(&target, r)).flatten(),
                    lower_offset: window_present.then(|| opt(&lower, r)).flatten(),
                    upper_offset: window_present.then(|| opt(&upper, r)).flatten(),
                    parameters: product_parameters_at(product_parameters, r)?,
                    window_parameters,
                });
            }
        }
        out.rows = rows;
        Ok(out)
    }

    /// Read load descriptive metadata for the chromatogram trace at `index`
    pub fn get_chromatogram_metadata(
        &mut self,
        index: u64,
    ) -> io::Result<Option<ChromatogramDescription>> {
        if !self.handle.has_entry(&EntityType::Chromatogram, &DataKind::Metadata) {
            return Ok(None);
        }
        Ok(self.load_all_chromatogram_metadata()?.and_then(|rows| rows.get(index as usize).cloned()))
    }

    /// Read the complete data arrays for the chromatogram at `index`
    pub fn get_chromatogram_arrays(&mut self, index: u64) -> io::Result<Option<BinaryArrayMap>> {
        let builder = self.handle.chromatograms_data()?;

        let PageQuery {
            pages,
            row_group_indices,
        } = self.query_indices.query_chromatrogram_pages(index);

        if let Some(query_index) = self.query_indices.chromatogram_data_index.as_chunked() {
            let reader = ChunkDataReader::new(builder, BufferContext::Chromatogram);
            let mut arrays = reader
                .read_chunks_for(
                    index,
                    query_index,
                    &self.metadata.chromatograms.array_indices(),
                    None,
                    Some(PageQuery::new(row_group_indices, pages)),
                )?;
            for auxiliary in self.load_auxiliary_arrays_for_chromatogram(index)? {
                arrays.add(auxiliary);
            }
            return Ok(Some(arrays));
        }

        let reader = PointDataReader(builder, BufferContext::Chromatogram);
        let out = reader.read_points_of(
            index,
            self.query_indices
                .chromatogram_data_index
                .as_point()
                .unwrap(),
            &self.metadata.chromatograms.array_indices(),
            None,
        )?;

        if let Some(mut out) = out {
            for v in self.load_auxiliary_arrays_for_chromatogram(index)? {
                out.add(v);
            }
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Read load descriptive metadata for the wavelength spectrum at `index`
    pub fn get_wavelength_spectrum_metadata(
        &mut self,
        index: u64,
    ) -> io::Result<Option<SpectrumDescription>> {
        if let Some(cache) = self.wavelength_spectrum_metadata_cache.as_ref() {
            return Ok(cache.get(index as usize).cloned());
        }
        let mut facet = MzPeakWavelengthSpectrumFacet(
            self,
            CacheBuffer::with_max_size(0),
            self.wavelength_spectrum_metadata_cache.clone(),
        );
        if facet.has_facet() {
            facet.get_metadata(index)
        } else {
            Ok(None)
        }
    }

    /// Read the complete data arrays for the wavelength spectrum at `index`
    pub fn get_wavelength_spectrum_arrays(
        &mut self,
        index: u64,
    ) -> io::Result<Option<BinaryArrayMap>> {
        let mut facet = MzPeakWavelengthSpectrumFacet(
            self,
            CacheBuffer::with_max_size(0),
            self.wavelength_spectrum_metadata_cache.clone(),
        );
        if facet.has_facet() {
            facet.get_data(index)
        } else {
            Ok(None)
        }
    }

    /// A helper method for loading the metadata column holding the number of auxiliary arrays the
    /// corresponding entities have.
    ///
    /// This method is parameterized via [`BufferContext`].
    fn load_auxiliary_array_counts_from(
        &self,
        builder: ParquetRecordBatchReaderBuilder<T::File>,
        context: BufferContext,
        n: usize,
    ) -> io::Result<Vec<u32>> {
        let mut decoder = AuxiliaryArrayCountDecoder::new(context);
        match decoder.build_projection(&builder) {
            Some(proj) => {
                let reader = builder.with_projection(proj).build()?;
                decoder.resize(n);
                for batch in reader {
                    decoder.decode_batch(&batch.map_err(io::Error::other)?);
                }
                Ok(decoder.finish())
            }
            None => Ok(Vec::new()),
        }
    }

    /// A thin wrapper around [`Self::load_auxiliary_array_counts_from`] + [`BufferContext::Spectrum`]
    pub(crate) fn load_spectrum_auxiliary_array_count(&self) -> io::Result<Vec<u32>> {
        let builder = self.handle.spectrum_metadata()?;
        self.load_auxiliary_array_counts_from(builder, BufferContext::Spectrum, self.len())
    }

    /// A thin wrapper around [`Self::load_auxiliary_array_counts_from`] + [`BufferContext::Chromatogram`]
    pub(crate) fn load_chromatogram_auxiliary_array_count(&self) -> io::Result<Vec<u32>> {
        let builder = self.handle.chromatograms_metadata()?;
        self.load_auxiliary_array_counts_from(
            builder,
            BufferContext::Chromatogram,
            self.count_chromatograms(),
        )
    }

    /// A thin wrapper around [`Self::load_auxiliary_array_counts_from`] + [`BufferContext::WavelengthSpectrum`]
    pub(crate) fn load_wavelength_spectrum_auxiliary_array_count(&self) -> io::Result<Vec<u32>> {
        match self.handle.wavelength_spectrum_metadata() {
            Some(builder) => self.load_auxiliary_array_counts_from(
                builder?,
                BufferContext::WavelengthSpectrum,
                self.metadata
                    .wavelength_spectra
                    .as_ref()
                    .unwrap()
                    .id_index
                    .len(),
            ),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn load_auxiliary_arrays_for_chromatogram(
        &self,
        index: u64,
    ) -> io::Result<Vec<DataArray>> {
        if self
            .metadata
            .chromatogram_auxiliary_array_counts()
            .get(index as usize)
            .copied()
            .unwrap_or_default()
            == 0
        {
            return Ok(Vec::new());
        }

        let builder = self.handle.chromatograms_metadata()?;
        load_auxiliary_arrays_for_from(None, builder, index)
    }

    pub(crate) fn load_auxiliary_arrays_for_spectrum(
        &self,
        index: u64,
    ) -> io::Result<Vec<DataArray>> {
        if self
            .metadata
            .spectrum_auxiliary_array_counts()
            .get(index as usize)
            .copied()
            .unwrap_or_default()
            == 0
        {
            return Ok(Vec::new());
        }

        let builder = self.handle.spectrum_metadata()?;

        let rows = self
            .query_indices
            .spectrum
            .index_index
            .row_selection_contains(index);

        load_auxiliary_arrays_for_from(Some(rows), builder, index)
    }

    /// Load every spectrum's sqrt-grid pair (`tof_c0`/`tof_c1`, looked up by NAME like
    /// [`point::reconstruct_per_spectrum_grid_mz`]) once, so a range query over a grid-encoded point
    /// facet can reconstruct m/z per row. A no-op for archives without a sqrt grid; an archive whose
    /// spectra carry no pair gets an empty table and stays on the run-wide parameters.
    fn ensure_grid_coefficients(&mut self) -> io::Result<()> {
        if self.metadata.spectra.grid_coefficients.is_some() {
            return Ok(());
        }
        let is_sqrt = |ai: &crate::peak_series::ArrayIndex| {
            ai.iter().any(|v| {
                matches!(v.transform, Some(crate::buffer_descriptors::BufferTransform::SqrtMzFromTof))
            })
        };
        let needed = is_sqrt(self.metadata.spectrum_array_indices())
            || self.metadata.spectra.peak_indices.as_ref().is_some_and(|p| is_sqrt(&p.array_indices));
        let mut table = HashMap::new();
        if needed {
            // ponytail: reads every spectrum description once (cached by the reader afterwards);
            // project the two columns directly if this ever shows up in a profile.
            if let Some(descriptions) = self.load_all_spectrum_metadata()? {
                for d in descriptions {
                    let coeff = |needle: &str| {
                        d.params().iter().find(|p| p.name.contains(needle)).and_then(|p| p.to_f64().ok())
                    };
                    if let (Some(c0), Some(c1)) = (coeff("tof_c0"), coeff("tof_c1")) {
                        table.insert(d.index as u64, (c0, c1));
                    }
                }
            }
        }
        self.metadata.spectra.grid_coefficients = Some(table);
        Ok(())
    }

    /// Load m/z spacing model parameters column if it is present, as well as peak and point counts.
    pub(crate) fn load_delta_models(&mut self) -> io::Result<()> {
        let builder = self.handle.spectrum_metadata()?;

        let mut decoder =
            PeakInfoDecoder::new(self.metadata.spectra.primary_metadata_map().unwrap());
        let proj = match decoder.build_projection(&builder) {
            Some(proj) => proj,
            None => return Ok(()),
        };

        let reader = builder
            .with_projection(proj)
            .with_batch_size(10_000)
            .build()?;
        let n = self.len();
        decoder.resize(n);
        for batch in reader {
            let batch = batch.map_err(io::Error::other)?;
            decoder.decode_batch(&batch);
        }

        let model_parameters = decoder.model_parameters;
        let data_point_counts = decoder.data_point_counts;
        let peak_counts = decoder.peak_counts;

        self.metadata.spectra.mz_model_deltas = model_parameters;
        self.metadata.spectra.data_point_counts = data_point_counts;
        self.metadata.spectra.peak_counts = peak_counts;
        Ok(())
    }

    pub(crate) fn load_all_spectrum_metadata_impl(&self) -> io::Result<Arc<Vec<SpectrumDescription>>> {
        let mut facet = MzPeakMassSpectrumFacet(self, CacheBuffer::with_max_size(0), self.spectrum_metadata_cache.clone());
        if facet.has_facet() {
            facet.load_all_metadata()
        } else {
            Ok(Arc::new(Vec::new()))
        }
    }

    pub(crate) fn load_all_wavelength_spectrum_metadata_impl(
        &self,
    ) -> io::Result<Arc<Vec<SpectrumDescription>>> {
        let mut facet = MzPeakWavelengthSpectrumFacet(
            self,
            CacheBuffer::with_max_size(0),
            self.wavelength_spectrum_metadata_cache.clone(),
        );
        if facet.has_facet() {
            facet.load_all_metadata()
        } else {
            Ok(Arc::new(Vec::new()))
        }
    }

    pub(crate) fn load_all_chromatgram_metadata_impl(
        &self,
    ) -> io::Result<Vec<ChromatogramDescription>> {
        let mut decoder = ChromatogramMetadataDecoder::new(&self.metadata);

        let builder = ChromatogramMetadataReader(self.handle.chromatograms_metadata()?);
        let predicate = builder.prepare_predicate_for_all();
        let reader = builder
            .0
            .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
            .build()?;
        for batch in reader {
            let batch = batch.map_err(io::Error::other)?;
            decoder.decode_batch_chromatogram(batch);
        }

        if let Some(builder) = optional_facet(self.handle.chromatograms_metadata_precursors()) {
            let builder = ChromatogramMetadataReader(builder?);
            let predicate = builder.prepare_predicate_for_all();
            let reader = builder
                .0
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .build()?;
            for batch in reader {
                let batch = batch.map_err(io::Error::other)?;
                decoder.decode_batch_precursor(batch);
            }
        }

        if let Some(builder) = optional_facet(self.handle.chromatograms_metadata_selected_ions()) {
            let builder =
                ChromatogramMetadataReader(builder?);
            let predicate = builder.prepare_predicate_for_all();
            let reader = builder
                .0
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .build()?;
            for batch in reader {
                let batch = batch.map_err(io::Error::other)?;
                decoder.decode_batch_selected_ion(batch);
            }
        }

        // VENDORED PATCH (mzPeakConverter, Draft 6): the SRM/MRM products, when the archive has them.
        if let Some(builder) = optional_facet(self.handle.chromatograms_metadata_products()) {
            for batch in builder?.build()? {
                decoder.decode_batch_product(batch.map_err(io::Error::other)?);
            }
        }

        Ok(decoder.finish())
    }

    /// Retrieve the metadata for a spectrum by its `nativeId`
    pub fn get_spectrum_metadata_by_id(
        &mut self,
        id: &str,
    ) -> io::Result<Option<SpectrumDescription>> {
        if let Some(idx) = self.metadata.spectra.id_index.get(id) {
            return self.get_spectrum_metadata(idx);
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Spectrum id \"{id}\" not found"),
        ))
    }

    /// Retrieve a complete spectrum by its index
    pub fn get_spectrum(&mut self, index: usize) -> Option<MultiLayerSpectrum<C, D>> {
        self.try_get_spectrum(index)
            .inspect_err(|e| log::error!("Failed to read spectrum {index}: {e}"))
            .ok()
            .flatten()
    }

    /// Retrieve a spectrum without discarding a signal decoding error.
    pub fn try_get_spectrum(&mut self, index: usize) -> io::Result<Option<MultiLayerSpectrum<C, D>>> {
        let Some(description) = self.get_spectrum_metadata(index as u64)? else {
            return Ok(None);
        };
        let missing = || {
            io::Error::new(io::ErrorKind::InvalidData, format!("missing declared signal for spectrum {index}"))
        };
        let (arrays, peaks) = if self.detail_level == DetailLevel::Full {
            let mut read_profiles = self
                .metadata
                .spectra
                .data_point_counts()
                .get(index)
                .copied()
                .unwrap_or_default() > 0
                && self.handle.has_entry(&EntityType::Spectrum, &DataKind::DataArray);
            let mut read_peaks = self
                .metadata
                .spectra
                .peak_counts()
                .get(index)
                .copied()
                .unwrap_or_default() > 0
                && self.handle.has_entry(&EntityType::Spectrum, &DataKind::Peaks);

            if read_profiles && read_peaks {
                match self.prefer_spectra_peaks {
                    SignalLoadingPreference::Profiles => {
                        read_peaks = false;
                    },
                    SignalLoadingPreference::Centroids => {
                        read_profiles = false;
                    },
                    SignalLoadingPreference::ProfilesAndCentroids => {},
                }
            }

            let has_auxiliary = self
                .metadata
                .spectrum_auxiliary_array_counts()
                .get(index)
                .is_some_and(|count| *count > 0);
            let arrays = if read_profiles || (!read_peaks && has_auxiliary) {
                self.get_spectrum_arrays(index as u64)?
                    .ok_or_else(missing)?
            } else {
                BinaryArrayMap::new()
            };

            let has_ascii_peaks = self.metadata.peak_array_indices().is_some_and(|index| {
                index.iter().any(|entry| entry.data_type == DataType::LargeBinary)
            });
            let has_numeric_peak_annotations = self.metadata.peak_array_indices().is_some_and(|index| {
                index.iter_non_index_arrays().any(|entry| {
                    entry.data_type.is_numeric()
                        && !entry.is_ion_mobility()
                        && !matches!(entry.array_type, ArrayType::MZArray | ArrayType::IntensityArray)
                        && !matches!(entry.transform, Some(
                            crate::buffer_descriptors::BufferTransform::SqrtMzFromTof
                                | crate::buffer_descriptors::BufferTransform::LinearMz
                        ))
                })
            });
            let has_peak_processing = read_peaks && !read_profiles
                && (description.params().iter().any(|p| p.accession.is_none() && p.name == crate::param::ARRAY_PROCESSING_PARAM)
                    || self.metadata.peak_array_indices().is_some_and(|index| {
                        index.iter_non_index_arrays().any(|entry| entry.data_processing_id.is_some())
                    }));
            let peaks = if read_peaks && !read_profiles
                && (has_auxiliary || has_ascii_peaks || has_numeric_peak_annotations || has_peak_processing)
            {
                // Typed centroid peaks carry m/z and intensity; retain the parallel arrays.
                let arrays = self
                    .get_spectrum_peak_arrays_with_params(index as u64, Some(description.params()))?
                    .ok_or_else(missing)?;
                if has_auxiliary || has_numeric_peak_annotations || has_peak_processing
                    || arrays.iter().any(|(_, array)| array.dtype == mzdata::spectrum::BinaryDataArrayType::ASCII)
                {
                    PeakDataLevel::RawData(arrays)
                } else {
                    PeakDataLevel::try_from(&arrays).map_err(io::Error::other)?
                }
            } else if read_peaks {
                // The description is already in hand: hand its params to the peaks path so a
                // per-spectrum TOF grid does not re-read the metadata row.
                self.get_spectrum_peaks_with_params(index as u64, Some(description.params()))?
                    .ok_or_else(missing)?
            } else {
                PeakDataLevel::Missing
            };
            (arrays, peaks)
        } else {
            (BinaryArrayMap::new(), PeakDataLevel::Missing)
        };

        let mut spectrum = MultiLayerSpectrum::from_arrays_and_description(arrays, description);

        match peaks {
            PeakDataLevel::Missing => {}
            PeakDataLevel::RawData(binary_array_map) => spectrum.arrays = Some(binary_array_map),
            PeakDataLevel::Centroid(peak_set_vec) => spectrum.peaks = Some(peak_set_vec),
            PeakDataLevel::Deconvoluted(peak_set_vec) => {
                spectrum.deconvoluted_peaks = Some(peak_set_vec)
            }
        }

        // Per-spectrum TOF-grid reconstruction (3c): override the run-wide `(0,1)` placeholder with the
        // real per-spectrum `(tof_c0 + tof_c1·k)²`. Shared with get_spectrum_arrays + the async reader.
        {
            let params: Vec<_> = spectrum.description().params().to_vec();
            if let Some(arrays) = spectrum.arrays.as_mut() {
                crate::reader::point::reconstruct_per_spectrum_grid_mz(
                    arrays,
                    &params,
                    self.metadata.spectrum_array_indices(),
                );
                let index = if spectrum.description.signal_continuity == SignalContinuity::Profile {
                    Some(self.metadata.spectrum_array_indices())
                } else {
                    self.metadata.peak_array_indices()
                };
                restore_processing_references(arrays, &params, index);

            }
        }

        Ok(Some(spectrum))
    }

    /// Retrieve multiple spectra by index, internally scheduling the reads more efficiently.
    ///
    /// This method can be faster than a series of calls to [`Self::get_spectrum`] in a random order, but
    /// it has some overhead involved.
    pub fn get_spectra_batch(
        &mut self,
        indices: impl IntoIterator<Item = usize>,
    ) -> Option<Vec<MultiLayerSpectrum<C, D>>> {
        let mut ii: Vec<(usize, usize)> = indices.into_iter().enumerate().collect();
        let n = ii.len();
        ii.sort_by(|a, b| a.1.cmp(&b.1));
        let mut spectra: Vec<_> = Vec::with_capacity(n);
        let cap = spectra.spare_capacity_mut();
        for (origin_idx, spec_idx) in ii {
            cap[origin_idx].write(self.get_spectrum(spec_idx)?);
        }
        unsafe { spectra.set_len(n) };
        Some(spectra)
    }

    /// Retrieve a complete wavelength spectrum by its index
    pub fn get_wavelength_spectrum(&mut self, index: usize) -> Option<MultiLayerSpectrum<C, D>> {
        let description = self
            .get_wavelength_spectrum_metadata(index as u64)
            .inspect_err(|e| log::error!("Failed to read spectrum metadata for {index}: {e}"))
            .ok()??;
        let mut arrays = if self.detail_level == DetailLevel::Full && self.handle.has_entry(&EntityType::WavelengthSpectrum, &DataKind::DataArray) {
            self.get_wavelength_spectrum_arrays(index as u64)
                .inspect_err(|e| log::error!("Failed to read spectrum data for {index}: {e}"))
                .ok()??
        } else {
            BinaryArrayMap::new()
        };

        restore_processing_references(&mut arrays, &description.params, self.metadata.wavelength_spectrum_array_index());
        Some(MultiLayerSpectrum::from_arrays_and_description(
            arrays,
            description,
        ))
    }

    /// Retrieve a complete wavelength spectrum by its unique ID
    pub fn get_wavelength_spectrum_by_id(&mut self, id: &str) -> Option<MultiLayerSpectrum<C, D>> {
        self.metadata
            .wavelength_spectra
            .as_ref()
            .and_then(|w| w.id_index().get(id))
            .and_then(|i| self.get_wavelength_spectrum(i as usize))
    }

    /// Retrieve a complete chromatogram by its index
    pub fn get_chromatogram(&mut self, index: usize) -> Option<Chromatogram> {
        let description = self
            .get_chromatogram_metadata(index as u64)
            .inspect_err(|e| log::error!("Failed to read chromatogram metadata for {index}: {e}"))
            .ok()??;
        let mut arrays = if self.detail_level == DetailLevel::Full && self.handle.has_entry(&EntityType::Chromatogram, &DataKind::DataArray) {
            self.get_chromatogram_arrays(index as u64)
                .inspect_err(|e| log::error!("Failed to read chromatogram data for {index}: {e}"))
                .ok()??
        } else {
            BinaryArrayMap::new()
        };

        restore_processing_references(&mut arrays, &description.params, Some(self.metadata.chromatogram_array_indices()));
        Some(Chromatogram::new(description, arrays))
    }

    /// Retrieve a complete chromatogram by its unique ID
    pub fn get_chromatogram_by_id(&mut self, id: &str) -> Option<Chromatogram> {
        let description = self.load_all_chromatogram_metadata().ok()??
            .iter().find(|v| v.id == id).cloned();
        if let Some(description) = description {
            let mut arrays = if self.detail_level == DetailLevel::Full && self.handle.has_entry(&EntityType::Chromatogram, &DataKind::DataArray) {
                self.get_chromatogram_arrays(description.index as u64)
                    .inspect_err(|e| log::error!("Failed to read chromatogram data for {id}: {e}"))
                    .ok()??
            } else {
                BinaryArrayMap::new()
            };

            restore_processing_references(&mut arrays, &description.params, Some(self.metadata.chromatogram_array_indices()));
            Some(Chromatogram::new(description, arrays))
        } else {
            None
        }
    }

    /// Read the total ion chromatogram from the surrogate metadata in the spectrum table. This
    /// is distinct from any equivalent chromatogram explicitly stored separately.
    pub fn encoded_tic(&mut self) -> io::Result<Chromatogram> {
        let builder = self.handle.spectrum_metadata()?;
        let rows = self
            .query_indices
            .spectrum
            .index_index
            .row_selection_is_not_null();

        let target_col = self
            .metadata
            .spectra
            .spectrum_metadata_map
            .as_ref()
            .and_then(|v| v.columns().find(mzdata::curie!(MS:1000285)));

        let mut targets = vec![
            "time".to_string(),
            "total_ion_current".to_string(), // deprecated name
        ];

        if let Some(col) = target_col.as_ref() {
            targets.push(col.path.join("."))
        }

        let proj =
            ProjectionMask::columns(builder.parquet_schema(), targets.iter().map(String::as_str));

        let reader = builder
            .with_projection(proj)
            .with_row_selection(rows)
            .build()?;

        let mut decoder = TimeEncodedSeriesDecoder::new(0, 1);

        for batch in reader {
            let batch = batch.map_err(io::Error::other)?;
            decoder.decode_batch(batch);
        }

        let (mut time_array, mut intensity_array) = decoder.finish(&ArrayType::IntensityArray);

        let descr = ChromatogramDescription {
            id: "TIC".into(),
            index: 0,
            ms_level: None,
            chromatogram_type: ChromatogramType::TotalIonCurrentChromatogram,
            ..Default::default()
        };

        let mut arrays = BinaryArrayMap::new();
        time_array.unit = Unit::Minute;
        arrays.add(time_array);
        intensity_array.unit = Unit::DetectorCounts;
        arrays.add(intensity_array);

        let chrom = mzdata::spectrum::Chromatogram::new(descr, arrays);
        Ok(chrom)
    }

    /// Read the base peak chromatogram from the surrogate metadata in the spectrum table. This
    /// is distinct from any equivalent chromatogram explicitly stored separately.
    pub fn encoded_bpc(&mut self) -> io::Result<Chromatogram> {
        let builder = self.handle.spectrum_metadata()?;
        let rows = self
            .query_indices
            .spectrum
            .index_index
            .row_selection_is_not_null();

        let metadata = self
            .metadata
            .spectra
            .spectrum_metadata_map
            .as_ref()
            .unwrap();
        let bp_col = match metadata.columns().find(mzdata::curie!(MS:1000505)) {
            Some(col) => col,
            None => return Err(io::Error::other("column not found")),
        };

        let bp_path = bp_col.path.join(".");

        let proj = ProjectionMask::columns(
            builder.parquet_schema(),
            ["time", "base_peak_intensity", bp_path.as_str()],
        );

        let reader = builder
            .with_projection(proj)
            .with_row_selection(rows)
            .build()?;

        let mut decoder = TimeEncodedSeriesDecoder::new(0, 1);

        for batch in reader {
            let batch = batch.map_err(io::Error::other)?;
            decoder.decode_batch(batch);
        }

        let (mut time_array, mut intensity_array) = decoder.finish(&ArrayType::IntensityArray);

        let descr = ChromatogramDescription {
            id: "BPC".into(),
            index: 1,
            ms_level: None,
            chromatogram_type: ChromatogramType::BasePeakChromatogram,
            ..Default::default()
        };

        let mut arrays = BinaryArrayMap::new();
        time_array.unit = Unit::Minute;
        arrays.add(time_array);

        intensity_array.unit = Unit::DetectorCounts;
        arrays.add(intensity_array);

        let chrom = mzdata::spectrum::Chromatogram::new(descr, arrays);
        Ok(chrom)
    }

    /// Fetch whether to prefer reading centroid data when both centroid peaks and profile spectra data
    /// are available.
    ///
    /// If only one is available, this has no effect.
    pub fn prefer_spectra_peaks(&self) -> SignalLoadingPreference {
        self.prefer_spectra_peaks
    }

    /// Set whether to prefer reading centroid data when both centroid peaks and profile spectra data
    /// are available.
    ///
    /// If only one is available, this has no effect.
    pub fn set_prefer_spectra_peaks(&mut self, prefer: SignalLoadingPreference) {
        self.prefer_spectra_peaks = prefer;
    }
}

fn optional_facet<T>(facet: io::Result<T>) -> Option<io::Result<T>> {
    match facet {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        other => Some(other),
    }
}

fn load_auxiliary_arrays_from(reader: ParquetRecordBatchReader) -> io::Result<Vec<DataArray>> {
    let mut results = Vec::new();
    for batch in reader {
        let batch = batch.map_err(io::Error::other)?;
        let Some(column) = batch.column_by_name("auxiliary_arrays") else {
            continue;
        };
        let lists = if let Some(list) = column.as_list_opt::<i32>() {
            itertools::Either::Left(list.iter())
        } else if let Some(list) = column.as_list_opt::<i64>() {
            itertools::Either::Right(list.iter())
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("auxiliary_arrays must be a list, found {}", column.data_type()),
            ));
        };
        for value in lists.flatten() {
            let arrays = value.as_struct_opt().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "auxiliary_arrays must contain structs")
            })?;
            results.extend(AuxiliaryArrayVisitor::default().visit(arrays));
        }
    }
    Ok(results)
}

fn load_auxiliary_arrays_for_from<T: ChunkReader + 'static>(
    rows: Option<RowSelection>,
    mut builder: ParquetRecordBatchReaderBuilder<T>,
    index: u64,
) -> io::Result<Vec<DataArray>> {
    let schema = builder.parquet_schema();
    let predicate_mask = ProjectionMask::columns(schema, ["index"]);
    let proj = ProjectionMask::columns(schema, ["index", "auxiliary_arrays"]);

    let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
        let spectrum_index = batch
            .column_by_name("index")
            .and_then(|column| column.as_any().downcast_ref::<UInt64Array>())
            .ok_or_else(|| arrow::error::ArrowError::InvalidArgumentError(
                "metadata auxiliary-array lookup requires a UInt64 index column".into(),
            ))?;
        Ok(spectrum_index
            .iter()
            .map(|v| v.map(|i| i == index))
            .collect())
    });

    let filter = RowFilter::new(vec![Box::new(predicate)]);

    builder = builder.with_projection(proj).with_row_filter(filter);
    if let Some(rows) = rows {
        builder = builder.with_row_selection(rows);
    }
    load_auxiliary_arrays_from(builder.build()?)
}

/// An abstract frontend for a particular [`BufferContext`] or analogous [`EntityType`](crate::archive::EntityType)
pub trait MzPeakSpectrumFacet: Sized {
    /// The source where actual data loading is done
    type Source: ArchiveSource;
    /// Where to read query indices and the like to efficiently look things up
    type MetadataIndex: SpectrumMetadataIndexLike;
    /// The cache of pre-loaded information for building the metadata structures
    type Metadata: ReaderFacetMetadataLike;
    /// The in-memory representation of a single observation with metadata and data arrays
    type Item;

    /// The modality this facet is for
    fn buffer_context(&self) -> BufferContext;

    /// Whether this facet is present in the `Source`
    fn has_facet(&self) -> bool;

    /// Retrieve the query indices
    fn metadata_index(&self) -> &Self::MetadataIndex;

    /// Retrieve the metadata loading cache
    fn metadata(&self) -> &Self::Metadata;

    fn detail_level(&self) -> DetailLevel;

    /// The auxiliary arrays associated with this modality, if any
    fn auxiliary_array_counts(&self) -> &[u32] {
        self.metadata().auxiliary_array_counts()
    }

    /// The number of discrete observations
    fn len(&self) -> usize {
        self.metadata().id_index().len()
    }

    /// Get a raw [`ParquetRecordBatchReaderBuilder`] for the metadata table
    fn metadata_reader(
        &self,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>;

    fn metadata_scan_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>;
    fn metadata_precursor_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>;
    fn metadata_selected_ion_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>;

    /// Get a raw [`ParquetRecordBatchReaderBuilder`] for the signal data table
    fn data_reader(
        &self,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>;

    /// Retrieve the metadata for an entry by its `nativeId`
    fn get_metadata_by_id(&mut self, id: &str) -> io::Result<Option<SpectrumDescription>> {
        if let Some(idx) = self.metadata().id_index().get(id) {
            return self.get_metadata(idx);
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("id \"{id}\" not found"),
        ))
    }

    /// Load a single observation's metadata
    fn get_metadata(&mut self, index: u64) -> io::Result<Option<SpectrumDescription>> {
        let descriptions = self.load_metadata_matching(index, index, move |value| value == index)?;
        Ok(descriptions.into_iter().find(|v| v.index as u64 == index))
    }

    fn load_metadata_matching(
        &self,
        first: u64,
        last: u64,
        matches: impl Fn(u64) -> bool + Clone + Send + 'static,
    ) -> io::Result<Vec<SpectrumDescription>> {
        let mut decoder = SpectrumMetadataDecoder::new(self.metadata());

        let builder = SpectrumMetadataReader(self.metadata_reader()?);
        let rows = builder.prepare_rows_between(first, last, self.metadata_index(), DataKind::Metadata);
        let predicate = builder.prepare_predicate_matching(matches.clone());
        let reader = builder
            .0
            .with_row_selection(rows)
            .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
            .build()?;

        for batch in reader {
            decoder.decode_batch_spectrum(batch.map_err(io::Error::other)?);
        }

        if let Some(builder) = self.metadata_scan_reader() {
            let builder = SpectrumMetadataReader(builder?);
            let rows = builder.prepare_rows_between(first, last, self.metadata_index(), DataKind::Scans);
            let predicate = builder.prepare_predicate_matching(matches.clone());
            let reader = builder
                .0
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .build()?;

            for batch in reader {
                decoder.decode_batch_scan(batch.map_err(io::Error::other)?);
            }
        }

        if let Some(builder) = self.metadata_precursor_reader() {
            let builder = SpectrumMetadataReader(builder?);
            let rows = builder.prepare_rows_between(first, last, self.metadata_index(), DataKind::Precursors);
            let predicate = builder.prepare_predicate_matching(matches.clone());
            let reader = builder
                .0
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .build()?;

            for batch in reader {
                decoder.decode_batch_precursor(batch.map_err(io::Error::other)?);
            }
        }

        if let Some(builder) = self.metadata_selected_ion_reader() {
            let builder = SpectrumMetadataReader(builder?);
            let rows =
                builder.prepare_rows_between(first, last, self.metadata_index(), DataKind::SelectedIons);
            let predicate = builder.prepare_predicate_matching(matches.clone());
            let reader = builder
                .0
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .build()?;

            for batch in reader {
                decoder.decode_batch_selected_ion(batch.map_err(io::Error::other)?);
            }
        }

        Ok(decoder.finish())
    }

    /// Load all metadata in one shot. This consumes more memory but is more efficient working in
    /// batches than [`Self::get_metadata`]
    fn load_all_metadata(&mut self) -> io::Result<Arc<Vec<SpectrumDescription>>> {
        log::trace!("Loading all {:?} metadata", self.buffer_context());

        let mut decoder = SpectrumMetadataDecoder::new(self.metadata());

        let builder = SpectrumMetadataReader(self.metadata_reader()?);
        let rows = builder.prepare_rows_for_all(self.metadata_index(), DataKind::Metadata);
        let predicate = builder.prepare_predicate_for_all();
        let reader = builder
            .0
            .with_row_selection(rows)
            .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
            .with_batch_size(10_000)
            .build()?;
        for batch in reader {
            let batch = batch.map_err(io::Error::other)?;
            decoder.decode_batch_spectrum(batch);
        }

        if let Some(builder) = self.metadata_scan_reader() {
            let builder = SpectrumMetadataReader(builder?);
            let rows = builder.prepare_rows_for_all(self.metadata_index(), DataKind::Scans);
            let predicate = builder.prepare_predicate_for_all();
            let reader = builder
                .0
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .with_batch_size(10_000)
                .build()?;
            for batch in reader {
                let batch = batch.map_err(io::Error::other)?;
                decoder.decode_batch_scan(batch);
            }
        }

        if let Some(builder) = self.metadata_precursor_reader() {
            let builder = SpectrumMetadataReader(builder?);
            let rows = builder.prepare_rows_for_all(self.metadata_index(), DataKind::Precursors);
            let predicate = builder.prepare_predicate_for_all();
            let reader = builder
                .0
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .with_batch_size(10_000)
                .build()?;
            for batch in reader {
                let batch = batch.map_err(io::Error::other)?;
                decoder.decode_batch_precursor(batch);
            }
        }

        if let Some(builder) = self.metadata_selected_ion_reader() {
            let builder = SpectrumMetadataReader(builder?);
            let rows = builder.prepare_rows_for_all(self.metadata_index(), DataKind::SelectedIons);
            let predicate = builder.prepare_predicate_for_all();
            let reader = builder
                .0
                .with_row_selection(rows)
                .with_row_filter(RowFilter::new(vec![Box::new(predicate)]))
                .with_batch_size(10_000)
                .build()?;
            for batch in reader {
                let batch = batch.map_err(io::Error::other)?;
                decoder.decode_batch_selected_ion(batch);
            }
        }

        let descriptions = decoder.finish();
        log::trace!("Finished loading all {:?} metadata", self.buffer_context());
        Ok(Arc::new(descriptions))
    }

    /// Borrow the cached metadata, if it is available
    fn metadata_cache(&self) -> Option<&Arc<Vec<SpectrumDescription>>>;

    fn cache_metadata(&mut self, metadata_collection: Arc<Vec<SpectrumDescription>>);

    /// Load the auxiliary arrays for a single observation.
    fn load_auxiliary_arrays_for(&self, index: u64) -> io::Result<Vec<DataArray>> {
        let builder = self.metadata_reader()?;
        load_auxiliary_arrays_for_from(None, builder, index)
    }

    /// Load the signal data arrays  for a single observation.
    fn get_data(&mut self, index: u64) -> io::Result<Option<BinaryArrayMap>> {
        if !matches!(self.detail_level(), DetailLevel::Full) {
            return Ok(None);
        }
        let query_indices = self.metadata_index();

        let PageQuery {
            pages,
            row_group_indices,
        } = query_indices.data_index().query_pages(index);

        let builder = self.data_reader()?;

        if let Some(query_index) = query_indices.data_index().as_chunked() {
            let reader = ChunkDataReader::new(builder, self.buffer_context());
            let mut arrays = reader
                .read_chunks_for(
                    index,
                    query_index,
                    self.metadata().array_indices(),
                    None,
                    Some(PageQuery::new(row_group_indices, pages)),
                )?;
            for auxiliary in self.load_auxiliary_arrays_for(index)? {
                arrays.add(auxiliary);
            }
            return Ok(Some(arrays));
        }

        let reader = PointDataReader(builder, self.buffer_context());
        let out = reader.read_points_of(
            index,
            query_indices.data_index().as_point().unwrap(),
            &self.metadata().array_indices(),
            None,
        )?;

        if let Some(mut out) = out {
            for v in self.load_auxiliary_arrays_for(index)? {
                out.add(v);
            }
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Create a simple iterator over this facet's modality, in index order
    fn iter(&mut self) -> io::Result<impl Iterator<Item = Self::Item>> {
        let descr = self.load_all_metadata()?.to_vec();
        Ok(descr.into_iter().enumerate().map(|(i, desc)| {
            if let Ok(arrays) = self.get_data(i as u64) {
                self.make_spectrum(desc, arrays.unwrap_or_default())
            } else {
                self.make_spectrum(desc, Default::default())
            }
        }))
    }

    /// Get the a complete entry at the specified `index`
    fn get(&mut self, index: usize) -> Option<Self::Item> {
        let meta = self.get_metadata(index as u64).ok()??;
        let data = self.get_data(index as u64).ok()?.unwrap_or_default();
        Some(self.make_spectrum(meta, data))
    }

    /// Construct an entry
    fn make_spectrum(&self, description: SpectrumDescription, arrays: BinaryArrayMap)
    -> Self::Item;

    /// Retrieve multiple spectra by index, internally scheduling the reads more efficiently.
    ///
    /// This method can be faster than a series of calls to [`Self::get`] in a random order, but
    /// it has some overhead involved.
    fn get_batch(&mut self, indices: impl IntoIterator<Item = usize>) -> Option<Vec<Self::Item>> {
        let mut ii: Vec<(usize, usize)> = indices.into_iter().enumerate().collect();
        let n = ii.len();
        ii.sort_by(|a, b| a.1.cmp(&b.1));
        let mut spectra: Vec<_> = Vec::with_capacity(n);
        let cap = spectra.spare_capacity_mut();
        for (origin_idx, spec_idx) in ii {
            cap[origin_idx].write(self.get(spec_idx)?);
        }
        unsafe { spectra.set_len(n) };
        Some(spectra)
    }

    /// Get access the [`CacheBuffer`]
    fn data_cache_mut(&mut self) -> &mut CacheBuffer;

    /// Read an entry from the data cache, potentially updating the cache.
    ///
    /// This calls [`Self::data_cache_mut`].
    fn read_data_cache(
        &mut self,
        row_group_index: usize,
        spectrum_index: u64,
    ) -> io::Result<&mut DataCacheBlock> {
        let cache_hit = self
            .data_cache_mut()
            .contains(row_group_index, spectrum_index);

        if cache_hit {
            log::trace!("Spectrum data cache hit {row_group_index:?}:{spectrum_index}");
            Ok(self
                .data_cache_mut()
                .get_mut(row_group_index, spectrum_index)
                .unwrap())
        } else {
            log::trace!("Spectrum data cache miss {row_group_index:?}:{spectrum_index}");
            if let Some(cache) =
                DataCacheBlock::load_data_for_facet(self, row_group_index, spectrum_index)?
            {
                let data_cache = self.data_cache_mut();
                data_cache.accept(cache);
                Ok(data_cache.get_mut(row_group_index, spectrum_index).unwrap())
            } else {
                Err(io::Error::other(format!(
                    "Failed to load data cache for {row_group_index:?} {spectrum_index}"
                )))
            }
        }
    }
}

pub struct FacetIter<T: MzPeakSpectrumFacet> {
    source: T,
    index: usize,
}

impl<T: MzPeakSpectrumFacet> Iterator for FacetIter<T> {
    type Item = T::Item;

    fn next(&mut self) -> Option<Self::Item> {
        self.read_next()
    }
}

impl<T: MzPeakSpectrumFacet> FacetIter<T> {
    pub fn new(source: T, index: usize) -> Self {
        Self { source, index }
    }

    fn read_next(&mut self) -> Option<T::Item> {
        let i = self.index;
        self.index += 1;
        self.source.get(i)
    }
}

/// A [`MzPeakSpectrumFacet`] for wavelength spectra
pub struct MzPeakWavelengthSpectrumFacet<
    'a,
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
>(
    &'a MzPeakReaderTypeOfSource<T, C, D>,
    CacheBuffer,
    Option<Arc<Vec<SpectrumDescription>>>,
);

impl<
    'a,
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> IntoIterator for MzPeakWavelengthSpectrumFacet<'a, T, C, D>
{
    type Item = <Self as MzPeakSpectrumFacet>::Item;

    type IntoIter = FacetIter<Self>;

    fn into_iter(self) -> Self::IntoIter {
        FacetIter::new(self, 0)
    }
}

impl<
    'a,
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> MzPeakSpectrumFacet for MzPeakWavelengthSpectrumFacet<'a, T, C, D>
{
    type Source = T;
    type MetadataIndex = WavelengthSpectrumIndex;
    type Metadata = WavelengthSpectrumMetadataFacet;
    type Item = MultiLayerSpectrum;

    fn buffer_context(&self) -> BufferContext {
        BufferContext::WavelengthSpectrum
    }

    fn has_facet(&self) -> bool {
        self.0.handle.wavelength_spectrum_metadata().is_some()
    }

    fn metadata_index(&self) -> &Self::MetadataIndex {
        self.0
            .query_indices
            .wavelength_spectrum_index
            .as_ref()
            .unwrap()
    }

    fn metadata(&self) -> &Self::Metadata {
        self.0.metadata.wavelength_spectra.as_deref().unwrap()
    }

    fn metadata_reader(
        &self,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>> {
        self.0.handle.wavelength_spectrum_metadata().unwrap()
    }

    fn data_reader(
        &self,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>> {
        self.0.handle.wavelength_spectrum_data().unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::NotFound, "Wavelength data entry not found")))
    }

    fn detail_level(&self) -> DetailLevel {
        *self.0.detail_level()
    }

    fn data_cache_mut(&mut self) -> &mut CacheBuffer {
        &mut self.1
    }

    fn make_spectrum(
        &self,
        description: SpectrumDescription,
        arrays: BinaryArrayMap,
    ) -> Self::Item {
        MultiLayerSpectrum::new(description, Some(arrays), None, None)
    }

    fn metadata_scan_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>
    {
        self.0.handle.wavelength_spectrum_metadata_scans()
    }

    fn metadata_precursor_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>
    {
        None
    }

    fn metadata_selected_ion_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>
    {
        None
    }

    fn metadata_cache(&self) -> Option<&Arc<Vec<SpectrumDescription>>> {
        self.2.as_ref()
    }

    fn cache_metadata(&mut self, metadata_collection: Arc<Vec<SpectrumDescription>>) {
        self.2 = Some(metadata_collection);
    }
}

/// A [`MzPeakSpectrumFacet`] for mass spectra
pub struct MzPeakMassSpectrumFacet<
    'a,
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
>(
    &'a MzPeakReaderTypeOfSource<T, C, D>,
    CacheBuffer,
    Option<Arc<Vec<SpectrumDescription>>>,
);

impl<
    'a,
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> IntoIterator for MzPeakMassSpectrumFacet<'a, T, C, D>
{
    type Item = <Self as MzPeakSpectrumFacet>::Item;

    type IntoIter = FacetIter<Self>;

    fn into_iter(self) -> Self::IntoIter {
        FacetIter::new(self, 0)
    }
}

impl<
    'a,
    T: ArchiveSource,
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> MzPeakSpectrumFacet for MzPeakMassSpectrumFacet<'a, T, C, D>
{
    type Source = T;
    type MetadataIndex = SpectrumMetadataIndex;
    type Metadata = SpectrumMetadataFacet;
    type Item = MultiLayerSpectrum<C, D>;

    fn buffer_context(&self) -> BufferContext {
        BufferContext::Spectrum
    }

    fn has_facet(&self) -> bool {
        self.0.handle.has_entry(&EntityType::Spectrum, &DataKind::Metadata)
    }

    fn metadata_cache(&self) -> Option<&Arc<Vec<SpectrumDescription>>> {
        self.2.as_ref()
    }

    fn cache_metadata(&mut self, metadata_collection: Arc<Vec<SpectrumDescription>>) {
        self.2 = Some(metadata_collection);
    }

    fn metadata_index(&self) -> &Self::MetadataIndex {
        &self.0.query_indices.spectrum
    }

    fn metadata(&self) -> &Self::Metadata {
        &self.0.metadata.spectra
    }

    fn metadata_reader(
        &self,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>> {
        self.0.handle.spectrum_metadata()
    }

    fn data_reader(
        &self,
    ) -> io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>> {
        self.0.handle.spectrum_data()
    }

    fn detail_level(&self) -> DetailLevel {
        *self.0.detail_level()
    }

    fn data_cache_mut(&mut self) -> &mut CacheBuffer {
        &mut self.1
    }

    fn make_spectrum(
        &self,
        description: SpectrumDescription,
        arrays: BinaryArrayMap,
    ) -> Self::Item {
        MultiLayerSpectrum::new(description, Some(arrays), None, None)
    }

    fn metadata_scan_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>
    {
        optional_facet(self.0.handle.spectrum_metadata_scans())
    }

    fn metadata_precursor_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>
    {
        optional_facet(self.0.handle.spectrum_metadata_precursors())
    }

    fn metadata_selected_ion_reader(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchReaderBuilder<<Self::Source as ArchiveSource>::File>>>
    {
        optional_facet(self.0.handle.spectrum_metadata_selected_ions())
    }
}

impl<
    C: CentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
    D: DeconvolutedCentroidLike + BuildArrayMapFrom + BuildFromArrayMap,
> MzPeakReaderTypeOfSource<DispatchArchiveSource, C, D>
{
    /// Create a memory-mapped reader for `handle`.
    ///
    /// A memory-mapped reader may be faster in some circumstances, but the caller **MUST** ensure the
    /// file being read is not modified while the memory mapped reader is open. This is beyond the scope
    /// of this library to ensure.
    ///
    /// # Safety
    /// See the safety notes on [`memmap2::Mmap`] for more explanation on why this operation is unsafe.
    pub unsafe fn memmap(handle: fs::File, path: Option<PathBuf>) -> io::Result<Self> {
        let mem = unsafe { ArchiveReader::memmap(handle)? };
        Self::from_archive_reader(mem, path)
    }

    pub fn from_buf(buf: bytes::Bytes) -> io::Result<Self> {
        let mem = DispatchArchiveSource::MemoryMapZip(ZipArchiveBytesSource::new(buf)?);
        let mem = ArchiveReader::from_archive(mem)?;
        Self::from_archive_reader(mem, None)
    }
}

pub type MzPeakReaderType<C, D> = MzPeakReaderTypeOfSource<DispatchArchiveSource, C, D>;
pub type UnpackedMzPeakReaderType<C, D> = MzPeakReaderTypeOfSource<DirectorySource, C, D>;

pub type MzPeakReader =
    MzPeakReaderTypeOfSource<DispatchArchiveSource, CentroidPeak, DeconvolutedPeak>;
pub type UnpackedMzPeakReader =
    MzPeakReaderTypeOfSource<DirectorySource, CentroidPeak, DeconvolutedPeak>;

#[cfg(feature = "async")]
pub use object_store_async::{AsyncMzPeakReader, AsyncMzPeakReaderType};

#[cfg(test)]
mod test {
    use crate::archive::MzPeakArchiveType;

    use super::*;
    use mzdata::spectrum::{ChromatogramLike, RefPeakDataLevel, SignalContinuity};

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::chunked("small.chunked.mzpeak")]
    #[case::numpress("small.numpress.mzpeak")]
    fn test_read_spectrum(#[case] path: &str) -> io::Result<()> {
        let mut reader = MzPeakReader::new(path)?;
        let descr = reader.get_spectrum(0).unwrap();
        assert_eq!(descr.index(), 0);
        assert_eq!(descr.signal_continuity(), SignalContinuity::Profile);
        let arr = descr.raw_arrays().and_then(|a| a.mzs().ok()).unwrap();
        assert_eq!(arr.len(), 13589);
        if descr.ms_level() > 1 {
            assert_eq!(descr.precursor_iter().count(), 1);
            assert_eq!(descr.precursor().unwrap().ions.len(), 1);
        }
        let descr = reader.get_spectrum(5).unwrap();
        assert_eq!(descr.index(), 5);
        assert_eq!(descr.peaks().len(), 650);
        if descr.ms_level() > 1 {
            assert_eq!(descr.precursor_iter().count(), 1);
            assert_eq!(descr.precursor().unwrap().ions.len(), 1);
            assert!(descr.precursor().unwrap().activation.energy > 0.0);
            assert!(descr.precursor().unwrap().activation.method().is_some());
        }
        let descr = reader.get_spectrum(25).unwrap();
        assert_eq!(descr.index(), 25);
        assert_eq!(descr.peaks().len(), 789);
        if descr.ms_level() > 1 {
            assert_eq!(descr.precursor_iter().count(), 1);
            assert_eq!(descr.precursor().unwrap().ions.len(), 1);
        }
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::chunked("small.chunked.mzpeak")]
    #[case::numpress("small.numpress.mzpeak")]
    fn test_integrity_check(#[case] path: &str) -> io::Result<()> {
        let reader = MzPeakReader::new(path)?;
        let (state, failed) = reader.check_archive_integrity()?;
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
    #[rstest::rstest]
    fn test_read_spectrum_memmap() -> io::Result<()> {
        let mut reader = unsafe { MzPeakReader::memmap(fs::File::open("small.mzpeak")?, None)? };
        let descr = reader.get_spectrum(0).unwrap();
        assert_eq!(descr.index(), 0);
        assert_eq!(descr.signal_continuity(), SignalContinuity::Profile);
        assert_eq!(descr.peaks().len(), 13589);
        if descr.ms_level() > 1 {
            assert_eq!(descr.precursor_iter().count(), 1);
            assert_eq!(descr.precursor().unwrap().ions.len(), 1);
        }
        let descr = reader.get_spectrum(5).unwrap();
        assert_eq!(descr.index(), 5);
        assert_eq!(descr.peaks().len(), 650);
        if descr.ms_level() > 1 {
            assert_eq!(descr.precursor_iter().count(), 1);
            assert_eq!(descr.precursor().unwrap().ions.len(), 1);
        }
        let descr = reader.get_spectrum(25).unwrap();
        if descr.ms_level() > 1 {
            assert_eq!(descr.precursor_iter().count(), 1);
            assert_eq!(descr.precursor().unwrap().ions.len(), 1);
        }
        assert_eq!(descr.index(), 25);
        assert_eq!(descr.peaks().len(), 789);

        reader.start_from_index(10)?;
        let spec = reader.next().unwrap();
        assert_eq!(spec.index(), 10);

        reader.start_from_id(spec.id())?;
        let spec2 = reader.next().unwrap();
        assert_eq!(spec2.id(), spec.id());
        assert_eq!(spec2.index(), spec.index());

        assert!(matches!(*reader.detail_level(), DetailLevel::Full));
        reader.set_detail_level(DetailLevel::MetadataOnly);
        let meta = reader.get_spectrum_by_id(&descr.id()).unwrap();
        assert_eq!(meta.id(), descr.id());
        assert_eq!(meta.index(), descr.index());
        assert_eq!(meta.description(), descr.description());
        matches!(meta.peaks(), RefPeakDataLevel::Missing);
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::packed_chunks("small.chunked.mzpeak")]
    fn test_tic(#[case] path: &str) -> io::Result<()> {
        let mut reader = MzPeakReader::new(path)?;
        let tic = reader.encoded_tic()?;
        assert_eq!(tic.index(), 0);
        assert_eq!(tic.time()?.len(), 48);

        let tic = reader.get_chromatogram(0).unwrap();
        assert_eq!(tic.index(), 0);
        assert_eq!(tic.time()?.len(), 48);

        let tic = reader.get_chromatogram_by_id("TIC").unwrap();
        assert_eq!(tic.index(), 0);
        assert_eq!(tic.time()?.len(), 48);

        let bpc = reader.encoded_bpc()?;
        assert_eq!(bpc.index(), 1);
        assert_eq!(bpc.time()?.len(), 48);
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::packed_chunks("small.chunked.mzpeak")]
    fn test_read_mz_range(#[case] path: &str) -> io::Result<()> {
        let reader = MzPeakReader::new(path).unwrap();
        let (min, max) = reader.observed_mz_range();
        let expected_min = 162.24594116210938;
        let expected_max = 2000.0099466203774;
        assert!(min.is_some());
        let min = min.unwrap();
        let err = (min - expected_min).abs();
        assert!(
            err < 1e-6,
            "The observed error {err} from |{min} - {expected_min}| is too large"
        );
        assert!(max.is_some());
        let max = max.unwrap();
        let err = (max - expected_max).abs();
        assert!(
            err < 1e-6,
            "The observed error {err} from |{max} - {expected_min}| is too large"
        );
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::packed_chunks("small.chunked.mzpeak")]
    fn test_read_chromatogram(#[case] path: &str) -> io::Result<()> {
        let mut reader = MzPeakReader::new(path).unwrap();
        let tic = reader.get_chromatogram_by_index(0).unwrap();
        assert_eq!(tic.index(), 0);
        assert_eq!(tic.time()?.len(), 48);
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::packed_chunks("small.chunked.mzpeak")]
    fn test_load_all_metadata(#[case] path: &str) -> io::Result<()> {
        let reader = MzPeakReader::new(path)?;
        let out = reader.load_all_spectrum_metadata_impl()?;
        assert_eq!(out.len(), 48);
        assert!(out.iter().any(|p| !p.precursor.is_empty()));
        let mut decoder = TimeIndexDecoder::new(
            SimpleInterval::new(0.0, 1.0),
            Some(SimpleInterval::new(0, 1)),
        );
        decoder.from_descriptions(&out);
        let (time_index, mask) = decoder.finish();
        assert!(time_index.len() > 5);
        assert!((mask.index_range.end - mask.index_range.start) > 5);
        assert!(mask.sparse_includes.is_some());

        let mut decoder = TimeIndexDecoder::new(SimpleInterval::new(0.0, 1.0), None);
        decoder.from_descriptions(&out);
        let (time_index, mask) = decoder.finish();
        assert!(time_index.len() > 5);
        assert!((mask.index_range.end - mask.index_range.start) > 5);
        assert!(mask.sparse_includes.is_none());
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::packed_chunks("small.chunked.mzpeak")]
    fn test_load_all_chromatogram_metadata(#[case] path: &str) -> io::Result<()> {
        let reader = MzPeakReader::new(path)?;
        let out = reader.load_all_chromatgram_metadata_impl()?;
        assert_eq!(out.len(), 1);
        // This is just a wrapper around `load_all_chromatgram_metadata_impl` currently.
        assert_eq!(ChromatogramSource::count_chromatograms(&reader), 1);
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    #[case::packed_chunks("small.chunked.mzpeak")]
    fn test_chromatogram_metadata_cache(#[case] path: &str) -> io::Result<()> {
        let mut reader = MzPeakReader::new(path)?;
        let expected = reader.load_all_chromatgram_metadata_impl()?;
        assert!(reader.chromatogram_metadata_cache.is_none());

        // Point lookups fill the cache and agree with the uncached decoder
        let first = reader.get_chromatogram_metadata(0)?.unwrap();
        assert_eq!(first.id, expected[0].id);
        assert_eq!(first.index, expected[0].index);
        assert_eq!(
            reader.chromatogram_metadata_cache.as_ref().map(|v| v.len()),
            Some(expected.len())
        );
        assert!(
            reader
                .get_chromatogram_metadata(expected.len() as u64)?
                .is_none()
        );

        // Bulk access borrows from the cache rather than rebuilding it
        let all = reader.load_all_chromatogram_metadata()?.unwrap();
        let bulk_ptr = all.as_ptr();
        assert_eq!(all.len(), expected.len());
        assert!(std::ptr::eq(
            bulk_ptr,
            reader
                .chromatogram_metadata_cache
                .as_ref()
                .unwrap()
                .as_ptr()
        ));

        let by_id = reader.get_chromatogram_by_id(&expected[0].id).unwrap();
        assert_eq!(by_id.index(), expected[0].index);
        assert!(
            reader
                .get_chromatogram_by_id("no such chromatogram")
                .is_none()
        );
        Ok(())
    }

    #[test_log::test]
    fn test_wavelength_metadata_cache_absent() -> io::Result<()> {
        // A file without a wavelength facet caches an empty list and yields no spectra
        let mut reader = MzPeakReader::new("small.mzpeak")?;
        assert!(reader.wavelength_spectrum_metadata_cache.is_none());
        assert!(reader.get_wavelength_spectrum_metadata(0)?.is_none());
        let all = reader.load_all_wavelength_spectrum_metadata()?.unwrap();
        assert!(all.is_empty());
        assert!(reader.wavelength_spectrum_metadata_cache.is_some());
        assert!(reader.get_wavelength_spectrum_metadata(0)?.is_none());
        Ok(())
    }

    #[test_log::test]
    fn test_wavelength_metadata_cache() -> io::Result<()> {
        let mut reader = MzPeakReader::new("has_uv.mzpeak")?;
        let expected = reader.load_all_wavelength_spectrum_metadata_impl()?;
        assert!(!expected.is_empty());
        let first = reader.get_wavelength_spectrum_metadata(0)?.unwrap();
        assert_eq!(first.id, expected[0].id);

        let all = reader.load_all_wavelength_spectrum_metadata()?.unwrap();
        assert_eq!(all.len(), expected.len());

        // Cached lookups match the uncached facet path
        let last = expected.len() - 1;
        let cached = reader
            .get_wavelength_spectrum_metadata(last as u64)?
            .unwrap();
        assert_eq!(cached.id, expected[last].id);
        assert!(
            reader
                .get_wavelength_spectrum_metadata(expected.len() as u64)?
                .is_none()
        );
        Ok(())
    }

    #[test_log::test]
    #[rstest::rstest]
    #[case::packed("small.mzpeak")]
    #[case::unpacked("small.unpacked.mzpeak")]
    fn test_eic(#[case] path: &str) -> io::Result<()> {
        let mut reader = MzPeakReader::new(path)?;

        let (it, _time_index) =
            reader.extract_signal(0.3..0.4, Some((800.0..820.0).into()), None, None)?;

        let mut k = 0;
        for batch in it.flatten() {
            assert_eq!(batch.column(0).as_struct().num_columns(), 3);
            assert!(batch.num_rows() > 0);
            k += batch.num_rows();
        }
        assert!(k > 0);
        // Includes the reconstructed zero-intensity flanks, just as the chunked layout does.
        assert_eq!(k, 689);

        let (it, _) = reader.query_peaks(
            0.3..0.4,
            Some((800.0..820.0).into()),
            None,
            Some((2u8..10).into()),
        )?;
        k = 0;
        for batch in it.flatten() {
            assert_eq!(batch.column(0).as_struct().num_columns(), 3);
            assert!(batch.num_rows() > 0);
            k += batch.num_rows();
        }
        assert!(k > 0);
        // All MSn spectra are centroids, no null padding
        assert_eq!(k, 96);
        Ok(())
    }

    #[test_log::test]
    fn test_eic_chunked() -> io::Result<()> {
        let mut reader = MzPeakReader::new("small.chunked.mzpeak")?;
        let k_models_defined = reader
            .metadata
            .spectra
            .mz_model_deltas
            .iter()
            .filter(|v| v.is_some())
            .count();
        assert!(k_models_defined > 0);
        let (it, _time_index) =
            reader.extract_signal(0.3..0.4f64, Some((800.0..820.0).into()), None, None)?;

        let mut k = 0;
        for batch in it.flatten() {
            assert_eq!(batch.column(0).as_struct().num_columns(), 3);
            assert!(batch.num_rows() > 0);
            let root = batch.column(0).as_struct();
            let names = root.column_names();
            assert_eq!(names, ["spectrum_index", "mz", "intensity"]);
            k += batch.num_rows();
        }
        assert!(k > 0);
        // Does not drop null points
        assert_eq!(k, 689);

        let (it, _) = reader.query_peaks(
            0.3..0.4,
            Some((800.0..820.0).into()),
            None,
            Some((2u8..10).into()),
        )?;
        k = 0;
        for batch in it.flatten() {
            assert_eq!(batch.column(0).as_struct().num_columns(), 3);
            assert!(batch.num_rows() > 0);
            k += batch.num_rows();
        }
        assert!(k > 0);
        // All MSn spectra are centroids, no null padding
        assert_eq!(k, 96);

        let (it, _time_index) =
            reader.query_peaks(0.3..0.4, Some((800.0..820.0).into()), None, None)?;

        k = 0;
        for batch in it.flatten() {
            assert_eq!(batch.column(0).as_struct().num_columns(), 3);
            assert!(batch.num_rows() > 0);
            k += batch.num_rows();
        }
        assert!(k > 0);
        assert_eq!(k, 189);
        Ok(())
    }

    #[test_log::test]
    fn test_index_read() -> io::Result<()> {
        let reader = MzPeakReader::new("small.chunked.mzpeak")?;
        let index = reader.file_index();
        let e = index
            .iter()
            .find(|e| e.archive_type() == MzPeakArchiveType::SpectrumPeakDataArrays);
        assert!(e.is_some());
        Ok(())
    }

    #[test_log::test]
    fn test_read_peaks_of() -> io::Result<()> {
        let mut reader = MzPeakReader::new("small.chunked.mzpeak")?;

        let peaks = reader.get_spectrum_peaks_for(1)?.unwrap();
        assert!(peaks.len() > 0);
        Ok(())
    }

    #[test_log::test]
    fn test_read_grids() -> io::Result<()> {
        let reader = MzPeakReader::new("diaPASEF.grid.mzpeak")?;
        let ref_reader = MzPeakReader::new("diaPASEF.ref.mzpeak")?;

        for (test, reference) in reader.zip(ref_reader) {
            assert_eq!(test.id(), reference.id());
            assert_eq!(test.index(), reference.index());
            let test_arrs = test.raw_arrays().unwrap();
            let ref_arrs = reference.raw_arrays().unwrap();
            for (k, v) in test_arrs.iter() {
                let r = ref_arrs.get(k).unwrap();
                for (i, (a, b)) in r
                    .to_f64()
                    .unwrap()
                    .iter()
                    .zip(v.to_f64().unwrap().iter())
                    .enumerate()
                {
                    let e = *a - *b;
                    assert!(
                        e.abs() < 1e-6,
                        "{e} = {a} - {b} at {i} for {k} in {}",
                        test.id()
                    );
                }
            }
        }

        Ok(())
    }
}


fn restore_processing_references(
    arrays: &mut BinaryArrayMap,
    params: &[mzdata::Param],
    index: Option<&crate::buffer_descriptors::ArrayIndex>,
) {
    use mzdata::params::ParamValue;
    if let Some(index) = index {
        for (kind, array) in arrays.iter_mut() {
            if let Some(reference) = index.get(kind).and_then(|entry| entry.data_processing_id.clone()) {
                array.set_data_processing_reference(Some(reference));
            }
        }
    }
    let Some(param) = params.iter().find(|p| p.accession.is_none() && p.name == crate::param::ARRAY_PROCESSING_PARAM) else {
        return;
    };
    let value = param.value.as_str();
    let Ok(overrides) = serde_json::from_str::<Vec<(ArrayType, Box<str>)>>(&value) else {
        return;
    };
    for (kind, reference) in overrides {
        if let Some(array) = arrays.get_mut(&kind) {
            array.set_data_processing_reference(Some(reference));
        }
    }
}

/// VENDORED PATCH (mzPeakConverter, Draft 6): one row of `spectra_metadata_products.parquet`, as
/// stored ([`MzPeakReader::spectrum_products`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SpectrumProduct {
    pub window_present: bool,
    pub parameters: Vec<ProductParameter>,
    pub window_parameters: Vec<ProductParameter>,
    pub source_index: u64,
    pub precursor_index: Option<u64>,
    pub product_index: Option<u64>,
    pub target: Option<f64>,
    pub lower_offset: Option<f64>,
    pub upper_offset: Option<f64>,
}

/// A registered or user-defined product parameter as stored on disk.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProductParameter {
    pub name: String,
    pub accession: Option<String>,
    pub unit: Option<String>,
    #[serde(default)]
    pub value: serde_json::Value,
}

fn product_parameters_at(
    column: Option<&arrow::array::ArrayRef>,
    row: usize,
) -> io::Result<Vec<ProductParameter>> {
    use arrow::array::{Array, AsArray};
    use arrow::datatypes::{Float64Type, Int64Type};
    let Some(column) = column.filter(|c| c.is_valid(row)) else { return Ok(Vec::new()) };
    let list = column
        .as_list_opt::<i32>()
        .map(|a| a.value(row))
        .or_else(|| column.as_list_opt::<i64>().map(|a| a.value(row)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "product parameters must be a list"))?;
    let params = list.as_struct_opt().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "product parameters must contain structs")
    })?;
    fn text(c: Option<&arrow::array::ArrayRef>, row: usize) -> Option<String> {
        let c = c.filter(|c| c.is_valid(row))?;
        c.as_string_opt::<i32>()
            .map(|a| a.value(row))
            .or_else(|| c.as_string_opt::<i64>().map(|a| a.value(row)))
            .map(str::to_owned)
    }
    let values = params.column_by_name("value").and_then(|a| a.as_struct_opt());
    let mut out = Vec::with_capacity(params.len());
    for i in (0..params.len()).filter(|&i| params.is_valid(i)) {
        let get = |name: &str| values.filter(|a| a.is_valid(i))
            .and_then(|a| a.column_by_name(name)).filter(|a| a.is_valid(i));
        let value = if let Some(v) = text(get("string"), i) {
            v.into()
        } else if let Some(v) = get("integer").and_then(|a| a.as_primitive_opt::<Int64Type>()) {
            v.value(i).into()
        } else if let Some(v) = get("float").and_then(|a| a.as_primitive_opt::<Float64Type>()) {
            serde_json::Number::from_f64(v.value(i)).map_or_else(|| v.value(i).to_string().into(), Into::into)
        } else if let Some(v) = get("boolean").and_then(|a| a.as_boolean_opt()) {
            v.value(i).into()
        } else {
            serde_json::Value::Null
        };
        out.push(ProductParameter {
            name: text(params.column_by_name("name"), i).unwrap_or_default(),
            accession: text(params.column_by_name("accession"), i),
            unit: text(params.column_by_name("unit"), i),
            value,
        });
    }
    Ok(out)
}

/// The spectrum products of an archive, and what its rows state that [`SpectrumProduct`] does not
/// hold.
#[derive(Debug, Clone, Default)]
pub struct SpectrumProducts {
    pub rows: Vec<SpectrumProduct>,
    pub uninterpreted: Vec<String>,
}
