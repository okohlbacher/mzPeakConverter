//! Export through the unmodified HUPO-PSI reference reader for independent comparison.
use mzdata::io::mzml::MzMLWriter;
use mzdata::prelude::*;
use mzpeak_prototyping::MzPeakReader;
use std::{env, error::Error, fs::File, io::BufWriter, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().collect();
    let mut reader = MzPeakReader::new(Path::new(&args[1]))?;
    let mut output = MzMLWriter::new(BufWriter::new(File::create(&args[2])?));
    output.copy_metadata_from(&reader);
    let spectra = reader.len();
    let chromatograms = reader.count_chromatograms();
    output.set_spectrum_count(spectra as u64);
    output.chromatogram_count = chromatograms as u64;
    // Only emit chromatograms actually returned by the reference reader.
    output.wrote_summaries = true;
    for i in 0..spectra {
        let spectrum = reader.get_spectrum_by_index(i).ok_or_else(|| format!("reference reader could not read spectrum {i}"))?;
        output.write_spectrum(&spectrum)?;
    }
    for i in 0..chromatograms {
        let chromatogram = reader.get_chromatogram_by_index(i).ok_or_else(|| format!("reference reader could not read chromatogram {i}"))?;
        output.write_chromatogram(&chromatogram)?;
    }
    output.close()?;
    Ok(())
}
