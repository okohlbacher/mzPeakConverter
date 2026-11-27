use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::Bytes;

use futures::{AsyncReadExt, FutureExt};
use object_store::ObjectStoreExt;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
use parquet::arrow::async_reader::ParquetRecordBatchStreamBuilder;

use async_zip::{StoredZipEntry, base::read::seek::ZipFileReader};
use object_store::{ObjectMeta, ObjectStore, path::Path as ObjectPath};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncSeek, ReadBuf};
use url::Url;

use crate::archive::{DataKind, EntityType, FileEntry, FileIndex};
use crate::validation::checksum_stream_async;

use super::sync::{MzPeakArchiveEntry, MzPeakArchiveType, SchemaMetadataManager};

pub trait AsyncArchiveSource: Clone + 'static {
    type File: parquet::arrow::async_reader::AsyncFileReader + AsyncRead + Unpin + Send;

    fn from_store_path(
        handle: Arc<dyn ObjectStore>,
        path: ObjectPath,
    ) -> impl Future<Output = io::Result<Self>>;
    fn file_names(&self) -> &[String];
    fn open_entry_by_index(&self, index: usize) -> impl Future<Output = io::Result<Self::File>>;
    fn open_stream(&self, name: &str) -> impl Future<Output = io::Result<Self::File>> {
        async move {
            if let Some(index) = self.file_names().iter().position(|v| v == name) {
                self.open_entry_by_index(index).await
            } else {
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Could not find an entry by name for \"{name}\""),
                ))
            }
        }
    }
    fn metadata_for_index(
        &self,
        index: usize,
    ) -> impl Future<Output = io::Result<ArrowReaderMetadata>> {
        async move {
            let mut handle = self.open_entry_by_index(index).await?;
            let opts = ArrowReaderOptions::new().with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
            let meta = ArrowReaderMetadata::load_async(&mut handle, opts).await?;
            Ok(meta)
        }
    }
    fn read_index(
        &self,
        index: usize,
        metadata: Option<ArrowReaderMetadata>,
    ) -> impl Future<Output = io::Result<ParquetRecordBatchStreamBuilder<Self::File>>> {
        async move {
            let metadata = if let Some(metadata) = metadata {
                metadata
            } else {
                self.metadata_for_index(index).await?
            };

            let handle = self.open_entry_by_index(index).await?;
            Ok(ParquetRecordBatchStreamBuilder::new_with_metadata(
                handle, metadata,
            ))
        }
    }

    fn file_index(&self) -> &FileIndex;
    fn file_index_mut(&mut self) -> &mut FileIndex;
}

#[derive(Clone)]
pub struct AsyncZipArchiveSource {
    handle: Arc<dyn ObjectStore>,
    root: ObjectMeta,
    file_names: Vec<String>,
    entries: Vec<StoredZipEntry>,
    file_index: FileIndex,
}

impl AsyncZipArchiveSource {
    pub async fn new(handle: Arc<dyn ObjectStore>, prefix: ObjectPath) -> io::Result<Self> {
        let root = handle.head(&prefix).await?;
        let reader = object_store::buffered::BufReader::new(handle.clone(), &root);

        let mut reader = match ZipFileReader::with_tokio(reader).await {
            Ok(reader) => reader,
            Err(e) => return Err(io::Error::other(e)),
        };

        let all_entries = reader.file().entries().to_vec();

        let mut entries = Vec::with_capacity(all_entries.len());
        let mut file_names = Vec::new();

        let mut file_index = FileIndex::default();

        for (i, entry) in all_entries.into_iter().enumerate() {
            if let Ok(name) = entry.filename().as_str() {
                if name == FileIndex::index_file_name() {
                    let mut handle = reader
                        .reader_without_entry(i)
                        .await
                        .map_err(io::Error::other)?;
                    let mut buf = String::new();
                    handle.read_to_string(&mut buf).await?;
                    file_index = serde_json::from_str(&buf)?;
                }
                let name = name.to_string();
                file_names.push(name);
                entries.push(entry);
            }
        }

        Ok(Self {
            handle,
            root,
            entries,
            file_names,
            file_index,
        })
    }

    pub async fn open_entry_by_index(&self, index: usize) -> io::Result<AsyncArchiveFacetReader> {
        let entry = self.entries.get(index).ok_or(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Could not find an entry with index {index}"),
        ))?;
        let start_offset = entry.header_offset() + entry.header_size();
        let length = entry.uncompressed_size();

        if !matches!(entry.compression(), async_zip::Compression::Stored) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "Compression method {:?} isn't supported. Only Stored is supported",
                    entry.compression()
                ),
            ));
        }

        Ok(AsyncArchiveFacetReader::new(
            self.handle.clone(),
            self.root.clone(),
            start_offset,
            length,
            0,
        ))
    }

    pub async fn metadata_for_index(&self, index: usize) -> io::Result<ArrowReaderMetadata> {
        let mut handle = self.open_entry_by_index(index).await?;
        let opts = ArrowReaderOptions::new().with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
        let meta = ArrowReaderMetadata::load_async(&mut handle, opts).await?;
        Ok(meta)
    }

    pub async fn read_index(
        &self,
        index: usize,
        metadata: Option<ArrowReaderMetadata>,
    ) -> io::Result<ParquetRecordBatchStreamBuilder<AsyncArchiveFacetReader>> {
        let metadata = if let Some(metadata) = metadata {
            metadata
        } else {
            self.metadata_for_index(index).await?
        };

        let handle = self.open_entry_by_index(index).await?;
        Ok(ParquetRecordBatchStreamBuilder::new_with_metadata(
            handle, metadata,
        ))
    }

    pub fn file_names(&self) -> &[String] {
        &self.file_names
    }
}

impl AsyncArchiveSource for AsyncZipArchiveSource {
    type File = AsyncArchiveFacetReader;

    fn from_store_path(
        handle: Arc<dyn ObjectStore>,
        path: ObjectPath,
    ) -> impl Future<Output = io::Result<Self>> {
        Self::new(handle, path)
    }

    fn file_names(&self) -> &[String] {
        &self.file_names
    }

    fn open_entry_by_index(&self, index: usize) -> impl Future<Output = io::Result<Self::File>> {
        self.open_entry_by_index(index)
    }

    fn file_index(&self) -> &FileIndex {
        &self.file_index
    }

    fn file_index_mut(&mut self) -> &mut FileIndex {
        &mut self.file_index
    }
}

enum Buffer {
    Empty,
    Pending(futures::future::BoxFuture<'static, std::io::Result<Bytes>>),
    Ready(Bytes),
}

/// An adaption of [`object_store::buffered::BufReader`] that handles segments of a blob
/// as separate files.
pub struct AsyncArchiveFacetReader {
    store: Arc<dyn ObjectStore>,
    target: ObjectMeta,
    start_offset: u64,
    length: u64,
    at: u64,
    buffer: Buffer,
    capacity: usize,
}

impl AsyncArchiveFacetReader {
    pub fn new(
        store: Arc<dyn ObjectStore>,
        target: ObjectMeta,
        start_offset: u64,
        length: u64,
        at: u64,
    ) -> Self {
        Self {
            store,
            target,
            start_offset,
            length,
            at,
            buffer: Buffer::Empty,
            capacity: 1024 * 1024,
        }
    }

    fn poll_fill_buf_impl(
        &mut self,
        cx: &mut Context<'_>,
        amnt: usize,
    ) -> Poll<std::io::Result<&[u8]>> {
        let buf = &mut self.buffer;
        loop {
            match buf {
                Buffer::Empty => {
                    let store = Arc::clone(&self.store);
                    let path = self.target.location.clone();
                    let offset_from = self.start_offset;
                    let start = self.at.min(self.length) as u64 + offset_from;
                    let end =
                        self.at.saturating_add(amnt as u64).min(self.length) as u64 + offset_from;

                    if start == end {
                        return Poll::Ready(Ok(&[]));
                    }

                    *buf = Buffer::Pending(Box::pin(async move {
                        Ok(store.get_range(&path, start..end).await?)
                    }))
                }
                Buffer::Pending(fut) => match ready!(fut.poll_unpin(cx)) {
                    Ok(b) => *buf = Buffer::Ready(b),
                    Err(e) => return Poll::Ready(Err(e)),
                },
                Buffer::Ready(r) => return Poll::Ready(Ok(r)),
            }
        }
    }
}

impl AsyncSeek for AsyncArchiveFacetReader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> std::io::Result<()> {
        self.at = match position {
            SeekFrom::Start(offset) => offset,
            SeekFrom::End(offset) => self.length.checked_add_signed(offset).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Seeking {offset} from end of {} byte file would result in overflow",
                        self.length
                    ),
                )
            })?,
            SeekFrom::Current(offset) => self.at.checked_add_signed(offset).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Seeking {offset} from current offset of {} would result in overflow",
                        self.at
                    ),
                )
            })?,
        };
        self.buffer = Buffer::Empty;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Poll::Ready(Ok(self.at))
    }
}

impl AsyncRead for AsyncArchiveFacetReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // Read the maximum of the internal buffer and `out`
        let to_read = out.remaining().max(self.capacity);
        let r = match ready!(self.poll_fill_buf_impl(cx, to_read)) {
            Ok(buf) => {
                let to_consume = out.remaining().min(buf.len());
                out.put_slice(&buf[..to_consume]);
                self.consume(to_consume);
                Ok(())
            }
            Err(e) => Err(e),
        };
        Poll::Ready(r)
    }
}

impl AsyncBufRead for AsyncArchiveFacetReader {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<&[u8]>> {
        let capacity = self.capacity;
        self.get_mut().poll_fill_buf_impl(cx, capacity)
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        match &mut self.buffer {
            Buffer::Empty => assert_eq!(amt, 0, "cannot consume from empty buffer"),
            Buffer::Ready(b) => match b.len().cmp(&amt) {
                std::cmp::Ordering::Less => panic!("{amt} exceeds buffer sized of {}", b.len()),
                std::cmp::Ordering::Greater => *b = b.slice(amt..),
                std::cmp::Ordering::Equal => self.buffer = Buffer::Empty,
            },
            Buffer::Pending(_) => panic!("cannot consume from pending buffer"),
        }
        self.at += amt as u64;
    }
}

#[derive(Clone)]
pub struct AsyncArchiveReader<T: AsyncArchiveSource + 'static> {
    archive: T,
    members: Arc<SchemaMetadataManager>,
}


impl<T: AsyncArchiveSource + 'static> AsyncArchiveReader<T> {
    pub fn file_index(&self) -> &FileIndex {
        self.archive.file_index()
    }

    pub fn file_index_mut(&mut self) -> &mut FileIndex {
        self.archive.file_index_mut()
    }

    async fn init_from_archive(archive: T) -> io::Result<Self> {
        let mut members = SchemaMetadataManager::default();
        for (i, name) in archive.file_names().iter().enumerate() {
            // Roles come from the manifest only (conformance: no member-name dependence other
            // than `mzpeak_index.json`); unlisted, unknown and proprietary members are skipped,
            // exactly like the sync `ArchiveReader::from_archive`.
            let Some(tp) = archive
                .file_index()
                .iter()
                .find(|s| s.name == *name)
                .map(|s| s.archive_type())
            else {
                continue;
            };
            if matches!(tp, MzPeakArchiveType::Other | MzPeakArchiveType::Proprietary) {
                continue;
            }
            let metadata = archive.metadata_for_index(i).await.map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{name} classified as {tp:?} was expected to be a Parquet file: {e}"),
                )
            })?;

            let entry = MzPeakArchiveEntry {
                entry_index: i,
                metadata: Some(metadata),
                name: name.clone(),
                entry_type: tp,
            };
            members.add_entry(entry);
        }
        Ok(Self {
            archive,
            members: Arc::new(members),
        })
    }

    pub async fn from_store_path(
        store: Arc<dyn ObjectStore>,
        path: ObjectPath,
    ) -> io::Result<Self> {
        let archive = T::from_store_path(store, path).await?;
        Self::init_from_archive(archive).await
    }

    pub async fn from_url<P: AsRef<str>>(uri: P) -> io::Result<AsyncArchiveReader<T>> {
        let parsed = Url::parse(uri.as_ref()).map_err(|e| io::Error::other(e))?;
        let path = parsed.path();
        let n = uri.as_ref().len() - path.len() + 1;
        let host = &uri.as_ref()[..n];
        let op = opendal::Operator::from_uri(host)?;

        let store = Arc::new(object_store_opendal::OpendalStore::new(op));
        let source = T::from_store_path(store, path.into()).await?;
        AsyncArchiveReader::init_from_archive(source).await
    }

    pub async fn read_entry(&self, entity_type: &EntityType, data_kind: &DataKind) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(entry) = self.members.find_entry_for(entity_type, data_kind) {
            return self.archive.read_index(entry.entry_index, entry.metadata.clone()).await
        }
        if let Some(entry) = self.file_index().find_entry(entity_type, data_kind) {
            let handle = self.open_stream(&entry.name).await?;
            return ParquetRecordBatchStreamBuilder::new(handle).await.map_err(|e| e.into())
        } else {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{entity_type:?} {data_kind:?} not found")));
        }
    }

    pub async fn chromatograms_metadata(
        &self,
    ) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.chromatogram_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Chromatogram metadata entry not found",
            ))
        }
    }

    pub async fn chromatograms_metadata_precursors(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.chromatogram_precursor_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Chromatogram metadata entry not found",
            ))
        }
    }

    pub async fn chromatograms_metadata_selected_ions(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.chromatogram_selected_ion_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Chromatogram metadata entry not found",
            ))
        }
    }

    pub async fn chromatograms_data(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.chromatogram_data_arrays.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Chromatogram data entry not found",
            ))
        }
    }

    pub async fn spectra_data(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.spectrum_data_arrays.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Spectrum data entry not found",
            ))
        }
    }

    pub async fn spectrum_peaks(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.peaks_data_arrays.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Spectrum peak data entry not found",
            ))
        }
    }

    pub async fn spectrum_metadata(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.spectrum_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                .await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Spectrum metadata entry not found",
            ))
        }
    }

    pub async fn spectrum_metadata_scans(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.spectrum_scan_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap())).await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Spectrum metadata entry not found",
            ))
        }
    }

    pub async fn spectrum_metadata_precursors(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.spectrum_precursor_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap())).await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Spectrum metadata entry not found",
            ))
        }
    }

    pub async fn spectrum_metadata_selected_ions(&self) -> io::Result<ParquetRecordBatchStreamBuilder<T::File>> {
        if let Some(meta) = self.members.spectrum_selected_ion_metadata.as_ref() {
            self.archive
                .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap())).await
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Spectrum metadata entry not found",
            ))
        }
    }

    pub async fn wavelength_spectrum_data(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchStreamBuilder<T::File>>> {
        if let Some(meta) = self.members.wavelength_data_arrays.as_ref() {
            Some(
                self.archive
                    .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                    .await,
            )
        } else {
            None
        }
    }

    pub async fn wavelength_spectrum_metadata(
        &self,
    ) -> Option<io::Result<ParquetRecordBatchStreamBuilder<T::File>>> {
        if let Some(meta) = self.members.wavelength_metadata.as_ref() {
            Some(
                self.archive
                    .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                    .await,
            )
        } else {
            None
        }
    }

    pub async fn wavelength_spectrum_metadata_scans(&self) -> Option<io::Result<ParquetRecordBatchStreamBuilder<T::File>>> {
        if let Some(meta) = self.members.wavelength_scan_metadata.as_ref() {
            Some(self.archive
                 .read_index(meta.entry_index, Some(meta.metadata.clone().unwrap()))
                 .await)

        } else {
            None
        }
    }

    pub fn list_files(&self) -> &[String] {
        self.archive.file_names()
    }

    pub fn open_stream(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<<T as AsyncArchiveSource>::File, io::Error>> {
        self.archive.open_stream(name)
    }

    /// Check if an entry's checksum matches the checksum stored in the file index.
    ///
    /// Returns `Some` when `entry.checksum` is `Some`, `None` otherwise
    pub async fn check_entry_integrity(&self, entry: &FileEntry) -> io::Result<Option<bool>> {
        let mut stream = self.open_stream(&entry.name).await?;
        let chksm = checksum_stream_async(&mut stream).await?;
        Ok(entry.checksum.as_ref().map(|v| *v == chksm))
    }

    /// Check if all the entries in the archive match their checksums.
    ///
    /// ## Returns
    /// - The main status flag: `Some` if all entries have a checksum recorded. `None` otherwise.
    /// - Each failed entry and its computed checksum if it was resolved, None otherwise.
    pub async fn check_archive_integrity(&self) -> io::Result<(Option<bool>, Vec<(FileEntry, Option<String>)>)> {
        let mut failed = Vec::new();
        let mut valid = Some(true);
        for e in self.file_index().iter() {
            let state = self.check_entry_integrity(e).await?;
            match state {
                Some(true) => continue,
                Some(false) => {
                    failed.push((
                        e.clone(),
                        match self.open_stream(&e.name).await {
                            Ok(mut v) => checksum_stream_async(&mut v).await.ok(),
                            Err(_) => None
                        }

                    ));
                    valid = valid.map(|v| v && false);
                }
                None => {
                    failed.push((
                        e.clone(),
                        match self.open_stream(&e.name).await {
                            Ok(mut v) => checksum_stream_async(&mut v).await.ok(),
                            Err(_) => None
                        }

                    ));
                    valid = None;
                }
            }
        }
        Ok((valid, failed))
    }
}

#[cfg(test)]
mod test {
    use tokio::io::AsyncReadExt;

    use crate::archive::MzPeakArchiveType;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[test_log::test]
    async fn test_local() -> io::Result<()> {
        let store = object_store::local::LocalFileSystem::new_with_prefix(".")?;

        let handle = AsyncZipArchiveSource::new(Arc::new(store), "small.mzpeak".into()).await?;

        for (i, f) in handle.file_names().iter().enumerate() {
            if f.ends_with(MzPeakArchiveType::SpectrumMetadata.tag_file_suffix()) {
                let dataset = handle.read_index(i, None).await?;
                let meta = dataset.metadata();
                let kv_data = meta.file_metadata().key_value_metadata().unwrap();
                assert!(!kv_data.is_empty())
            }
        }

        assert_eq!(handle.file_index().len(), 10);

        let mut buf = String::new();
        let mut reader = handle.open_stream("mzpeak_index.json").await?;
        reader.read_to_string(&mut buf).await?;
        assert!(buf.len() > 0);

        Ok(())
    }

    /// Audit #9: roles come from `mzpeak_index.json` only. A listed Parquet member with a
    /// non-standard name resolves to its role; an unlisted member with a role-like suffix, an
    /// unknown-role member and a proprietary member are skipped (none is Parquet, so the old
    /// suffix fallback failed on `spectra_data.parquet`).
    #[tokio::test]
    async fn test_roles_from_manifest_only() -> io::Result<()> {
        use std::io::Write;
        let batch = arrow::record_batch::RecordBatch::try_from_iter([(
            "x",
            Arc::new(arrow::array::Int64Array::from(vec![1i64])) as arrow::array::ArrayRef,
        )])
        .unwrap();
        let mut parquet_bytes = Vec::new();
        let mut w =
            parquet::arrow::ArrowWriter::try_new(&mut parquet_bytes, batch.schema(), None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let index = r#"{"files":[
            {"name":"member_a","entity_type":"spectrum","data_kind":"metadata"},
            {"name":"notes.bin","entity_type":"unheard_of","data_kind":"metadata"},
            {"name":"raw.d.gz","entity_type":"spectrum","data_kind":"proprietary"}
        ],"metadata":{}}"#;
        let mut zip_bytes = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut zip_bytes);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, data) in [
                ("member_a", parquet_bytes.as_slice()),
                ("spectra_data.parquet", b"not parquet".as_slice()),
                ("notes.bin", b"not parquet".as_slice()),
                ("raw.d.gz", b"not parquet".as_slice()),
                ("mzpeak_index.json", index.as_bytes()),
            ] {
                z.start_file(name, opts).unwrap();
                z.write_all(data)?;
            }
            z.finish().unwrap();
        }
        let store = Arc::new(object_store::memory::InMemory::new());
        let path = ObjectPath::from("t.mzpeak");
        store.put(&path, zip_bytes.into_inner().into()).await?;

        let reader =
            AsyncArchiveReader::<AsyncZipArchiveSource>::from_store_path(store, path).await?;
        let m = &reader.members;
        assert_eq!(m.spectrum_metadata.as_ref().map(|e| e.name.as_str()), Some("member_a"));
        assert!(m.spectrum_data_arrays.is_none());
        assert!(m.peaks_data_arrays.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[test_log::test]
    async fn test_local_opendal() -> io::Result<()> {
        struct Server(std::process::Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let socket = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let address = socket.local_addr()?;
        drop(socket);
        let child = std::process::Command::new("miniserve")
            .args([".", "--interfaces", "127.0.0.1", "--port", &address.port().to_string()])
            .stdout(std::process::Stdio::null()).spawn();
        let mut server = match child {
            Ok(child) => Server(child),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                log::warn!("miniserve not installed, skipping HTTP transport test");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::net::TcpStream::connect(address).is_err() {
            if let Some(status) = server.0.try_wait()? {
                return Err(io::Error::other(format!("miniserve exited before accepting connections ({status})")));
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "miniserve startup"));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let url = format!("http://{address}/small.mzpeak");
        let handle = AsyncArchiveReader::<AsyncZipArchiveSource>::from_url(&url).await?.archive;
        for (i, f) in handle.file_names().iter().enumerate() {
            if f.ends_with(MzPeakArchiveType::SpectrumMetadata.tag_file_suffix()) {
                let dataset = handle.read_index(i, None).await?;
                let meta = dataset.metadata();
                let kv_data = meta.file_metadata().key_value_metadata().unwrap();
                assert!(!kv_data.is_empty())
            }
        }

        assert_eq!(handle.file_index().len(), 10);

        let mut buf = String::new();
        let mut reader = handle.open_stream("mzpeak_index.json").await?;
        reader.read_to_string(&mut buf).await?;
        assert!(buf.len() > 0);
        Ok(())
    }
}
