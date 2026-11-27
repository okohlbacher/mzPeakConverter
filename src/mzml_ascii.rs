//! Write ASCII arrays without mzdata's invalid trailing-space CURIE. Other
//! arrays, the headers, and observation descriptors still use its writer.
use std::io::{self, Write};

use mzdata::io::mzml::{MzMLWriter, MzMLWriterError, MzMLWriterState};
use mzdata::prelude::*;
use mzdata::spectrum::{
    BinaryArrayMap, BinaryDataArrayType, Chromatogram, MultiLayerSpectrum, RefPeakDataLevel,
    bindata::BinaryCompressionType,
};
use mzdata::{Param, curie};
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};

fn has_ascii(arrays: &BinaryArrayMap) -> bool {
    arrays
        .iter()
        .any(|(_, array)| array.dtype == BinaryDataArrayType::ASCII)
}

pub(crate) fn write_arrays<W: Write>(
    w: &mut MzMLWriter<W>,
    arrays: &BinaryArrayMap,
    default_len: usize,
) -> Result<(), MzMLWriterError> {
    if !has_ascii(arrays) {
        return w.write_binary_data_arrays(arrays, default_len);
    }

    let count = arrays.len().to_string();
    let mut list = BytesStart::new("binaryDataArrayList");
    list.push_attribute(("count", count.as_str()));
    w.write_event(Event::Start(list))?;
    let mut ordered: Vec<_> = arrays.iter().collect();
    ordered.sort_by_key(|(kind, _)| *kind);
    for (_, array) in ordered {
        if array.dtype != BinaryDataArrayType::ASCII {
            w.write_binary_data_array(array, default_len)?;
            continue;
        }

        let decoded = array.decode()?;
        let length = decoded.iter().filter(|byte| **byte == 0).count();
        let encoded = array.encode_bytestring(BinaryCompressionType::NoCompression);
        let encoded_length = encoded.len().to_string();
        let length_text = length.to_string();
        let mut tag = BytesStart::new("binaryDataArray");
        tag.push_attribute(("encodedLength", encoded_length.as_str()));
        if length != default_len {
            tag.push_attribute(("arrayLength", length_text.as_str()));
        }
        if let (Some(id), Some(default)) = (
            array.data_processing_reference(),
            w.run.default_data_processing_id.as_deref(),
        ) && id != default
        {
            tag.push_attribute(("dataProcessingRef", id));
        }
        w.write_event(Event::Start(tag))?;
        w.write_param(
            &Param::builder()
                .curie(curie!(MS:1001479))
                .name("null-terminated ASCII string")
                .build(),
        )?;
        w.write_param(&BinaryCompressionType::NoCompression.as_param().unwrap())?;
        w.write_param(&array.name.as_param(Some(array.unit)))?;
        w.write_event(Event::Start(BytesStart::new("binary")))?;
        // encode_bytestring emits Base64, including for uncompressed payloads.
        let encoded = std::str::from_utf8(&encoded).expect("base64 is ASCII");
        w.write_event(Event::Text(BytesText::new(encoded)))?;
        w.write_event(Event::End(BytesEnd::new("binary")))?;
        w.write_event(Event::End(BytesEnd::new("binaryDataArray")))?;
    }
    w.write_event(Event::End(BytesEnd::new("binaryDataArrayList")))
}

pub(crate) fn write_spectrum<W: Write>(
    w: &mut MzMLWriter<W>,
    spectrum: &MultiLayerSpectrum,
) -> io::Result<()> {
    let RefPeakDataLevel::RawData(arrays) = spectrum.peaks() else {
        return SpectrumWriter::write(w, spectrum).map(|_| ());
    };
    if !has_ascii(arrays) {
        return SpectrumWriter::write(w, spectrum).map(|_| ());
    }

    (|| -> Result<(), MzMLWriterError> {
        if w.state < MzMLWriterState::SpectrumList {
            w.start_spectrum_list()?;
        } else if w.state != MzMLWriterState::SpectrumList {
            return Err(MzMLWriterError::InvalidActionError(w.state));
        }
        let position = w.stream_position()?;
        w.spectrum_offset_index
            .insert(spectrum.id().to_string(), position);
        let summary = w.spectrum_has_summaries(spectrum);
        let n = w.start_spectrum(spectrum, &mut BytesStart::new("spectrum"), &summary)?;
        w.write_spectrum_descriptors(spectrum, &summary)?;
        write_arrays(w, arrays, n)?;
        w.write_event(Event::End(BytesEnd::new("spectrum")))
    })()
    .map_err(io::Error::other)
}

pub(crate) fn write_chromatogram<W: Write>(
    w: &mut MzMLWriter<W>,
    chromatogram: &Chromatogram,
) -> Result<(), MzMLWriterError> {
    if !has_ascii(&chromatogram.arrays) {
        return w.write_chromatogram(chromatogram);
    }
    if w.state < MzMLWriterState::ChromatogramList {
        w.start_chromatogram_list()?;
    } else if w.state != MzMLWriterState::ChromatogramList {
        return Err(MzMLWriterError::InvalidActionError(w.state));
    }
    let position = w.stream_position()?;
    w.chromatogram_offset_index
        .insert(chromatogram.id().to_string(), position);
    let n = w.start_chromatogram(chromatogram, &mut BytesStart::new("chromatogram"))?;
    w.write_param_list(chromatogram.params().iter())?;
    if let Some(precursor) = chromatogram.precursor() {
        w.write_precursor(std::iter::once(precursor))?;
    }
    if let Some(product) = chromatogram.product() {
        w.write_product(product)?;
    }
    write_arrays(w, &chromatogram.arrays, n)?;
    w.write_event(Event::End(BytesEnd::new("chromatogram")))
}
