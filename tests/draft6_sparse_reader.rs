//! Write a sparse point archive with Arrow directly so the reader sees Draft 6
//! names and list/string widths independent of the converter's writer.
use std::io::{Cursor, Write};
use std::sync::Arc;

use arrow::array::{
    ArrayRef, Float32Array, Float64Array, ListArray, RecordBatch, StringArray, StructArray,
    UInt64Array,
};
use arrow::datatypes::Float64Type;
use mzdata::mzpeaks::coordinate::SimpleInterval;
use mzdata::prelude::*;
use mzpeak_prototyping::MzPeakReader;
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use serde_json::json;
use sha2::{Digest, Sha512};

#[path = "common/range_query.rs"]
mod range_query;

fn encode(batch: RecordBatch, footer: Vec<KeyValue>) -> Vec<u8> {
    encode_with_row_group_rows(batch, footer, 9_999)
}

fn encode_with_row_group_rows(batch: RecordBatch, footer: Vec<KeyValue>, rows: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(footer))
        .set_max_row_group_row_count(Some(rows))
        .build();
    let mut writer = ArrowWriter::try_new(&mut bytes, batch.schema(), Some(props)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    bytes
}

#[test]
fn nullable_point_coordinates_are_decoded_before_range_filtering() {
    const N: usize = 10_004;
    let opt_label = StructArray::try_from(vec![(
        "opt_label",
        Arc::new(StringArray::from(vec![Some("before"), None, Some("after")])) as ArrayRef,
    )])
    .unwrap();
    let model =
        ListArray::from_iter_primitive::<Float64Type, _, _>([None, None, Some(vec![Some(2.0)])]);
    let metadata = RecordBatch::try_from_iter(vec![
        (
            "index",
            Arc::new(UInt64Array::from(vec![0, 1, 2])) as ArrayRef,
        ),
        (
            "id",
            Arc::new(StringArray::from(vec!["scan=1", "scan=2", "scan=3"])) as ArrayRef,
        ),
        (
            "time",
            Arc::new(Float64Array::from(vec![1.0, 2.0, 3.0])) as ArrayRef,
        ),
        (
            "number_of_data_points",
            Arc::new(UInt64Array::from(vec![1, 0, N as u64])) as ArrayRef,
        ),
        (
            "polynomial_delta_coordinate_interpolation",
            Arc::new(model) as ArrayRef,
        ),
        ("opt_details", Arc::new(opt_label) as ArrayRef),
    ])
    .unwrap();
    let metadata = encode(metadata, Vec::new());

    // Omit every signal row for metadata index 1. The profile at index 2
    // spans two row groups and has marked zero flanks on both sides of their boundary.
    let marked = |i| matches!(i, 0 | 9_997 | 9_998 | 10_003);
    let ids = UInt64Array::from_iter_values(std::iter::once(0).chain(std::iter::repeat_n(2, N)));
    let mz = Float64Array::from_iter(
        std::iter::once(Some(55.0)).chain((0..N).map(|i| (!marked(i)).then_some(i as f64 * 2.0))),
    );
    let intensity = Float32Array::from_iter(
        std::iter::once(Some(1.0)).chain((0..N).map(|i| (!marked(i)).then_some((i + 1) as f32))),
    );
    let points = StructArray::try_from(vec![
        ("spectrum_index", Arc::new(ids) as ArrayRef),
        ("mz", Arc::new(mz) as ArrayRef),
        ("intensity", Arc::new(intensity) as ArrayRef),
    ])
    .unwrap();
    let signal = RecordBatch::try_from_iter(vec![("point", Arc::new(points) as ArrayRef)]).unwrap();
    let array_index = json!({"prefix":"point","entries":[
        {"path":"point.spectrum_index","context":"spectrum","array_name":"index array",
         "array_type":"MS:1003870","data_type":"MS:1000522","unit":null,
         "buffer_format":"index","buffer_priority":"primary","sorting_rank":0},
        {"path":"point.mz","context":"spectrum","array_name":"m/z array",
         "array_type":"MS:1000514","data_type":"MS:1000523","unit":"MS:1000040",
         "buffer_format":"point","buffer_priority":"primary","sorting_rank":1,
         "transform":"MS:1003902"},
        {"path":"point.intensity","context":"spectrum","array_name":"intensity array",
         "array_type":"MS:1000515","data_type":"MS:1000521","unit":"MS:1000131",
         "buffer_format":"point","buffer_priority":"primary","sorting_rank":null,
         "transform":"MS:1003901"},
    ]});
    let signal = encode(
        signal,
        vec![
            KeyValue::new("spectrum_array_index".to_string(), array_index.to_string()),
            KeyValue::new("spectrum_count".to_string(), "3".to_string()),
        ],
    );
    let precursors = RecordBatch::try_from_iter(vec![
        ("source_index", Arc::new(UInt64Array::from(vec![0, 2, 2])) as ArrayRef),
        ("precursor_index", Arc::new(UInt64Array::from(vec![None, None, None])) as ArrayRef),
        ("precursor_id", Arc::new(StringArray::from(vec!["scan=2", "scan=1", "scan=2"])) as ArrayRef),
    ]).unwrap();
    // The side table interleaves spectra, but each spectrum's local ion order
    // remains meaningful. The indexed per-spectrum path never sees the interleaving.
    let selected_ions = RecordBatch::try_from_iter(vec![
        ("source_index", Arc::new(UInt64Array::from(vec![2, 0, 2, 0])) as ArrayRef),
        ("precursor_index", Arc::new(UInt64Array::from(vec![None, None, None, None])) as ArrayRef),
        ("selected_ion_mz", Arc::new(Float64Array::from(vec![210.0, 100.0, 200.0, 110.0])) as ArrayRef),
    ]).unwrap();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut files = Vec::new();
    for (name, kind, bytes, mapping) in [
        (
            "spectra_metadata.parquet",
            "metadata",
            metadata,
            json!([
              {"name":"scan start time","path":"time","accession":"MS:1000016","unit":"UO:0000031"},
              {"name":"number of data points","path":"number_of_data_points","accession":"MS:1003060"},
              {"name":"polynomial delta coordinate interpolation","path":"polynomial_delta_coordinate_interpolation","accession":"MS:1003821"},
              {"name":"layout test label","path":"opt_details.opt_label"},
            ]),
        ),
        ("spectra_data.parquet", "data_arrays", signal, json!([])),
        ("foreign-precursors.parquet", "precursors", encode(precursors, Vec::new()), json!([])),
        ("foreign-selected-ions.parquet", "selected_ions", encode_with_row_group_rows(selected_ions, Vec::new(), 2), json!([])),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(&bytes).unwrap();
        files.push(
            json!({"name":name,"entity_type":"spectrum","data_kind":kind,
            "checksum":format!("{:x}",Sha512::digest(&bytes)),"column_mapping":mapping}),
        );
    }
    zip.start_file("mzpeak_index.json", options).unwrap();
    zip.write_all(
        json!({"files":files, "metadata":{"version":"0.9.0"}})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let mut reader = MzPeakReader::from_buf(zip.finish().unwrap().into_inner().into()).unwrap();

    assert_eq!(reader.len(), 3);
    let before = reader.get_spectrum_metadata(0).unwrap().unwrap();
    assert_eq!(
        before
            .params()
            .iter()
            .find(|p| p.name == "layout test label")
            .unwrap()
            .value
            .to_string(),
        "before"
    );
    let after = reader.get_spectrum_metadata(2).unwrap().unwrap();
    let precursor_values = |s: &mzdata::spectrum::SpectrumDescription| s.precursor.iter()
        .map(|p| (p.precursor_id.clone().unwrap(), p.ions.iter().map(|ion| ion.mz).collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    assert_eq!(precursor_values(&before), vec![("scan=2".into(), vec![100.0, 110.0])]);
    assert_eq!(precursor_values(&after), vec![("scan=1".into(), vec![210.0]), ("scan=2".into(), vec![200.0])]);
    // An export can select only part of a page. Reuse descriptions keyed by ID
    // and leave an unrelated random read on the normal indexed path.
    reader.prefetch_spectrum_metadata(&[0, 2]).unwrap();
    for expected in [before, after] {
        let cached = reader.get_spectrum_metadata(expected.index as u64).unwrap().unwrap();
        assert_eq!(format!("{cached:?}"), format!("{expected:?}"));
    }
    let missing = reader.get_spectrum(1).unwrap();
    assert_eq!(missing.peaks().len(), 0);
    assert!(
        missing
            .params()
            .iter()
            .all(|p| p.name != "layout test label")
    );

    let entry = reader.get_spectrum_arrays(2).unwrap().unwrap();
    let mz = entry.mzs().unwrap();
    let intensity = entry.intensities().unwrap();
    assert_eq!(mz.len(), N);
    for i in [0, 9_997, 9_998, 10_003] {
        assert_eq!(mz[i], i as f64 * 2.0);
        assert_eq!(intensity[i], 0.0);
        let (rows, _) = reader
            .extract_signal(
                SimpleInterval::new(2.9, 3.1),
                Some(SimpleInterval::new(mz[i], mz[i])),
                None,
                None,
            )
            .unwrap();
        let mut expected = Vec::new();
        range_query::expected(2, &entry, Some((mz[i], mz[i])), &mut expected);
        assert_eq!(range_query::rows(rows), expected);
    }
}
