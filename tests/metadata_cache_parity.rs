//! Compare the export reader's bounded metadata path with one indexed read per spectrum.
use std::{
    io::{Cursor, Write},
    sync::Arc,
};

use arrow::array::{ArrayRef, Float64Array, RecordBatch, StringArray, UInt64Array};
use mzpeak_prototyping::MzPeakReader;
use parquet::{arrow::ArrowWriter, file::properties::WriterProperties};
use serde_json::json;

const COUNT: usize = 517;

fn batch(columns: Vec<(&str, ArrayRef)>) -> RecordBatch {
    RecordBatch::try_from_iter(columns).unwrap()
}

fn parquet(batch: RecordBatch) -> Vec<u8> {
    let props = WriterProperties::builder()
        .set_data_page_row_count_limit(13)
        .set_write_batch_size(13)
        .set_max_row_group_row_count(Some(97))
        .build();
    let mut bytes = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut bytes, batch.schema(), Some(props)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    bytes
}

fn index(ordinal: usize) -> u64 {
    (ordinal * 3) as u64
}
fn name(ordinal: usize) -> String {
    format!("scan={}", ordinal + 1)
}

fn parent(ordinal: usize, slot: usize) -> usize {
    match (ordinal % 5, slot) {
        (3, _) | (_, 0) => ordinal - 2,
        _ => ordinal - 1,
    }
}

fn parent_index(ordinal: usize, slot: usize) -> Option<u64> {
    (!(ordinal % 5 == 4 && slot == 0)).then(|| index(parent(ordinal, slot)))
}

fn archive() -> Vec<u8> {
    let metadata = batch(vec![
        (
            "index",
            Arc::new(UInt64Array::from_iter_values((0..COUNT).map(index))),
        ),
        (
            "id",
            Arc::new(StringArray::from_iter_values((0..COUNT).map(name))),
        ),
        (
            "time",
            Arc::new(Float64Array::from_iter_values((0..COUNT).map(|i| i as f64))),
        ),
    ]);
    let scan_rows: Vec<_> = (0..2)
        .flat_map(|slot| (0..COUNT).rev().map(move |i| (i, slot)))
        .collect();
    let scans = batch(vec![
        (
            "source_index",
            Arc::new(UInt64Array::from_iter_values(
                scan_rows.iter().map(|&(i, _)| index(i)),
            )),
        ),
        (
            "scan_start_time",
            Arc::new(Float64Array::from_iter_values(
                scan_rows
                    .iter()
                    .map(|&(i, slot)| i as f64 + slot as f64 / 8.0),
            )),
        ),
        (
            "filter_string",
            Arc::new(StringArray::from_iter_values(
                scan_rows
                    .iter()
                    .map(|&(i, slot)| format!("scan {i}, event {slot}")),
            )),
        ),
    ]);
    let precursor_rows: Vec<_> = (2..COUNT).flat_map(|i| [(i, 0), (i, 1)]).collect();
    let precursors = batch(vec![
        (
            "source_index",
            Arc::new(UInt64Array::from_iter_values(
                precursor_rows.iter().map(|&(i, _)| index(i)),
            )),
        ),
        (
            "precursor_index",
            Arc::new(UInt64Array::from_iter(
                precursor_rows
                    .iter()
                    .map(|&(i, slot)| parent_index(i, slot)),
            )),
        ),
        (
            "precursor_id",
            Arc::new(StringArray::from_iter(
                precursor_rows.iter().map(|&(i, slot)| {
                    if parent_index(i, slot).is_none() {
                        Some("mzspec:PXD000001:external:scan:2".to_owned())
                    } else if i % 2 == 0 {
                        None
                    } else {
                        Some(name(parent(i, slot)))
                    }
                }),
            )),
        ),
    ]);
    // Interleave spectra and use three ions for two distinct precursors so the
    // positional pairing shortcut cannot mask a bad foreign-key join.
    let ion_rows: Vec<_> = (0..3)
        .flat_map(|slot| {
            (2..COUNT)
                .rev()
                .filter(move |i| slot < 2 || i % 5 != 3)
                .map(move |i| (i, slot))
        })
        .collect();
    let ions = batch(vec![
        (
            "source_index",
            Arc::new(UInt64Array::from_iter_values(
                ion_rows.iter().map(|&(i, _)| index(i)),
            )),
        ),
        (
            "precursor_index",
            Arc::new(UInt64Array::from_iter(
                ion_rows
                    .iter()
                    .map(|&(i, slot)| parent_index(i, usize::from(slot > 0))),
            )),
        ),
        (
            "selected_ion_mz",
            Arc::new(Float64Array::from_iter_values(
                ion_rows
                    .iter()
                    .map(|&(i, slot)| 100.0 + (i * 4 + slot) as f64),
            )),
        ),
    ]);
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut files = Vec::new();
    for (name, kind, rows) in [
        ("main.parquet", "metadata", metadata),
        ("events.parquet", "scans", scans),
        ("precursors.parquet", "precursors", precursors),
        ("ions.parquet", "selected_ions", ions),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(&parquet(rows)).unwrap();
        files.push(json!({"name":name, "entity_type":"spectrum", "data_kind":kind}));
    }
    zip.start_file("mzpeak_index.json", options).unwrap();
    zip.write_all(
        json!({"files":files, "metadata":{"version":"0.9.0"}})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    zip.finish().unwrap().into_inner()
}

#[test]
fn metadata_read_ahead_matches_indexed_reads_across_two_windows() {
    let content: bytes::Bytes = archive().into();
    let mut indexed = MzPeakReader::from_buf(content.clone()).unwrap();
    let mut prefetched = MzPeakReader::from_buf(content).unwrap();
    let ids: Vec<_> = (0..COUNT).map(index).collect();
    for window in ids.chunks(512) {
        prefetched.prefetch_spectrum_metadata(window).unwrap();
        for &id in window {
            let ordinal = (id / 3) as usize;
            let expected = indexed.get_spectrum_metadata(id).unwrap().unwrap();
            let cached = prefetched.get_spectrum_metadata(id).unwrap().unwrap();
            assert_eq!(cached.index as u64, id);
            assert_eq!(cached.id, name(ordinal));
            assert_eq!(cached, expected, "metadata at index {id}");
            let times: Vec<_> = cached
                .acquisition
                .scans
                .iter()
                .map(|event| event.start_time)
                .collect();
            assert_eq!(times, [ordinal as f64, ordinal as f64 + 0.125]);
            if ordinal >= 2 {
                assert_eq!(cached.precursor.len(), 2);
                let first = if parent_index(ordinal, 0).is_none() {
                    "mzspec:PXD000001:external:scan:2".to_owned()
                } else {
                    name(parent(ordinal, 0))
                };
                let second = name(parent(ordinal, 1));
                assert_eq!(
                    cached.precursor[0].precursor_id.as_deref(),
                    Some(first.as_str())
                );
                assert_eq!(
                    cached.precursor[1].precursor_id.as_deref(),
                    Some(second.as_str())
                );
                let mz: Vec<Vec<_>> = cached
                    .precursor
                    .iter()
                    .map(|p| p.ions.iter().map(|ion| ion.mz).collect())
                    .collect();
                let start = 100.0 + (ordinal * 4) as f64;
                let second_ions = if ordinal % 5 == 3 {
                    vec![start + 1.0]
                } else {
                    vec![start + 1.0, start + 2.0]
                };
                assert_eq!(
                    mz,
                    [vec![start], second_ions],
                    "ion ownership at index {id}"
                );
            }
        }
    }
    assert!(
        prefetched
            .get_spectrum_metadata(index(0) + 1)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        prefetched.get_spectrum_metadata(index(0)).unwrap(),
        indexed.get_spectrum_metadata(index(0)).unwrap(),
        "an earlier sparse index remains available after cache rollover"
    );
}
