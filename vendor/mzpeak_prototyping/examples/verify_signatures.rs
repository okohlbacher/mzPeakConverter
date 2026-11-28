use std::{fs, io, path};

use clap::Parser;
use env_logger;
use mzpeak_prototyping::{
    MzPeakReader,
    validation,
};

#[derive(Parser)]
struct App {
    #[arg()]
    filename: path::PathBuf,
    signatures: path::PathBuf,
}

fn main() -> io::Result<()> {
    env_logger::init();
    let args = App::parse();
    let reader = MzPeakReader::new(&args.filename)?;
    let signatures_file = parquet::arrow::arrow_reader::ArrowReaderBuilder::try_new(
        fs::File::open(&args.signatures)?,
    )?
    .build()?;
    for batch in signatures_file {
        let batch = batch.map_err(io::Error::other)?;
        for segment in validation::segment_signature_from_record_batch(&batch)? {
            let mut stream = reader.open_stream(&segment.filename)?;
            let digest = segment.read_digest_from(&mut stream)?;
            if !matches!(
                segment.verify_against(&digest).map_err(io::Error::other)?,
                validation::VerificationStatus::VerifiedSignature { .. }
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid signature for {}", segment.filename),
                ));
            }
        }
    }

    Ok(())
}
