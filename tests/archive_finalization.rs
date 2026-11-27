use mzpeak_prototyping::archive::ZipArchiveWriter;
use mzpeak_prototyping::validation::{SHA512HashingStream, checksum_stream};
use std::io::{self, Cursor, Seek, SeekFrom, Write};

struct ShortWriter(Vec<u8>);
impl Write for ShortWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(&bytes[..bytes.len().min(3)])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn checksum_covers_every_written_byte_once_on_partial_writes() {
    let input = b"0123456789abcdef";
    let mut stream = SHA512HashingStream::new_salted(ShortWriter(Vec::new()), b"salt");
    stream.write_all(input).unwrap();
    let digest = stream.digest();
    assert_eq!(stream.into_inner().0, input);
    assert_eq!(digest.digest, checksum_stream(&mut &input[..]).unwrap());
    let salted = [b"salt".as_slice(), input].concat();
    assert_eq!(
        digest.salted_digest.unwrap(),
        checksum_stream(&mut salted.as_slice()).unwrap()
    );
}

#[derive(Default)]
struct BrokenDirectory(Cursor<Vec<u8>>);
impl Seek for BrokenDirectory {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}
impl Write for BrokenDirectory {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.starts_with(b"PK\x01\x02") {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "central directory write failed"));
        }
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn finish_propagates_central_directory_failure() {
    let mut archive = ZipArchiveWriter::new(BrokenDirectory::default());
    archive.start_other(&"note.txt").unwrap();
    archive.write_all(b"valid member data").unwrap();
    let err = archive.finish().unwrap_err();
    let io_error = io::Error::from(err);
    assert_eq!(io_error.kind(), io::ErrorKind::StorageFull);
}
