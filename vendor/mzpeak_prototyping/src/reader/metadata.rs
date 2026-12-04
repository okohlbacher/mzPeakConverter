use std::{
    collections::{HashMap, HashSet},
    io,
    ops::Deref,
    sync::{Arc, OnceLock, atomic::{AtomicBool, Ordering}},
};

use crate::{
    BufferContext, archive::{ArchiveReader, ArchiveSource, DataKind, FileIndex}, buffer_descriptors::{ArrayIndex, SerializedArrayIndex, arrow_to_array_type}, constants::{
        CHROMATOGRAM, CHROMATOGRAM_ARRAY_INDEX, INDEX,
        PRECURSOR, SCAN, SELECTED_ION, SOURCE_INDEX, SPECTRUM,
        SPECTRUM_ARRAY_INDEX, SPECTRUM_INDEX, WAVELENGTH_SPECTRUM_ARRAY_INDEX,
    }, filter::RegressionDeltaModel, param::MetadataMapping, peak_series::BufferFormat, reader::{
        index::{QueryIndex, SpectrumChunkIndex, SpectrumDataIndex, SpectrumMetadataIndexLike, SpectrumPointIndex}, utils::MaskSet, visitor::{
            CompoundIndexVisitor, DoubleIndexed, Indexed, MzChromatogramBuilder,
            MzPrecursorVisitor, MzScanVisitor, MzSelectedIonVisitor, MzSpectrumVisitor, SelectedIonMetadata,
        },
    },
};
use arrow::{
    array::{Array, AsArray, RecordBatch, StructArray, UInt64Array},
    datatypes::{DataType, Float32Type, Float64Type, Int32Type, Int64Type, UInt32Type, UInt64Type},
};
use identity_hash::BuildIdentityHasher;
use itertools::Itertools;
use mzdata::{
    curie, io::OffsetIndex, meta, prelude::*, spectrum::{
        ArrayType, BinaryDataArrayType, ChromatogramDescription, DataArray, Precursor, ScanEvent,
        SpectrumDescription,
    }
};
use mzpeaks::coordinate::SimpleInterval;
use parquet::{
    arrow::{
        ProjectionMask,
        arrow_reader::{
            ArrowPredicateFn, ArrowReaderBuilder, ParquetRecordBatchReaderBuilder, RowSelection,
        },
    },
    file::{
        metadata::ParquetMetaData,
        reader::ChunkReader,
    },
    schema::types::SchemaDescPtr,
};

#[derive(Debug, Default)]
pub struct PrecursorAssociationWarnings {
    ambiguous: AtomicBool,
    orphaned: AtomicBool,
}

pub trait ReaderFacetMetadataLike {
    fn array_indices(&self) -> &Arc<ArrayIndex>;
    fn id_index(&self) -> &OffsetIndex;
    fn id_for_index(&self, index: u64) -> Option<&str> {
        let (id, stored_index) = self.id_index().get_index(usize::try_from(index).ok()?)?;
        (index == stored_index).then_some(id)
    }
    fn precursor_association_warnings(&self) -> Option<&PrecursorAssociationWarnings> {
        None
    }
    fn primary_metadata_map(&self) -> Option<&MetadataMapping>;
    fn precursor_metadata_map(&self) -> Option<&MetadataMapping>;
    fn scan_metadata_map(&self) -> Option<&MetadataMapping>;
    fn selected_ion_metadata_map(&self) -> Option<&MetadataMapping>;
    fn auxiliary_array_counts(&self) -> &[u32];
}

#[derive(Debug, Clone, Default)]
pub struct SpectrumMetadataFacet {
    pub(crate) array_indices: Arc<ArrayIndex>,
    pub(crate) id_index: OffsetIndex,
    sparse_id_ordinals: OnceLock<HashMap<u64, usize, BuildIdentityHasher<u64>>>,
    precursor_association_warnings: Arc<PrecursorAssociationWarnings>,
    pub(crate) mz_model_deltas: Vec<Option<Vec<f64>>>,
    pub(crate) auxiliary_array_counts: Vec<u32>,
    pub(crate) spectrum_metadata_map: Option<MetadataMapping>,
    pub(crate) scan_metadata_map: Option<MetadataMapping>,
    pub(crate) precursor_metadata_map: Option<MetadataMapping>,
    pub(crate) selected_ion_metadata_map: Option<MetadataMapping>,
    pub(crate) peak_indices: Option<PeakMetadata>,
    pub(crate) data_point_counts: Vec<u64>,
    pub(crate) peak_counts: Vec<u64>,
    /// Per-spectrum sqrt-grid pairs (`tof_c0`, `tof_c1`) keyed by spectrum index, loaded on the
    /// first range query over a grid-encoded point facet (`None` = not loaded yet). Range queries
    /// reconstruct m/z batch-wise and cannot fetch one metadata row per spectrum.
    pub(crate) grid_coefficients: Option<HashMap<u64, (f64, f64)>>,
}

impl ReaderFacetMetadataLike for SpectrumMetadataFacet {
    fn array_indices(&self) -> &Arc<ArrayIndex> {
        &self.array_indices
    }

    fn id_index(&self) -> &OffsetIndex {
        &self.id_index
    }

    fn id_for_index(&self, index: u64) -> Option<&str> {
        if let Some((id, stored_index)) = usize::try_from(index).ok().and_then(|ordinal| self.id_index.get_index(ordinal)) {
            if stored_index == index {
                return Some(id);
            }
        }
        let sparse = self.sparse_id_ordinals.get_or_init(|| {
            self.id_index.iter().enumerate().map(|(ordinal, (_, &index))| (index, ordinal)).collect()
        });
        let ordinal = *sparse.get(&index)?;
        self.id_index.get_index(ordinal).map(|(id, _)| id)
    }

    fn precursor_association_warnings(&self) -> Option<&PrecursorAssociationWarnings> {
        Some(&self.precursor_association_warnings)
    }

    fn primary_metadata_map(&self) -> Option<&MetadataMapping> {
        self.spectrum_metadata_map.as_ref()
    }

    fn scan_metadata_map(&self) -> Option<&MetadataMapping> {
        self.scan_metadata_map.as_ref()
    }

    fn precursor_metadata_map(&self) -> Option<&MetadataMapping> {
        self.precursor_metadata_map.as_ref()
    }

    fn selected_ion_metadata_map(&self) -> Option<&MetadataMapping> {
        self.selected_ion_metadata_map.as_ref()
    }

    fn auxiliary_array_counts(&self) -> &[u32] {
        &self.auxiliary_array_counts
    }
}

impl SpectrumMetadataFacet {
    pub fn new(
        spectrum_array_indices: Arc<ArrayIndex>,
        spectrum_id_index: OffsetIndex,
        mz_model_deltas: Vec<Option<Vec<f64>>>,
        spectrum_auxiliary_array_counts: Vec<u32>,
        spectrum_metadata_map: Option<MetadataMapping>,
        scan_metadata_map: Option<MetadataMapping>,
        precursor_metadata_map: Option<MetadataMapping>,
        selected_ion_metadata_map: Option<MetadataMapping>,
        peak_indices: Option<PeakMetadata>,
        data_point_counts: Vec<u64>,
        peak_counts: Vec<u64>,
    ) -> Self {
        Self {
            array_indices: spectrum_array_indices,
            id_index: spectrum_id_index,
            sparse_id_ordinals: OnceLock::new(),
            precursor_association_warnings: Arc::default(),
            mz_model_deltas,
            auxiliary_array_counts: spectrum_auxiliary_array_counts,
            spectrum_metadata_map,
            scan_metadata_map,
            precursor_metadata_map,
            selected_ion_metadata_map,
            peak_indices,
            data_point_counts,
            peak_counts,
            grid_coefficients: None,
        }
    }

    pub fn data_point_counts(&self) -> &[u64] {
        &self.data_point_counts
    }

    pub fn peak_counts(&self) -> &[u64] {
        &self.peak_counts
    }
}

#[derive(Debug, Clone, Default)]
pub struct WavelengthSpectrumMetadataFacet {
    pub(crate) array_indices: Arc<ArrayIndex>,
    pub(crate) id_index: OffsetIndex,
    pub(crate) auxiliary_array_counts: Vec<u32>,
    pub(crate) spectrum_metadata_map: Option<MetadataMapping>,
    pub(crate) scan_metadata_map: Option<MetadataMapping>,
}

impl ReaderFacetMetadataLike for WavelengthSpectrumMetadataFacet {
    fn array_indices(&self) -> &Arc<ArrayIndex> {
        &self.array_indices
    }

    fn id_index(&self) -> &OffsetIndex {
        &self.id_index
    }

    fn primary_metadata_map(&self) -> Option<&MetadataMapping> {
        self.spectrum_metadata_map.as_ref()
    }

    fn scan_metadata_map(&self) -> Option<&MetadataMapping> {
        self.scan_metadata_map.as_ref()
    }

    fn precursor_metadata_map(&self) -> Option<&MetadataMapping> {
        None
    }

    fn selected_ion_metadata_map(&self) -> Option<&MetadataMapping> {
        None
    }

    fn auxiliary_array_counts(&self) -> &[u32] {
        &self.auxiliary_array_counts
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChromatogramMetadataFacet {
    pub(crate) array_indices: Arc<ArrayIndex>,
    pub(crate) id_index: OffsetIndex,
    pub(crate) auxiliary_array_counts: Vec<u32>,
    pub(crate) chromatogram_metadata_map: Option<MetadataMapping>,
    pub(crate) precursor_metadata_map: Option<MetadataMapping>,
    pub(crate) product_metadata_map: Option<MetadataMapping>,
    pub(crate) selected_ion_metadata_map: Option<MetadataMapping>,
}

impl ChromatogramMetadataFacet {
    pub fn new(
        array_indices: Arc<ArrayIndex>,
        id_index: OffsetIndex,
        auxiliary_array_counts: Vec<u32>,
        chromatogram_metadata_map: Option<MetadataMapping>,
        precursor_metadata_map: Option<MetadataMapping>,
        selected_ion_metadata_map: Option<MetadataMapping>,
    ) -> Self {
        Self {
            array_indices,
            id_index,
            auxiliary_array_counts,
            chromatogram_metadata_map,
            precursor_metadata_map,
            product_metadata_map: None,
            selected_ion_metadata_map,
        }
    }
}

impl ReaderFacetMetadataLike for ChromatogramMetadataFacet {
    fn array_indices(&self) -> &Arc<ArrayIndex> {
        &self.array_indices
    }

    fn id_index(&self) -> &OffsetIndex {
        &self.id_index
    }

    fn primary_metadata_map(&self) -> Option<&MetadataMapping> {
        self.chromatogram_metadata_map.as_ref()
    }

    fn scan_metadata_map(&self) -> Option<&MetadataMapping> {
        None
    }

    fn precursor_metadata_map(&self) -> Option<&MetadataMapping> {
        self.precursor_metadata_map.as_ref()
    }

    fn selected_ion_metadata_map(&self) -> Option<&MetadataMapping> {
        self.selected_ion_metadata_map.as_ref()
    }

    fn auxiliary_array_counts(&self) -> &[u32] {
        &self.auxiliary_array_counts
    }
}

#[derive(Debug, Clone)]
pub struct ReaderMetadata {
    pub(crate) mz_metadata: mzdata::meta::FileMetadataConfig,
    /// Per-spectrum metadata columns, including the two facet counts a caller needs to
    /// tell whether a spectrum carries profile data, peak data, or both.
    pub spectra: SpectrumMetadataFacet,
    pub(crate) chromatograms: ChromatogramMetadataFacet,
    pub(crate) wavelength_spectra: Option<Box<WavelengthSpectrumMetadataFacet>>,
}

const EMPTY_U32_SLC: &'static [u32] = &[];

impl ReaderMetadata {
    pub fn new(
        mz_metadata: mzdata::meta::FileMetadataConfig,
        spectra: SpectrumMetadataFacet,
        chromatograms: ChromatogramMetadataFacet,
        wavelength_spectra: Option<Box<WavelengthSpectrumMetadataFacet>>,
    ) -> Self {
        Self {
            mz_metadata,
            spectra,
            chromatograms,
            wavelength_spectra,
        }
    }

    pub(crate) fn set_legacy_grid_producer(&mut self, metadata: &crate::archive::FileIndex) {
        let metadata = &metadata.metadata;
        if crate::grid::legacy_square_root_producer(
            metadata.get("run"),
            metadata.get("data_processing_method_list"),
            metadata.get("software_list"),
        ) {
            Arc::make_mut(&mut self.spectra.array_indices).legacy_square_root = true;
            if let Some(peaks) = self.spectra.peak_indices.as_mut() {
                Arc::make_mut(&mut peaks.array_indices).legacy_square_root = true;
            }
            Arc::make_mut(&mut self.chromatograms.array_indices).legacy_square_root = true;
            if let Some(wavelength) = self.wavelength_spectra.as_mut() {
                Arc::make_mut(&mut wavelength.array_indices).legacy_square_root = true;
            }
        }
    }

    pub fn model_deltas_for(&self, index: usize) -> Option<RegressionDeltaModel<f64>> {
        self.spectra
            .mz_model_deltas
            .get(index)
            .cloned()
            .unwrap_or_default()
            .map(|v| RegressionDeltaModel::from(v))
    }

    pub fn spectrum_auxiliary_array_counts(&self) -> &[u32] {
        &self.spectra.auxiliary_array_counts
    }

    pub fn chromatogram_auxiliary_array_counts(&self) -> &[u32] {
        &self.chromatograms.auxiliary_array_counts
    }

    pub fn wavelength_auxiliary_array_counts(&self) -> &[u32] {
        if let Some(props) = self.wavelength_spectra.as_ref() {
            &props.auxiliary_array_counts
        } else {
            EMPTY_U32_SLC
        }
    }

    pub fn peak_array_indices(&self) -> Option<&ArrayIndex> {
        self.spectra
            .peak_indices
            .as_ref()
            .map(|v| v.array_indices.as_ref())
    }

    pub fn spectrum_array_indices(&self) -> &ArrayIndex {
        &self.spectra.array_indices
    }

    pub fn chromatogram_array_indices(&self) -> &ArrayIndex {
        &self.chromatograms.array_indices()
    }

    pub fn wavelength_spectrum_array_index(&self) -> Option<&ArrayIndex> {
        self.wavelength_spectra
            .as_ref()
            .map(|s| s.array_indices.deref())
    }

    pub fn file_metadata(&self) -> &mzdata::meta::FileMetadataConfig {
        &self.mz_metadata
    }
}

impl MSDataFileMetadata for ReaderMetadata {
    mzdata::delegate_impl_metadata_trait!(mz_metadata);
}

pub(crate) fn build_id_index<T: ArchiveSource>(
    handle: ParquetRecordBatchReaderBuilder<T::File>,
    prefix: &str,
) -> io::Result<OffsetIndex> {
    let mut id_index = OffsetIndex::new(prefix.to_string());
    let pq_schema = handle.parquet_schema();
    let mask = ProjectionMask::columns(
        pq_schema,
        [format!("id").as_str(), format!("index").as_str()],
    );
    for batch in handle.with_projection(mask).build()? {
        let root = batch.map_err(io::Error::other)?;

        // Pre-0.7.0 archives packed every facet into one table as nested struct columns, so `index`
        // sits under `spectrum`/`chromatogram` rather than at the top level. That layout is not
        // readable here (the split-facet refactor replaced it), but it is a foreseeable input while
        // older archives are still around — so say so plainly instead of unwrapping None.
        let Some(index_col) = root.column_by_name(INDEX) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "this mzPeak archive uses the pre-0.7.0 packed metadata layout, which this build \
                 cannot read; reconvert it from the source file with the current converter",
            ));
        };
        let indices: &UInt64Array = index_col.as_any().downcast_ref().unwrap();
        let ids = root.column_by_name("id").unwrap();
        macro_rules! read_ids {
            ($ids:expr) => {
                for (id, idx) in $ids.iter().zip(indices.iter()) {
                    if let Some(id) = id {
                        id_index.insert(id, idx.unwrap());
                    }
                }
            };
        }
        if let Some(ids) = ids.as_string_opt::<i64>() {
            read_ids!(ids);
        } else if let Some(ids) = ids.as_string_opt::<i32>() {
            read_ids!(ids);
        } else {
            panic!("Unsupported data type: {:?}", ids.data_type());
        }
    }
    id_index.init = true;
    Ok(id_index)
}

#[derive(Debug, Default, Clone)]
pub struct PeakMetadata {
    pub array_indices: Arc<ArrayIndex>,
    pub query_index: SpectrumDataIndex,
}

impl PeakMetadata {
    pub fn new(array_indices: Arc<ArrayIndex>, query_index: SpectrumDataIndex) -> Self {
        Self {
            array_indices,
            query_index,
        }
    }

    pub fn from_metadata<T>(reader: &ArrowReaderBuilder<T>) -> Option<Self> {
        let metadata = reader.metadata();
        let mut this = Self::default();
        let mut has_arrays = false;
        if let Some(kvs) = metadata.file_metadata().key_value_metadata() {
            for kv in kvs {
                match kv.key.as_str() {
                    "spectrum_array_index" => {
                        if let Some(data) = kv.value.as_deref() {
                            this.array_indices = Arc::new(ArrayIndex::from_json(data));
                            has_arrays = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if has_arrays {
            let index = if BufferFormat::Point.prefix() == this.array_indices.prefix {
                SpectrumDataIndex::Point(SpectrumPointIndex::from_reader(
                    reader,
                    &this.array_indices,
                ))
            } else if BufferFormat::Chunk.prefix() == this.array_indices.prefix {
                SpectrumDataIndex::Chunk(SpectrumChunkIndex::from_reader(
                    reader,
                    &this.array_indices,
                ))
            } else {
                panic!("Prefix {} not recognized", this.array_indices.prefix)
            };
            this.query_index = index;
            Some(this)
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ParquetIndexExtractor {
    pub mz_metadata: meta::FileMetadataConfig,

    pub spectra: SpectrumMetadataFacet,
    pub chromatograms: ChromatogramMetadataFacet,
    pub wavelength_spectra: Option<Box<WavelengthSpectrumMetadataFacet>>,

    pub query_index: QueryIndex,
}

impl ParquetIndexExtractor {
    pub(crate) fn load_spectrum_metadata_indices<T>(
        &mut self,
        spectrum_metadata_reader: &ArrowReaderBuilder<T>,
    ) {
        self.query_index
            .populate_spectrum_metadata_indices(spectrum_metadata_reader);
    }

    pub(crate) fn load_spectrum_metadata_scan_indices<T>(
        &mut self,
        spectrum_metadata_reader: &ArrowReaderBuilder<T>,
    ) {
        self.query_index
            .populate_spectrum_scan_indices(spectrum_metadata_reader);
    }

    pub(crate) fn load_spectrum_metadata_precursor_indices<T>(
        &mut self,
        spectrum_metadata_reader: &ArrowReaderBuilder<T>,
    ) {
        self.query_index
            .populate_spectrum_precursor_indices(spectrum_metadata_reader);
    }

    pub(crate) fn load_spectrum_metadata_selected_ion_indices<T>(
        &mut self,
        spectrum_metadata_reader: &ArrowReaderBuilder<T>,
    ) {
        self.query_index
            .populate_spectrum_selected_ion_indices(spectrum_metadata_reader);
    }

    pub(crate) fn load_metadata_mapping_from_index(&mut self, file_index: &FileIndex) {
        for f in file_index.iter() {
            log::trace!("Visiting {f:?} from file index");
            match &f.entity_type {
                crate::archive::EntityType::Spectrum => match f.data_kind {
                    crate::archive::DataKind::DataArray
                    | crate::archive::DataKind::Peaks
                    | crate::archive::DataKind::Other(_)
                    | crate::archive::DataKind::Proprietary
                    | crate::archive::DataKind::Signature => {}
                    crate::archive::DataKind::Metadata => {
                        self.spectra.spectrum_metadata_map = Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::Scans => {
                        self.spectra.scan_metadata_map = Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::Precursors => {
                        self.spectra.precursor_metadata_map =
                            Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::SelectedIons => {
                        self.spectra.selected_ion_metadata_map =
                            Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::Products => {}
                },
                crate::archive::EntityType::Chromatogram => match f.data_kind {
                    crate::archive::DataKind::DataArray
                    | crate::archive::DataKind::Peaks
                    | crate::archive::DataKind::Other(_)
                    | crate::archive::DataKind::Scans
                    | crate::archive::DataKind::Proprietary
                    | crate::archive::DataKind::Signature => {}
                    crate::archive::DataKind::Metadata => {
                        self.chromatograms.chromatogram_metadata_map =
                            Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::Precursors => {
                        self.chromatograms.precursor_metadata_map =
                            Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::SelectedIons => {
                        self.chromatograms.selected_ion_metadata_map =
                            Some(f.column_mapping.clone().into())
                    }
                    crate::archive::DataKind::Products => {
                        self.chromatograms.product_metadata_map = Some(f.column_mapping.clone().into());
                    }
                },
                crate::archive::EntityType::WavelengthSpectrum => {
                    let v = self.wavelength_spectra.get_or_insert_default();
                    match f.data_kind {
                        crate::archive::DataKind::DataArray
                        | crate::archive::DataKind::Peaks
                        | crate::archive::DataKind::Other(_)
                        | crate::archive::DataKind::Products
                        | crate::archive::DataKind::Precursors
                        | crate::archive::DataKind::SelectedIons
                        | crate::archive::DataKind::Proprietary
                        | crate::archive::DataKind::Signature => {}
                        crate::archive::DataKind::Metadata => {
                            v.spectrum_metadata_map = Some(f.column_mapping.clone().into())
                        }
                        crate::archive::DataKind::Scans => {
                            v.scan_metadata_map = Some(f.column_mapping.clone().into())
                        }
                    }
                }
                crate::archive::EntityType::Other(_) => {},
                crate::archive::EntityType::Provenance => {},
            }
        }
    }

    pub(crate) fn visit_spectrum_data_reader<T>(
        &mut self,
        spectrum_data_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        for kv in spectrum_data_reader
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .into_iter()
            .flatten()
        {
            match kv.key.as_str() {
                SPECTRUM_ARRAY_INDEX => {
                    if let Some(val) = kv.value.as_ref() {
                        let array_index: SerializedArrayIndex = serde_json::from_str(&val)?;
                        self.spectra.array_indices = Arc::new(array_index.into());
                    } else {
                        log::warn!("spectrum array index was empty");
                    }
                }
                _ => {}
            }
        }
        self.query_index
            .populate_spectrum_data_indices(&spectrum_data_reader, &self.spectra.array_indices);
        Ok(())
    }

    pub(crate) fn visit_wavelength_spectrum_data_reader<T>(
        &mut self,
        wavelength_spectrum_data_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        for kv in wavelength_spectrum_data_reader
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .into_iter()
            .flatten()
        {
            match kv.key.as_str() {
                WAVELENGTH_SPECTRUM_ARRAY_INDEX => {
                    if let Some(val) = kv.value.as_ref() {
                        let array_index: SerializedArrayIndex = serde_json::from_str(&val)?;
                        let mut meta = self.wavelength_spectra.take().unwrap_or_default();
                        meta.array_indices = Arc::new(array_index.into());
                        self.query_index.populate_wavelength_spectrum_data_indices(
                            &wavelength_spectrum_data_reader,
                            &meta.array_indices,
                        );
                        self.wavelength_spectra = Some(meta);
                    } else {
                        log::warn!("wavelength spectrum array index was empty");
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn visit_wavelength_spectrum_metadata_reader<T>(
        &mut self,
        wavelength_spectrum_metadata_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        self.query_index
            .populate_wavelength_spectrum_metadata_indices(&wavelength_spectrum_metadata_reader);
        Ok(())
    }

    /// VENDORED PATCH: index the wavelength scans facet too (`populate_wavelength_spectrum_scan_indices`).
    pub(crate) fn visit_wavelength_spectrum_metadata_scans_reader<T>(
        &mut self,
        wavelength_spectrum_metadata_scans_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        self.query_index
            .populate_wavelength_spectrum_scan_indices(&wavelength_spectrum_metadata_scans_reader);
        Ok(())
    }

    pub(crate) fn visit_chromatogram_metadata_reader<T>(
        &mut self,
        chromatogram_metadata_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        self.query_index
            .populate_chromatogram_metadata_indices(&chromatogram_metadata_reader);
        Ok(())
    }

    pub(crate) fn visit_chromatogram_data_reader<T>(
        &mut self,
        chromatogram_data_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        for kv in chromatogram_data_reader
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .into_iter()
            .flatten()
        {
            match kv.key.as_str() {
                CHROMATOGRAM_ARRAY_INDEX => {
                    if let Some(val) = kv.value.as_ref() {
                        let array_index: SerializedArrayIndex = serde_json::from_str(&val)?;
                        self.chromatograms.array_indices = Arc::new(array_index.into());
                    } else {
                        log::warn!("chromatogram array index was empty");
                    }
                }
                _ => {}
            }
        }
        self.query_index.populate_chromatogram_data_indices(
            &chromatogram_data_reader,
            &self.chromatograms.array_indices(),
        );
        Ok(())
    }

    pub(crate) fn visit_spectrum_peaks<T>(
        &mut self,
        spectrum_peaks_data_reader: ArrowReaderBuilder<T>,
    ) -> io::Result<()> {
        self.spectra.peak_indices = PeakMetadata::from_metadata(&spectrum_peaks_data_reader);
        Ok(())
    }
}

/// Load the various metadata, indices and reference data
pub(crate) fn load_indices_from<T: ArchiveSource>(
    handle: &mut ArchiveReader<T>,
) -> io::Result<(ReaderMetadata, QueryIndex)> {
    log::trace!("Loading indices");
    let mut this = ParquetIndexExtractor::default();
    this.load_metadata_mapping_from_index(handle.file_index());

    if let Ok(reader) = handle.spectrum_metadata() {
        this.load_spectrum_metadata_indices(&reader);
        this.spectra.id_index = build_id_index::<T>(reader, SPECTRUM)?;
    }
    if let Ok(reader) = handle.spectrum_metadata_scans() {
        this.load_spectrum_metadata_scan_indices(&reader);
    }
    if let Ok(reader) = handle.spectrum_metadata_precursors() {
        this.load_spectrum_metadata_precursor_indices(&reader);
    }
    if let Ok(reader) = handle.spectrum_metadata_selected_ions() {
        this.load_spectrum_metadata_selected_ion_indices(&reader);
    }
    if let Ok(reader) = handle.spectrum_data() {
        this.visit_spectrum_data_reader(reader)?;
    }

    if let Ok(chromatogram_metadata_reader) = handle.chromatograms_metadata() {
        log::trace!("Loading chromatogram metadata indices");
        this.visit_chromatogram_metadata_reader(chromatogram_metadata_reader)?;
        this.chromatograms.id_index =
            build_id_index::<T>(handle.chromatograms_metadata()?, CHROMATOGRAM)?;
    }
    if let Ok(chromatogram_metadata_reader) = handle.chromatograms_metadata_precursors() {
        this.query_index
            .populate_chromatogram_metadata_precursor_indices(&chromatogram_metadata_reader);
    }
    if let Ok(chromatogram_metadata_reader) = handle.chromatograms_metadata_selected_ions() {
        this.query_index
            .populate_chromatogram_metadata_selected_ion_indices(&chromatogram_metadata_reader);
    }
    if let Ok(chromatogram_data_reader) = handle.chromatograms_data() {
        log::trace!("Loading chromatogram indices");
        this.visit_chromatogram_data_reader(chromatogram_data_reader)?;
    }

    handle.spectrum_peaks().ok().and_then(|r| {
        this.visit_spectrum_peaks(r)
            .inspect_err(|e| {
                log::trace!("Failed to load spectrum peak indices: {e}");
            })
            .ok()
    });

    if let Some(Ok(dat)) = handle.wavelength_spectrum_data() {
        log::trace!("Loading wavelength spectrum indices");
        this.visit_wavelength_spectrum_data_reader(dat)?;
    }

    if let Some(Ok(dat)) = handle.wavelength_spectrum_metadata() {
        log::trace!("Loading wavelength spectrum metadata");
        this.visit_wavelength_spectrum_metadata_reader(dat)?;
    }
    // VENDORED PATCH: the wavelength scans facet was never indexed, so every wavelength
    // spectrum was read without its scan.
    if let Some(Ok(scans)) = handle.wavelength_spectrum_metadata_scans() {
        this.visit_wavelength_spectrum_metadata_scans_reader(scans)?;
    }

    if let Some(Ok(dat)) = handle.wavelength_spectrum_metadata() {
        let id_index = build_id_index::<T>(dat, "wavelength_spectrum")?;
        let mut meta = this.wavelength_spectra.take().unwrap_or_default();
        meta.id_index = id_index;
        this.wavelength_spectra = Some(meta);
    }

    let mut bundle = ReaderMetadata::new(
        this.mz_metadata,
        this.spectra,
        this.chromatograms,
        this.wavelength_spectra,
    );

    bundle.set_legacy_grid_producer(handle.file_index());
    log::trace!("Finished loading reader metadata");
    Ok((bundle, this.query_index))
}

pub(crate) trait BaseMetadataQuerySource {
    fn metadata(&self) -> &ParquetMetaData;

    fn parquet_schema(&self) -> SchemaDescPtr {
        self.metadata().file_metadata().schema_descr_ptr()
    }
}

/// Defines shared logic for constructing traversals of the spectrum metadata
/// table(s) independent of underlying reader component.
pub(crate) trait SpectrumMetadataQuerySource: BaseMetadataQuerySource {
    fn prepare_predicate_for_all(
        &self,
    ) -> ArrowPredicateFn<
        impl FnMut(
            arrow::array::RecordBatch,
        ) -> Result<arrow::array::BooleanArray, arrow::error::ArrowError>
        + 'static,
    > {
        let schema = self.parquet_schema();
        let index_col = schema.column(0);
        let predicate_mask = ProjectionMask::columns(&self.parquet_schema(), [index_col.name()]);

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let primary_index: &UInt64Array = batch.column(0).as_primitive::<UInt64Type>();

            let it = primary_index.iter().map(|val| val.is_some());
            Ok(it.map(Some).collect())
        });
        predicate
    }

    fn prepare_rows_for_all(
        &self,
        query_indices: &impl SpectrumMetadataIndexLike,
        facet: DataKind,
    ) -> RowSelection {
        match facet {
            DataKind::Metadata => query_indices.index_index().row_selection_is_not_null(),
            DataKind::Scans => query_indices
                .scan_index()
                .map(|s| s.row_selection_is_not_null())
                .unwrap_or_default(),
            DataKind::Precursors => query_indices
                .precursor_index()
                .map(|s| s.row_selection_is_not_null())
                .unwrap_or_default(),
            DataKind::SelectedIons => query_indices
                .selected_ion_index()
                .map(|s| s.row_selection_is_not_null())
                .unwrap_or_default(),
            _ => unimplemented!(
                "{facet:?} row selection is not supported by SpectrumMetadataQuerySource",
            ),
        }
    }

    #[cfg(feature = "async")]
    fn prepare_rows_for(
        &self,
        index: u64,
        query_indices: &impl SpectrumMetadataIndexLike,
        facet: DataKind,
    ) -> RowSelection {
        self.prepare_rows_between(index, index, query_indices, facet)
    }

    fn prepare_rows_between(
        &self,
        first: u64,
        last: u64,
        query_indices: &impl SpectrumMetadataIndexLike,
        facet: DataKind,
    ) -> RowSelection {
        let pages = match facet {
            DataKind::Metadata => Some(query_indices.index_index()),
            DataKind::Scans => query_indices.scan_index(),
            DataKind::Precursors => query_indices.precursor_index(),
            DataKind::SelectedIons => query_indices.selected_ion_index(),
            _ => unimplemented!(
                "{facet:?} row selection is not supported by SpectrumMetadataQuerySource",
            ),
        };
        pages.map(|pages| {
            if first == last {
                pages.row_selection_contains(first)
            } else {
                pages.row_selection_overlaps(&SimpleInterval::new(first, last))
            }
        }).unwrap_or_default()
    }

    #[cfg(feature = "async")]
    fn prepare_predicate_for(
        &self,
        index: u64,
    ) -> ArrowPredicateFn<
        impl FnMut(
            arrow::array::RecordBatch,
        ) -> Result<arrow::array::BooleanArray, arrow::error::ArrowError>
        + 'static,
    > {
        self.prepare_predicate_matching(move |value| value == index)
    }

    fn prepare_predicate_matching(
        &self,
        matches: impl Fn(u64) -> bool + Send + 'static,
    ) -> ArrowPredicateFn<
        impl FnMut(RecordBatch) -> Result<arrow::array::BooleanArray, arrow::error::ArrowError>
        + 'static,
    > {
        let schema = self.parquet_schema();
        let index_col = schema.column(0);
        let index_col_name = index_col.name();

        let predicate_mask = ProjectionMask::columns(&schema, [index_col_name]);

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let primary_index: &UInt64Array = batch.column(0).as_primitive::<UInt64Type>();

            let it = primary_index
                .iter()
                .map(|val| val.is_some_and(&matches));

            return Ok(it.map(Some).collect());
        });
        predicate
    }
}

/// An IO independent driver for parsing the spectrum metadata
/// table(s) into [`SpectrumDescription`] instances
#[derive(Debug)]
pub struct SpectrumMetadataDecoder<'a, T: ReaderFacetMetadataLike + 'a> {
    pub descriptions: Vec<SpectrumDescription>,
    pub precursors: Vec<DoubleIndexed<Precursor>>,
    pub selected_ions: Vec<DoubleIndexed<SelectedIonMetadata>>,
    pub scan_events: Vec<Indexed<ScanEvent>>,
    metadata: &'a T,
    empty_map: MetadataMapping,
    ticks: u32,
}

#[allow(unused)]
fn segment_by_index_array(
    group: &StructArray,
    index_array: &UInt64Array,
    target: u64,
) -> Result<Vec<StructArray>, arrow::error::ArrowError> {
    let mask = arrow::compute::kernels::cmp::eq(index_array, &UInt64Array::new_scalar(target))?;
    let it = arrow::compute::SlicesIterator::new(&mask);

    Ok(it
        .map(|(start, end)| group.slice(start, end - start))
        .collect())
}

impl<'a, T: ReaderFacetMetadataLike + 'a> SpectrumMetadataDecoder<'a, T> {
    pub fn new(metadata: &'a T) -> Self {
        Self {
            descriptions: Vec::new(),
            precursors: Vec::new(),
            selected_ions: Vec::new(),
            scan_events: Vec::new(),
            metadata,
            empty_map: MetadataMapping::default(),
            ticks: 0,
        }
    }

    fn load_precursors_from(
        &self,
        precursor_arr: &StructArray,
        acc: &mut Vec<DoubleIndexed<Precursor>>,
    ) {
        let n = precursor_arr
            .column_by_name(SPECTRUM_INDEX)
            .or_else(|| precursor_arr.column_by_name(SOURCE_INDEX))
            .map(|a| a.len() - a.null_count())
            .unwrap_or_default();
        if acc.is_empty() && n > 0 {
            acc.resize(n, Default::default());
        }
        let metadata_map = self
            .metadata
            .precursor_metadata_map()
            .unwrap_or(&self.empty_map);
        if n > 0 {
            MzPrecursorVisitor::new(acc, metadata_map, 0, Vec::new()).visit(&precursor_arr);
        }
    }

    fn load_selected_ions_from(
        &self,
        si_arr: &StructArray,
        acc: &mut Vec<DoubleIndexed<SelectedIonMetadata>>,
    ) {
        let metacols = self
            .metadata
            .selected_ion_metadata_map()
            .unwrap_or(&self.empty_map);
        let n = si_arr
            .column_by_name(SPECTRUM_INDEX)
            .or_else(|| si_arr.column_by_name(SOURCE_INDEX))
            .map(|a| a.len() - a.null_count())
            .unwrap_or_default();
        if acc.is_empty() && n > 0 {
            acc.resize(n, Default::default());
        }
        if n > 0 {
            MzSelectedIonVisitor::new(acc, &metacols, 0, Vec::new()).visit(&si_arr);
        }
    }

    fn load_scan_events_from(
        &self,
        scan_arr: &StructArray,
        scan_accumulator: &mut Vec<Indexed<ScanEvent>>,
    ) {
        let metacols = self.metadata.scan_metadata_map().unwrap_or(&self.empty_map);
        let n = scan_arr
            .column_by_name(SPECTRUM_INDEX)
            .or_else(|| scan_arr.column_by_name(SOURCE_INDEX))
            .map(|a| a.len() - a.null_count())
            .unwrap_or_default();
        if scan_accumulator.is_empty() && n > 0 {
            scan_accumulator.resize(n, Default::default());
        }
        let mut builder = MzScanVisitor::new(scan_accumulator, &metacols, 0, Vec::new());
        builder.visit(scan_arr);
    }

    pub fn decode_batch_spectrum(&mut self, batch: RecordBatch) {
        let spec_arr = StructArray::from(batch);
        let index_arr: &UInt64Array = spec_arr.column_by_name(INDEX).unwrap().as_primitive();
        let n_spec = index_arr.len() - index_arr.null_count();
        if n_spec > 0 {
            let mut local_descr = vec![SpectrumDescription::default(); n_spec];
            let mut builder = MzSpectrumVisitor::new(
                &mut local_descr,
                &self
                    .metadata
                    .primary_metadata_map()
                    .unwrap_or(&self.empty_map),
                0,
            );
            builder.visit(&spec_arr);
            if self.descriptions.is_empty() {
                self.descriptions = local_descr;
            } else {
                self.descriptions.extend(local_descr);
            }
        }
    }

    pub fn decode_batch_scan(&mut self, batch: RecordBatch) {
        let scan_arr: StructArray = batch.into();
        let mut acc = Vec::new();
        self.load_scan_events_from(&scan_arr, &mut acc);
        if self.scan_events.is_empty() {
            self.scan_events = acc;
        } else {
            self.scan_events.extend(acc);
        }
    }

    pub fn decode_batch_precursor(&mut self, batch: RecordBatch) {
        let precursor_arr = StructArray::from(batch);
        let mut precursor_acc = Vec::new();
        self.load_precursors_from(&precursor_arr, &mut precursor_acc);
        if self.precursors.is_empty() {
            self.precursors = precursor_acc
        } else {
            self.precursors.extend(precursor_acc);
        }
    }

    pub fn decode_batch_selected_ion(&mut self, batch: RecordBatch) {
        let selected_ion_arr = StructArray::from(batch);
        let mut acc = Vec::new();
        self.load_selected_ions_from(&selected_ion_arr, &mut acc);
        if self.selected_ions.is_empty() {
            self.selected_ions = acc;
        } else {
            self.selected_ions.extend(acc);
        }
    }

    #[allow(unused)]
    // This function is almost right, but something is missing during the decoding process
    pub fn decode_batch_for(&mut self, batch: RecordBatch, spectrum_index: u64) {
        self.ticks += 1;
        let empty = MetadataMapping::default();
        let spec_arr = batch.column_by_name(SPECTRUM).unwrap().as_struct();
        let index_arr: &UInt64Array = spec_arr.column_by_name(INDEX).unwrap().as_primitive();
        let spec_arrays = segment_by_index_array(spec_arr, index_arr, spectrum_index).unwrap();
        for spec_arr in spec_arrays {
            let n_spec = index_arr.len() - index_arr.null_count();
            if n_spec > 0 {
                let mut local_descr = vec![SpectrumDescription::default()];
                let mut builder = MzSpectrumVisitor::new(
                    &mut local_descr,
                    &self.metadata.primary_metadata_map().unwrap_or(&empty),
                    0,
                );
                builder.visit(&spec_arr);
                if self.descriptions.is_empty() {
                    self.descriptions = local_descr;
                } else {
                    self.descriptions.extend(local_descr);
                }
            }
        }

        if let Some(scan_arr) = batch.column_by_name(SCAN).map(|arr| arr.as_struct()) {
            let index_arr: &UInt64Array = scan_arr
                .column_by_name(SOURCE_INDEX)
                .or_else(|| scan_arr.column_by_name(SPECTRUM_INDEX))
                .unwrap()
                .as_primitive();
            for scan_arr in segment_by_index_array(scan_arr, index_arr, spectrum_index).unwrap() {
                let mut acc = Vec::new();
                self.load_scan_events_from(&scan_arr, &mut acc);
                if self.scan_events.is_empty() {
                    self.scan_events = acc;
                } else {
                    self.scan_events.extend(acc);
                }
            }
        }

        if let Some(precursor_arr) = batch.column_by_name(PRECURSOR).map(|v| v.as_struct()) {
            let index_arr: &UInt64Array = precursor_arr
                .column_by_name(SOURCE_INDEX)
                .or_else(|| precursor_arr.column_by_name(SPECTRUM_INDEX))
                .unwrap()
                .as_primitive();
            for precursor_arr in
                segment_by_index_array(precursor_arr, index_arr, spectrum_index).unwrap()
            {
                let mut precursor_acc = Vec::new();
                self.load_precursors_from(&precursor_arr, &mut precursor_acc);
                if self.precursors.is_empty() {
                    self.precursors = precursor_acc
                } else {
                    self.precursors.extend(precursor_acc);
                }
            }
        }

        if let Some(selected_ion_arr) = batch.column_by_name(SELECTED_ION).map(|v| v.as_struct()) {
            let index_arr: &UInt64Array = selected_ion_arr
                .column_by_name(SOURCE_INDEX)
                .or_else(|| selected_ion_arr.column_by_name(SPECTRUM_INDEX))
                .unwrap()
                .as_primitive();
            for selected_ion_arr in
                segment_by_index_array(selected_ion_arr, &index_arr, spectrum_index).unwrap()
            {
                let mut acc = Vec::new();
                self.load_selected_ions_from(&selected_ion_arr, &mut acc);
                if self.selected_ions.is_empty() {
                    self.selected_ions = acc;
                } else {
                    self.selected_ions.extend(acc);
                }
            }
        }
    }

    #[allow(unused)]
    /// Visit a [`RecordBatch`], splitting it into separate streams passed
    /// through distinct visitors for *any* spectra.
    pub fn decode_batch(&mut self, batch: RecordBatch, facet: DataKind) {
        self.ticks += 1;
        match facet {
            DataKind::Metadata => self.decode_batch_spectrum(batch),
            DataKind::Scans => self.decode_batch_scan(batch),
            DataKind::Precursors => self.decode_batch_precursor(batch),
            DataKind::SelectedIons => self.decode_batch_selected_ion(batch),
            _ => unimplemented!("{facet:?} is not supported")
        }
    }

    /// Consume the decoder to produce the final construction
    pub fn finish(mut self) -> Vec<SpectrumDescription> {
        // There should be a more efficient method for this, but it would require
        // more work and assuming that things are sorted
        let index_map: HashMap<u64, usize, BuildIdentityHasher<u64>> = self
            .descriptions
            .iter()
            .enumerate()
            .map(|(i, desc)| (desc.index as u64, i))
            .collect();

        self.precursors =
            PrecursorSelectedIonAssembler::new(self.precursors, self.selected_ions)
                .build(self.metadata.precursor_association_warnings());

        for Indexed(idx, scan) in self.scan_events {
            if let Some(i) = index_map.get(&idx).copied() {
                if let Some(spec) = self.descriptions.get_mut(i) {
                    spec.acquisition.scans.push(scan);
                }
            }
        }

        // Row order: the order the writer was given them in, which is the source's. A reversed
        // traversal here put each spectrum's precursors back to front, so mzdata's `precursor()`
        // (the first) named a different precursor than the mzML the archive was written from.
        for (idx, parent_index, mut precursor) in self
            .precursors
            .into_iter()
            .map(CompoundIndexVisitor::unpack)
        {
            if let Some(i) = index_map.get(&idx).copied() {
                if let Some(spec) = self.descriptions.get_mut(i) {
                    if precursor.precursor_id.is_none() {
                        precursor.precursor_id = parent_index.and_then(|parent| self.metadata.id_for_index(parent))
                            .map(str::to_owned);
                    }
                    spec.precursor.push(precursor);
                }
            }
        }
        log::debug!(
            "Finished decoding {} spectrum descriptions after {} batches",
            self.descriptions.len(),
            self.ticks
        );
        self.descriptions
    }
}

/// Encapsulate the procedure for reconstructing the precursor->selected ion hierarchy
/// into a shared component. An implementation detail of [`SpectrumMetadataReader`] and
/// [`ChromatogramMetadataReader`].
struct PrecursorSelectedIonAssembler {
    precursors: Vec<DoubleIndexed<Precursor>>,
    selected_ions: Vec<DoubleIndexed<SelectedIonMetadata>>,
}

impl PrecursorSelectedIonAssembler {
    pub fn new(
        precursors: Vec<DoubleIndexed<Precursor>>,
        selected_ions: Vec<DoubleIndexed<SelectedIonMetadata>>,
    ) -> Self {
        Self { precursors, selected_ions }
    }

    pub fn build(mut self, warnings: Option<&PrecursorAssociationWarnings>) -> Vec<DoubleIndexed<Precursor>> {
        let warn = |source, parent: Option<u64>, precursor_count, ion_count| {
            if warnings.is_some_and(|state| !state.ambiguous.swap(true, Ordering::Relaxed)) {
                log::warn!(
                    "Ambiguous legacy selected-ion ownership at source index {source}, parent {parent:?}:                      {precursor_count} compatible precursor rows and {ion_count} selected ions without                      enough information to assign every owner. Falling back to the first compatible precursor."
                );
            }
        };
        let warn_orphan = |source, parent: Option<u64>| {
            if warnings.is_some_and(|state| !state.orphaned.swap(true, Ordering::Relaxed)) {
                log::warn!(
                    "Selected ion at source index {source}, parent {parent:?} has no compatible \
                     precursor row. The ion is omitted from the decoded precursor list."
                );
            }
        };
        let mut precursor_rows: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut by_parent: HashMap<(u64, Option<u64>), Vec<usize>> = HashMap::new();
        for (row, precursor) in self.precursors.iter().enumerate() {
            precursor_rows.entry(precursor.0).or_default().push(row);
            by_parent.entry((precursor.0, precursor.1)).or_default().push(row);
        }
        let mut ion_counts: HashMap<u64, usize> = HashMap::new();
        let mut counts_by_parent: HashMap<(u64, Option<u64>), usize> = HashMap::new();
        for ion in &self.selected_ions {
            *ion_counts.entry(ion.0).or_default() += 1;
            *counts_by_parent.entry((ion.0, ion.1)).or_default() += 1;
        }
        let mut seen: HashMap<u64, usize> = HashMap::new();
        let mut seen_by_parent: HashMap<(u64, Option<u64>), usize> = HashMap::new();
        for DoubleIndexed(source, parent, ion) in self.selected_ions {
            let Some(rows) = precursor_rows.get(&source) else {
                warn_orphan(source, parent);
                continue;
            };
            let ordinal = seen.entry(source).or_default();
            let positional = (rows.len() == ion_counts[&source]).then(|| rows[*ordinal]);
            *ordinal += 1;

            // A unique matching parent is authoritative. For repeated keys,
            // equal cardinality permits positional assignment within that key.
            // Keep the original row order for every precursor and its ions.
            let key = (source, parent);
            let owner = if let Some(group) = by_parent.get(&key) {
                let ordinal = seen_by_parent.entry(key).or_default();
                let occurrence = *ordinal;
                *ordinal += 1;
                let hinted = ion.owner.and_then(|ordinal| rows.get(ordinal as usize).copied())
                    .filter(|&row| self.precursors[row].1 == parent);
                let ion_count = counts_by_parent[&key];
                if hinted.is_none() && group.len() > 1 && group.len() != ion_count {
                    warn(source, parent, group.len(), ion_count);
                }
                hinted.or_else(|| Some(if group.len() == ion_count { group[occurrence] } else { group[0] }))
            } else if parent.is_some() {
                positional.filter(|&row| self.precursors[row].1.is_none()).or_else(|| {
                    let group = by_parent.get(&(source, None))?;
                    if group.len() > 1 {
                        warn(source, parent, group.len(), counts_by_parent[&key]);
                    }
                    group.first().copied()
                })
            } else {
                // Old archives may omit a key on the ion even though their
                // precursor table states it.
                positional.or_else(|| {
                    if rows.len() > 1 {
                        warn(source, parent, rows.len(), counts_by_parent[&key]);
                    }
                    rows.first().copied()
                })
            };

            if let Some(row) = owner {
                self.precursors[row].2.add_ion(ion.ion);
            } else {
                warn_orphan(source, parent);
            }
        }
        self.precursors
    }
}

#[cfg(test)]
mod precursor_join_tests {
    use super::*;

    #[test]
    fn mixed_parent_keys_and_repeated_keys_are_joined_within_source() {
        let precursor = |source, parent| DoubleIndexed(source, parent, Precursor::default());
        let ion = |source, parent, mz| DoubleIndexed(source, parent, SelectedIonMetadata { ion: mzdata::spectrum::SelectedIon { mz, ..Default::default() }, owner: None });
        let precursors = vec![
            precursor(10, Some(0)), precursor(10, None),
            precursor(20, Some(0)), precursor(20, Some(3)), precursor(20, Some(0)),
            precursor(30, Some(3)), precursor(30, Some(0)),
        ];
        let ions = vec![
            ion(10, None, 100.0), ion(20, Some(0), 200.0), ion(10, Some(0), 110.0),
            ion(20, Some(0), 210.0), ion(20, Some(3), 220.0), ion(20, Some(99), 230.0),
            ion(30, Some(0), 300.0), ion(30, Some(3), 310.0), ion(30, Some(0), 320.0),
        ];
        let output = PrecursorSelectedIonAssembler::new(precursors, ions).build(None);
        let keys: Vec<_> = output.iter().map(|p| (p.0, p.1)).collect();
        let mz: Vec<Vec<_>> = output.iter().map(|p| p.2.ions.iter().map(|i| i.mz).collect()).collect();
        assert_eq!(keys, [(10, Some(0)), (10, None), (20, Some(0)), (20, Some(3)),
                          (20, Some(0)), (30, Some(3)), (30, Some(0))]);
        assert_eq!(mz, [vec![110.0], vec![100.0], vec![200.0], vec![220.0],
                        vec![210.0], vec![310.0], vec![300.0, 320.0]]);
    }

    #[test]
    fn a_valid_owner_hint_suppresses_legacy_ambiguity() {
        let precursors = vec![DoubleIndexed(10, None, Precursor::default()); 2];
        let ion = |owner, mz| DoubleIndexed(10, None, SelectedIonMetadata {
            ion: mzdata::spectrum::SelectedIon { mz, ..Default::default() }, owner,
        });
        let warned = PrecursorAssociationWarnings::default();
        let output = PrecursorSelectedIonAssembler::new(
            precursors.clone(),
            vec![ion(Some(0), 100.0), ion(Some(1), 200.0), ion(Some(1), 210.0)],
        ).build(Some(&warned));
        assert!(!warned.ambiguous.load(Ordering::Relaxed));
        assert_eq!(output[0].2.ions.len(), 1);
        assert_eq!(output[1].2.ions.len(), 2);
        let output = PrecursorSelectedIonAssembler::new(
            precursors,
            vec![ion(None, 100.0), ion(Some(99), 200.0), ion(None, 210.0)],
        ).build(Some(&warned));
        assert!(warned.ambiguous.load(Ordering::Relaxed));
        assert_eq!(output[0].2.ions.len(), 3);
    }

    #[test]
    fn orphaned_ions_are_reported_and_never_given_another_known_parent() {
        let precursors = vec![DoubleIndexed(10, Some(0), Precursor::default())];
        let ion = |source, parent| DoubleIndexed(source, Some(parent), SelectedIonMetadata {
            ion: mzdata::spectrum::SelectedIon { mz: 100.0, ..Default::default() }, owner: None,
        });
        for orphan in [ion(10, 99), ion(20, 0)] {
            let warnings = PrecursorAssociationWarnings::default();
            let output = PrecursorSelectedIonAssembler::new(precursors.clone(), vec![orphan])
                .build(Some(&warnings));
            assert!(warnings.orphaned.load(Ordering::Relaxed));
            assert!(!warnings.ambiguous.load(Ordering::Relaxed));
            assert!(output[0].2.ions.is_empty());
        }
    }
}

pub(crate) struct SpectrumMetadataReader<T: ChunkReader + 'static>(
    pub(crate) ParquetRecordBatchReaderBuilder<T>,
);

impl<T: ChunkReader + 'static> BaseMetadataQuerySource for SpectrumMetadataReader<T> {
    fn metadata(&self) -> &ParquetMetaData {
        self.0.metadata()
    }
}

impl<T: ChunkReader + 'static> SpectrumMetadataQuerySource for SpectrumMetadataReader<T> {}

/// Defines shared logic for constructing traversals of the chromatogram metadata
/// table(s) independent of underlying reader component.
pub(crate) trait ChromatogramMetadataQuerySource: BaseMetadataQuerySource {
    fn prepare_predicate_for_all(
        &self,
    ) -> ArrowPredicateFn<
        impl FnMut(RecordBatch) -> Result<arrow::array::BooleanArray, arrow::error::ArrowError>
        + 'static,
    > {
        let schema = self.parquet_schema();
        let index_col = schema.column(0);
        let predicate_mask = ProjectionMask::columns(&self.parquet_schema(), [index_col.name()]);

        let predicate = ArrowPredicateFn::new(predicate_mask, move |batch| {
            let primary_index: &UInt64Array = batch.column(0).as_primitive::<UInt64Type>();

            let it = primary_index.iter().map(|val| val.is_some());
            Ok(it.map(Some).collect())
        });
        predicate
    }
}

pub struct ChromatogramMetadataDecoder<'a> {
    pub descriptions: Vec<ChromatogramDescription>,
    pub precursors: Vec<DoubleIndexed<Precursor>>,
    pub selected_ions: Vec<DoubleIndexed<SelectedIonMetadata>>,
    /// `(chromatogram index, product)` in row order.
    pub products: Vec<(u64, mzdata::spectrum::Product)>,
    metadata: &'a ReaderMetadata,
}

impl<'a> ChromatogramMetadataDecoder<'a> {
    pub fn new(metadata: &'a ReaderMetadata) -> Self {
        Self {
            descriptions: Vec::new(),
            precursors: Vec::new(),
            selected_ions: Vec::new(),
            products: Vec::new(),
            metadata,
        }
    }

    fn load_precursors_from(
        &self,
        precursor_arr: &StructArray,
        acc: &mut Vec<DoubleIndexed<Precursor>>,
    ) {
        let n = precursor_arr
            .column_by_name(SOURCE_INDEX)
            .or_else(|| precursor_arr.column_by_name(SPECTRUM_INDEX))
            .map(|a| a.len() - a.null_count())
            .unwrap_or_default();
        if acc.is_empty() && n > 0 {
            acc.resize(n, Default::default());
        }
        // DELIBERATE DEVIATION (not upstream, as of `93c1982`): the chromatogram precursor facet's own
        // column mapping. Upstream hands the precursor visitor an EMPTY mapping, which is where it
        // looks up the isolation window's columns, so every chromatogram precursor came back with a
        // window of target 0 (an SRM trace's stored `456.7` among them).
        let empty = MetadataMapping::default();
        let metacols = self.metadata.chromatograms.precursor_metadata_map.as_ref().unwrap_or(&empty);
        if n > 0 {
            MzPrecursorVisitor::new(acc, metacols, 0, Vec::new()).visit(&precursor_arr);
        }
    }

    fn load_selected_ions_from(
        &self,
        si_arr: &StructArray,
        acc: &mut Vec<DoubleIndexed<SelectedIonMetadata>>,
    ) {
        let empty = MetadataMapping::default();
        let metacols = self
            .metadata
            .chromatograms
            .selected_ion_metadata_map
            .as_ref()
            .unwrap_or(&empty);
        let n = si_arr
            .column_by_name(SOURCE_INDEX)
            .or_else(|| si_arr.column_by_name(SPECTRUM_INDEX))
            .map(|a| a.len() - a.null_count())
            .unwrap_or_default();
        if acc.is_empty() && n > 0 {
            acc.resize(n, Default::default());
        }

        if n > 0 {
            MzSelectedIonVisitor::new(acc, &metacols, 0, Vec::new()).visit(&si_arr);
        }
    }

    pub fn decode_batch_chromatogram(&mut self, batch: RecordBatch) {
        let empty = MetadataMapping::default();
        let chrom_arr = StructArray::from(batch);
        let index_arr: &UInt64Array = chrom_arr
            .column_by_name(INDEX)
            .unwrap()
            .as_any()
            .downcast_ref()
            .unwrap();
        let n_spec = index_arr.len() - index_arr.null_count();
        let mut local_descr = vec![ChromatogramDescription::default(); n_spec];
        let mut builder = MzChromatogramBuilder::new(
            &mut local_descr,
            &self
                .metadata
                .chromatograms
                .primary_metadata_map()
                .unwrap_or(&empty),
            0,
        );
        builder.visit(&chrom_arr);
        self.descriptions.extend(local_descr);
    }

    pub fn decode_batch_precursor(&mut self, batch: RecordBatch) {
        let precursor_arr = StructArray::from(batch);
        {
            let mut acc = Vec::new();
            self.load_precursors_from(&precursor_arr, &mut acc);
            self.precursors.extend(acc);
        }
    }

    pub fn decode_batch_selected_ion(&mut self, batch: RecordBatch) {
        let selected_ion_arr = StructArray::from(batch);
        let mut acc = Vec::new();
        self.load_selected_ions_from(&selected_ion_arr, &mut acc);
        self.selected_ions.extend(acc);
    }

    /// Product isolation windows use the column mapping of the products facet.
    pub fn decode_batch_product(&mut self, batch: RecordBatch) {
        let product_arr = StructArray::from(batch);
        let mut acc = vec![DoubleIndexed::default(); product_arr.len()];
        let empty = MetadataMapping::default();
        let mapping = self.metadata.chromatograms.product_metadata_map.as_ref().unwrap_or(&empty);
        MzPrecursorVisitor::new(&mut acc, mapping, 0, Vec::new()).visit(&product_arr);
        self.products.extend(acc.into_iter().map(|DoubleIndexed(idx, _, p)| (idx, mzdata::spectrum::Product::new(p.isolation_window))));
    }

    #[allow(unused)]
    pub fn decode_batch(&mut self, batch: RecordBatch) {
        let empty = MetadataMapping::default();
        let chrom_arr = batch.column_by_name(CHROMATOGRAM).unwrap().as_struct();
        let index_arr: &UInt64Array = chrom_arr
            .column_by_name(INDEX)
            .unwrap()
            .as_any()
            .downcast_ref()
            .unwrap();
        let n_spec = index_arr.len() - index_arr.null_count();
        let mut local_descr = vec![ChromatogramDescription::default(); n_spec];
        let mut builder = MzChromatogramBuilder::new(
            &mut local_descr,
            &self
                .metadata
                .chromatograms
                .primary_metadata_map()
                .unwrap_or(&empty),
            0,
        );
        builder.visit(chrom_arr);
        self.descriptions.extend(local_descr);

        let precursor_arr = batch.column_by_name(PRECURSOR).unwrap().as_struct();
        {
            let mut acc = Vec::new();
            self.load_precursors_from(precursor_arr, &mut acc);
            self.precursors.extend(acc);
        }

        let selected_ion_arr = batch.column_by_name(SELECTED_ION).unwrap().as_struct();
        {
            let mut acc = Vec::new();
            self.load_selected_ions_from(selected_ion_arr, &mut acc);
            self.selected_ions.extend(acc);
        }
    }

    pub fn finish(mut self) -> Vec<ChromatogramDescription> {
        let index_map: HashMap<u64, usize, BuildIdentityHasher<u64>> = self
            .descriptions
            .iter()
            .enumerate()
            .map(|(i, desc)| (desc.index as u64, i))
            .collect();

        // This sorts the precursor list in addition to merging in the selected ions
        self.precursors =
            PrecursorSelectedIonAssembler::new(self.precursors, self.selected_ions)
                .build(self.metadata.spectra.precursor_association_warnings());

        // Row order, as for spectra: the order the writer was given them in.
        for DoubleIndexed(idx, _prec_idx, precursor) in self.precursors.into_iter() {
            if let Some(i) = index_map.get(&idx).copied() {
                self.descriptions[i].precursor.push(precursor);
            }
        }
        for (idx, product) in self.products {
            if let Some(i) = index_map.get(&idx).copied() {
                self.descriptions[i].products.push(product);
            }
        }
        self.descriptions
    }
}

pub(crate) struct ChromatogramMetadataReader<T: ChunkReader + 'static>(
    pub(crate) ParquetRecordBatchReaderBuilder<T>,
);

impl<T: ChunkReader + 'static> ChromatogramMetadataQuerySource for ChromatogramMetadataReader<T> {}

impl<T: ChunkReader + 'static> BaseMetadataQuerySource for ChromatogramMetadataReader<T> {
    fn metadata(&self) -> &ParquetMetaData {
        self.0.metadata()
    }
}

#[derive(Debug)]
pub struct TimeIndexDecoder {
    times: HashMap<u64, f64, BuildIdentityHasher<u64>>,
    time_range: SimpleInterval<f64>,
    min: u64,
    max: u64,
    ms_level_range: Option<SimpleInterval<u8>>,
    indices: HashSet<u64, BuildIdentityHasher<u64>>,
}

impl TimeIndexDecoder {
    pub fn new(
        time_range: SimpleInterval<f64>,
        ms_level_range: Option<SimpleInterval<u8>>,
    ) -> Self {
        Self {
            time_range,
            min: u64::MAX,
            max: 0,
            times: Default::default(),
            ms_level_range,
            indices: Default::default(),
        }
    }

    pub fn from_descriptions(&mut self, descriptions: &[SpectrumDescription]) {
        let n = descriptions.len();
        let offset_start = match descriptions.binary_search_by(|descr| {
            self.time_range
                .start()
                .total_cmp(&(descr.acquisition.start_time() as f64))
                .reverse()
        }) {
            Ok(i) => i,
            Err(i) => i.min(n),
        }
        .saturating_sub(1);
        let offset = offset_start;
        if let Some(ms_level_range) = self.ms_level_range {
            for (i, descr) in descriptions
                .iter()
                .enumerate()
                .skip(offset)
                .filter(|(_, v)| ms_level_range.contains(&v.ms_level))
            {
                let i = i as u64;
                let t = descr.acquisition.start_time();
                if self.time_range.contains(&t) {
                    self.min = self.min.min(i);
                    self.max = self.max.max(i);
                    self.times.insert(i, t);
                    self.indices.insert(i);
                } else if !self.times.is_empty() {
                    break;
                }
            }
        } else {
            for (i, descr) in descriptions.iter().enumerate().skip(offset) {
                let i = i as u64;
                let t = descr.acquisition.start_time();
                if self.time_range.contains(&t) {
                    self.min = self.min.min(i);
                    self.max = self.max.max(i);
                    self.times.insert(i, t);
                } else if !self.times.is_empty() {
                    break;
                }
            }
        }
    }

    pub fn decode_batch(
        &mut self,
        batch: RecordBatch,
    ) -> Result<(), parquet::errors::ParquetError> {
        let root = batch;
        let arr: &UInt64Array = root.column(0).as_primitive();
        let time_arr = root.column(1);

        macro_rules! add {
            ($val:ident, $time:expr) => {
                // Re-check the time interval constraint for consistency, but the predicate should have
                // dealt with this
                if self.time_range.contains(&$time) {
                    self.min = self.min.min($val);
                    self.max = self.max.max($val);
                    self.times.insert($val, $time);
                    // We assume that if we are building a sparse index set, then the batches have been pre-filtered
                    // exactly for the ms level range constraint.
                    if self.ms_level_range.is_some() {
                        self.indices.insert($val);
                    }
                }
            };
        }

        macro_rules! traverse {
            ($($dtype:ty)+) => {
                $(
                    if let Some(time_arr) = time_arr.as_primitive_opt::<$dtype>() {
                        for (val, time) in arr.iter().zip(time_arr.iter()) {
                            if let (Some(val), Some(time)) = (val, time) {
                                add!(val, time as f64);
                            }
                        }
                        return Ok(())
                    }
                )+
            };
        }

        traverse!(
            Float32Type
            Float64Type
        );
        Err(parquet::errors::ParquetError::ArrowError(format!(
            "Invalid time array data type: {:?}",
            time_arr.data_type()
        ))
        .into())
    }

    pub fn finish(self) -> (HashMap<u64, f64, BuildIdentityHasher<u64>>, MaskSet) {
        let range = SimpleInterval::new(self.min, self.max);
        if self.ms_level_range.is_some() {
            log::debug!("Building mask set with {:?}", self.indices);
            (self.times, MaskSet::new(range, Some(self.indices)))
        } else {
            (self.times, MaskSet::new(range, None))
        }
    }
}

#[derive(Debug)]
pub struct SelectedIonIndexDecoder {
    mz_range: SimpleInterval<f64>,
    indices: HashSet<u64, BuildIdentityHasher<u64>>,
}

#[allow(unused)]
impl SelectedIonIndexDecoder {
    pub fn new(mz_range: SimpleInterval<f64>) -> Self {
        Self {
            mz_range,
            indices: Default::default(),
        }
    }

    pub fn decode_batch(
        &mut self,
        batch: &RecordBatch,
    ) -> Result<(), parquet::errors::ParquetError> {
        let root = batch;
        let arr: &UInt64Array = root.column(0).as_primitive();
        let selected_mz_arr = root.column(1);

        macro_rules! add {
            ($val:ident, $mz:ident) => {
                // Re-check the m/z interval constraint for consistency, but the predicate should have
                // dealt with this
                if self.mz_range.contains(&$mz) {
                    self.indices.insert($val);
                }
            };
        }

        if let Some(selected_mz_arr) = selected_mz_arr.as_primitive_opt::<Float64Type>() {
            for (val, mz) in arr.iter().zip(selected_mz_arr.iter()) {
                if let (Some(val), Some(mz)) = (val, mz) {
                    add!(val, mz);
                }
            }
        } else if let Some(selected_mz_arr) = selected_mz_arr.as_primitive_opt::<Float32Type>() {
            for (val, mz) in arr
                .iter()
                .zip(selected_mz_arr.iter().map(|v| v.map(f64::from)))
            {
                if let (Some(val), Some(mz)) = (val, mz) {
                    add!(val, mz);
                }
            }
        } else {
            return Err(parquet::errors::ParquetError::ArrowError(format!(
                "Invalid selected ion m/z array data type: {:?}",
                selected_mz_arr.data_type()
            ))
            .into());
        }
        Ok(())
    }

    pub fn from_descriptions(&mut self, descriptions: &[SpectrumDescription]) {
        for descr in descriptions {
            if let Some(ion) = descr.precursor.first().and_then(|p| p.ion()) {
                if self.mz_range.contains(&ion.mz) {
                    self.indices.insert(descr.index as u64);
                }
            }
        }
    }

    pub fn finish(self) -> MaskSet {
        match self.indices.iter().minmax() {
            itertools::MinMaxResult::NoElements => MaskSet::empty(),
            itertools::MinMaxResult::OneElement(val) => {
                MaskSet::new(SimpleInterval::new(*val, *val), Some(self.indices))
            }
            itertools::MinMaxResult::MinMax(min, max) => {
                MaskSet::new(SimpleInterval::new(*min, *max), Some(self.indices))
            }
        }
    }
}

pub struct AuxiliaryArrayCountDecoder {
    context: BufferContext,
    counts: Vec<u32>,
}

impl AuxiliaryArrayCountDecoder {
    pub fn new(context: BufferContext) -> Self {
        Self {
            context,
            counts: Vec::new(),
        }
    }

    pub fn build_projection<T>(&self, builder: &ArrowReaderBuilder<T>) -> Option<ProjectionMask> {
        let schema = builder.parquet_schema();
        let mut index_i = None;
        let mut auxiliary_count_i = None;
        for (i, c) in schema.columns().iter().enumerate() {
            let parts = c.path().parts();
            if parts == [INDEX] {
                index_i = Some(i);
            } else if parts
                .iter()
                .zip(["number_of_auxiliary_arrays"])
                .all(|(a, b)| a == b)
            {
                auxiliary_count_i = Some(i);
            }
        }

        let proj = match (index_i, auxiliary_count_i) {
            (Some(i), Some(j)) => ProjectionMask::leaves(schema, [i, j]),
            _ => {
                return {
                    log::warn!(
                        "No 'number_of_auxiliary_arrays' column found for {}",
                        self.context.name()
                    );
                    None
                };
            }
        };
        Some(proj)
    }

    pub fn resize(&mut self, n: usize) {
        self.counts.resize(n, 0);
    }

    pub fn decode_batch(&mut self, batch: &RecordBatch) {
        macro_rules! unpack {
            ($index_array:ident, $values_array:ident, $dtype:ty) => {
                if let Some(values) = $values_array.as_primitive_opt::<$dtype>() {
                    for (i, c) in $index_array.iter().zip(values.iter()) {
                        let i = if let Some(i) = i {
                            i as usize
                        } else {
                            continue;
                        };
                        // Indices can be sparse (an --rt/--ms-level rewrite keeps the originals),
                        // so the row count that sized the table is not a bound.
                        if i >= self.counts.len() {
                            self.counts.resize(i + 1, 0);
                        }
                        self.counts[i] = c.unwrap_or_default() as u32;
                    }
                    true
                } else {
                    false
                }
            };
        }

        let index_array: &UInt64Array = batch.column(0).as_primitive();
        let values_array = batch.column(1);

        if unpack!(index_array, values_array, UInt32Type) {
        } else if unpack!(index_array, values_array, UInt64Type) {
        } else if unpack!(index_array, values_array, Int32Type) {
        } else if unpack!(index_array, values_array, Int64Type) {
        } else {
            unimplemented!(
                "auxiliary array count stored as {:?}",
                values_array.data_type()
            )
        }
    }

    pub fn finish(self) -> Vec<u32> {
        self.counts
    }
}

#[derive(Debug)]
pub struct PeakInfoDecoder<'a> {
    pub model_parameters: Vec<Option<Vec<f64>>>,
    pub data_point_counts: Vec<u64>,
    pub peak_counts: Vec<u64>,
    pub has_data_point_counts: bool,
    pub has_peaks: bool,
    pub has_models: bool,

    data_point_column_name: String,
    peak_column_name: String,
    model_column_name: String,

    metadata_mapping: &'a MetadataMapping
}

impl<'a> PeakInfoDecoder<'a> {
    pub fn new(metadata_mapping: &'a MetadataMapping) -> Self {
        Self {
            model_parameters: Default::default(),
            data_point_counts: Default::default(),
            peak_counts: Default::default(),
            has_data_point_counts: false,
            has_peaks: false,
            has_models: false,
            data_point_column_name: String::new(),
            peak_column_name: String::new(),
            model_column_name: String::new(),
            metadata_mapping
        }
    }

    /// Grow the tables to hold indices `0..n`; never shrinks.
    pub fn resize(&mut self, n: usize) {
        if self.has_models && self.model_parameters.len() < n {
            self.model_parameters.resize(n, None);
        }
        if self.has_data_point_counts && self.data_point_counts.len() < n {
            self.data_point_counts.resize(n, 0);
        }
        if self.has_peaks && self.peak_counts.len() < n {
            self.peak_counts.resize(n, 0);
        }
    }

    pub fn build_projection<T>(
        &mut self,
        builder: &ArrowReaderBuilder<T>,
    ) -> Option<ProjectionMask> {
        let schema = builder.parquet_schema();
        let mut index_i = None;
        let mut median_i = None;
        let mut dp_i = None;
        let mut peaks_i = None;

        let number_of_peaks_col = self.metadata_mapping.find(curie!(MS:1003059));
        let number_of_dp_col = self.metadata_mapping.find(curie!(MS:1003060));
        let spacing_model_col = self.metadata_mapping.find(curie!(MS:1003821));

        for (i, c) in schema.columns().iter().enumerate() {
            let parts = c.path().parts();
            if parts == [INDEX] {
                index_i = Some(i);
            }
            if parts
                .iter()
                .zip(["median_delta"])
                .all(|(a, b)| a == b)
                || parts
                    .iter()
                    .zip(["mz_delta_model"])
                    .all(|(a, b)| a == b)
                || parts.first().is_some_and(|name| name.starts_with("polynomial_delta_coordinate_interpolation"))
                || spacing_model_col.is_some_and(|c| parts.starts_with(&c.path))
            {
                median_i = Some(i);
                self.has_models = true;
                self.model_column_name = parts[0].to_string();
            }

            if number_of_dp_col.is_some_and(|c| c.path == parts) || parts == ["number_of_data_points"] {
                dp_i = Some(i);
                self.has_data_point_counts = true;
                self.data_point_column_name = c.name().to_string();
            }
            if number_of_peaks_col.is_some_and(|c| c.path == parts) || parts == ["number_of_peaks"] {
                peaks_i = Some(i);
                self.has_peaks = true;
                self.peak_column_name = c.name().to_string();
            }
        }
        if let Some(i) = index_i {
            let mut indices = Vec::with_capacity(4);
            indices.push(i);
            indices.extend(median_i);
            indices.extend(dp_i);
            indices.extend(peaks_i);
            if indices.len() == 1 {
                None
            } else {
                Some(ProjectionMask::leaves(schema, indices))
            }
        } else {
            None
        }
    }

    pub fn decode_batch(&mut self, batch: &RecordBatch) {
        let root = batch;
        let index_array: &UInt64Array = root.column(0).as_primitive();
        // The tables are indexed by spectrum index, which is not bounded by the row count: an
        // archive rewritten with --rt/--ms-level keeps each survivor's original, now sparse, index,
        // and sizing by rows panicked on read-back.
        if let Some(max) = index_array.iter().flatten().max() {
            self.resize(max as usize + 1);
        }

        if self.has_models {
            if let Some(col) = root
                .column_by_name(&self.model_column_name)
            {
                macro_rules! process_list {
                    ($val_array:expr) => {
                        match $val_array.value_type() {
                            DataType::Float32 => {
                                for (i, val) in index_array.iter().zip($val_array.iter()) {
                                    if let Some(i) = i {
                                        self.model_parameters[i as usize] = val
                                            .map(|v| -> Vec<f64> {
                                                v.as_primitive::<Float32Type>()
                                                    .iter()
                                                    .map(|i| i.unwrap() as f64)
                                                    .collect()
                                            })
                                            .filter(|v| !v.is_empty());
                                    }
                                }
                            }
                            DataType::Float64 => {
                                for (i, val) in index_array.iter().zip($val_array.iter()) {
                                    if let Some(i) = i {
                                        self.model_parameters[i as usize] = val
                                            .map(|v| -> Vec<f64> {
                                                let val = v.as_primitive::<Float64Type>();
                                                val.values().to_vec()
                                            })
                                            .filter(|v| !v.is_empty());
                                    }
                                }
                            }
                            _ => {}
                        }
                    };
                }

                if let Some(val_array) = col.as_list_opt::<i64>() {
                    process_list!(val_array);
                } else if let Some(val_array) = col.as_list_opt::<i32>() {
                    process_list!(val_array);
                } else if let Some(val_array) = col.as_primitive_opt::<Float32Type>() {
                    for (i, val) in index_array.iter().zip(val_array) {
                        if let Some(i) = i {
                            self.model_parameters[i as usize] =
                                val.map(|v| vec![v as f64]).filter(|v| !v.is_empty());
                        }
                    }
                } else if let Some(val_array) = col.as_primitive_opt::<Float64Type>() {
                    for (i, val) in index_array.iter().zip(val_array) {
                        if let Some(i) = i {
                            self.model_parameters[i as usize] =
                                val.map(|v| vec![v]).filter(|v| !v.is_empty());
                        }
                    }
                }
            }
        }

        if self.has_data_point_counts {
            let col = root.column_by_name(&self.data_point_column_name).unwrap();
            macro_rules! extract {
                ($dtype:ty) => {
                    if let Some(col) = col.as_primitive_opt::<$dtype>() {
                        for (val, i) in col.iter().zip(index_array.iter()) {
                            if let Some(i) = i {
                                self.data_point_counts[i as usize] =
                                    (val.unwrap_or_default() as u64);
                            }
                        }
                        true
                    } else {
                        false
                    }
                };
            }

            if extract!(UInt64Type) {
            } else if extract!(UInt32Type) {
            } else if extract!(Int64Type) {
            } else if extract!(Int32Type) {
            }
        }

        if self.has_peaks {
            let col = root.column_by_name(&self.peak_column_name).unwrap();
            macro_rules! extract {
                ($dtype:ty) => {
                    if let Some(col) = col.as_primitive_opt::<$dtype>() {
                        for (val, i) in col.iter().zip(index_array.iter()) {
                            if let Some(i) = i {
                                self.peak_counts[i as usize] = (val.unwrap_or_default() as u64);
                            }
                        }
                        true
                    } else {
                        false
                    }
                };
            }

            if extract!(UInt64Type) {
            } else if extract!(UInt32Type) {
            } else if extract!(Int64Type) {
            } else if extract!(Int32Type) {
            }
        }
    }
}

pub struct TimeEncodedSeriesDecoder {
    time_array: Vec<u8>,
    measure_array: Vec<u8>,
    time_index: usize,
    measure_index: usize,
    dtype: DataType,
}

impl TimeEncodedSeriesDecoder {
    pub fn new(time_index: usize, measure_index: usize) -> Self {
        Self {
            time_array: Vec::new(),
            measure_array: Vec::new(),
            time_index,
            measure_index,
            dtype: DataType::Null,
        }
    }

    pub fn decode_batch(&mut self, batch: RecordBatch) {
        let time_array = batch.column(self.time_index);
        if let Some(arr) = time_array.as_primitive_opt::<Float32Type>() {
            for val in arr {
                if let Some(val) = val {
                    self.time_array
                        .extend_from_slice(&(val as f64).to_le_bytes());
                }
            }
        } else if let Some(arr) = time_array.as_primitive_opt::<Float64Type>() {
            for val in arr {
                if let Some(val) = val {
                    self.time_array.extend_from_slice(&val.to_le_bytes());
                }
            }
        }

        let measure_array = batch.column(self.measure_index);
        self.dtype = measure_array.data_type().clone();

        macro_rules! consume {
            ($arr:ident) => {
                for (i, val) in $arr.into_iter().enumerate() {
                    if time_array.is_null(i) {
                        continue;
                    }
                    if let Some(val) = val {
                        self.measure_array.extend_from_slice(&val.to_le_bytes());
                    }
                }
            };
        }

        macro_rules! consume_measurement {
            ($($dtype:ty)+) => {
                $(
                    if let Some(arr) = measure_array.as_primitive_opt::<$dtype>() {
                        consume!(arr);
                        return
                    }
                )+
            };
        }

        consume_measurement!(
            Float32Type
            Float64Type
            Int32Type
            Int64Type
            UInt32Type
            UInt64Type
        );

        unimplemented!("Cannot decode {:?}", self.dtype);
    }

    pub fn finish(self, output_array_type: &ArrayType) -> (DataArray, DataArray) {
        let time_array = DataArray::wrap(
            &ArrayType::TimeArray,
            BinaryDataArrayType::Float64,
            self.time_array,
        );
        let dtype = arrow_to_array_type(&self.dtype).unwrap();
        let measure_array = DataArray::wrap(output_array_type, dtype, self.measure_array);
        (time_array, measure_array)
    }
}
