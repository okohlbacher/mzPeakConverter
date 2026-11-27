use std::path::PathBuf;
use std::process::Command;

use arrow::array::{Array, AsArray};
use arrow::datatypes::{Float64Type, Int64Type, UInt32Type};
use mzdata::mzpeaks::coordinate::SimpleInterval;
use mzdata::prelude::*;
use mzdata::spectrum::{ArrayType, BinaryDataArrayType, DataArray, SignalContinuity};
use mzpeak_prototyping::chunk_series::ChunkingStrategy;
use mzpeak_prototyping::{MzPeakReader, MzPeakWriter};

#[path = "common/range_query.rs"]
mod range_query;

#[test]
fn unequal_arrays_remain_intact_in_point_and_chunk_archives() {
    let input = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.pwiz.1.1.mzML");
    let mut source = mzdata::MZReader::open_path(input).unwrap();
    let profile = source.get_spectrum_by_index(1).unwrap();
    let axis_len = profile.raw_arrays().unwrap().mzs().unwrap().len();

    let numpress = Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 });
    for (tag, encoding, continuity, facet) in [
        (
            "point",
            None,
            SignalContinuity::Profile,
            "spectra_data.parquet",
        ),
        (
            "chunk",
            numpress.clone(),
            SignalContinuity::Profile,
            "spectra_data.parquet",
        ),
        (
            "point",
            None,
            SignalContinuity::Centroid,
            "spectra_peaks.parquet",
        ),
        (
            "chunk",
            numpress,
            SignalContinuity::Centroid,
            "spectra_peaks.parquet",
        ),
    ] {
        let spectra: Vec<_> = [axis_len, axis_len - 2, axis_len + 2]
            .into_iter()
            .enumerate()
            .map(|(i, n)| {
                let mut spectrum = profile.clone();
                spectrum.description.index = i;
                spectrum.description.signal_continuity = continuity;
                let mut array = DataArray::from_name_and_type(
                    &ArrayType::SignalToNoiseArray,
                    BinaryDataArrayType::Float64,
                );
                array.extend_iter((0..n).map(|j| (n - j) as f64)).unwrap();
                spectrum.arrays.as_mut().unwrap().add(array);
                spectrum
            })
            .collect();
        let mut container = std::io::Cursor::new(Vec::new());
        let mut writer = MzPeakWriter::<std::io::Cursor<Vec<u8>>>::builder()
            .chunked_encoding(encoding.clone())
            .peaks_chunked_encoding(encoding)
            .sample_array_types_from_spectra(spectra.iter().take(1).cloned())
            .sample_array_types_for_peaks_from_spectra(spectra.iter().take(1).cloned())
            .build(&mut container, false);
        writer.copy_metadata_from(&source);
        writer.write_all_owned(spectra.into_iter()).unwrap();
        writer.finish().unwrap();
        drop(writer);

        let mut reader = MzPeakReader::from_buf(container.into_inner().into()).unwrap();
        let is_profile = continuity == SignalContinuity::Profile;
        let read_arrays = |reader: &mut MzPeakReader, index| {
            if is_profile {
                reader.get_spectrum_arrays(index)
            } else {
                reader.get_spectrum_peak_arrays_for(index)
            }
            .unwrap()
            .unwrap()
        };
        let index = if is_profile {
            reader.metadata.spectrum_array_indices()
        } else {
            reader.metadata.peak_array_indices().unwrap()
        };
        let key = index.get(&ArrayType::IndexArray).unwrap();
        assert_eq!(key.path, format!("{tag}.spectrum_index"));
        assert_eq!(
            index.iter().filter(|e| e.sorting_rank == Some(1)).count(),
            1
        );
        assert_eq!(key.buffer_format.to_string(), "index");
        assert_eq!(key.data_type, arrow::datatypes::DataType::UInt64);
        assert_eq!(key.array_type, ArrayType::IndexArray);
        assert_eq!(key.sorting_rank, Some(0));
        assert_eq!(
            index.get(&ArrayType::MZArray).unwrap().sorting_rank,
            Some(1)
        );

        let mut counts = Vec::new();
        let mut sizes = Vec::new();
        for batch in reader
            .open_parquet("spectra_metadata.parquet")
            .unwrap()
            .build()
            .unwrap()
        {
            let batch = batch.unwrap();
            let count = batch
                .column_by_name("number_of_auxiliary_arrays")
                .unwrap()
                .as_primitive::<UInt32Type>();
            counts.extend(count.values().iter().copied());
            for arrays in batch
                .column_by_name("auxiliary_arrays")
                .unwrap()
                .as_list::<i64>()
                .iter()
                .flatten()
            {
                let arrays = arrays.as_struct();
                let i = arrays
                    .column_names()
                    .iter()
                    .position(|name| *name == "items")
                    .unwrap();
                assert!(!arrays.fields()[i].is_nullable());
                sizes.extend(
                    arrays
                        .column(i)
                        .as_primitive::<Int64Type>()
                        .values()
                        .iter()
                        .copied(),
                );
            }
        }
        assert_eq!(counts, [0, 1, 1]);
        assert_eq!(sizes, [axis_len as i64 - 2, axis_len as i64 + 2]);

        for (i, n) in [axis_len, axis_len - 2, axis_len + 2]
            .into_iter()
            .enumerate()
        {
            let arrays = read_arrays(&mut reader, i as u64);
            let sn = arrays.get(&ArrayType::SignalToNoiseArray).unwrap();
            assert_eq!(
                sn.to_f64().unwrap().as_ref(),
                (0..n).map(|j| (n - j) as f64).collect::<Vec<_>>()
            );
            if i > 0 {
                let spectrum = reader.get_spectrum(i).unwrap();
                let extra = spectrum
                    .raw_arrays()
                    .unwrap()
                    .get(&ArrayType::SignalToNoiseArray)
                    .unwrap();
                assert_eq!(extra.to_f64().unwrap(), sn.to_f64().unwrap());
            }
        }

        if tag == "chunk" {
            let cols = reader.open_parquet(facet).unwrap().build().unwrap();
            let mut checked = 0;
            for batch in cols {
                let batch = batch.unwrap();
                let rows = batch.column(0).as_struct();
                let keys = rows
                    .column(0)
                    .as_primitive::<arrow::datatypes::UInt64Type>();
                let values = rows
                    .column_by_name("mz_chunk_values")
                    .unwrap()
                    .as_list::<i64>();
                let starts = rows
                    .column_by_name("mz_chunk_start")
                    .unwrap()
                    .as_primitive::<Float64Type>();
                let ends = rows
                    .column_by_name("mz_chunk_end")
                    .unwrap()
                    .as_primitive::<Float64Type>();
                for (i, row) in values.iter().enumerate() {
                    assert_eq!(
                        row.unwrap().len(),
                        0,
                        "Numpress values list must be present and empty"
                    );
                    let arrays = read_arrays(&mut reader, keys.value(i));
                    let mz = arrays.mzs().unwrap();
                    assert!(mz.contains(&starts.value(i)));
                    assert!(mz.contains(&ends.value(i)));
                    checked += 1;
                }
            }
            assert!(checked > 0);
        }
    }
}

#[test]
fn fitted_grid_bounds_keep_decoded_chunk_edges_queryable() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let output =
        std::env::temp_dir().join(format!("mzpeak-draft6-grid-{}.mzpeak", std::process::id()));
    let result = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(root.join("tests/data/mz_lattice_1e4.mzML"))
        .args(["-f", "-q", "-o"])
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut reader = MzPeakReader::new(&output).unwrap();
    let columns = reader
        .open_parquet("spectra_peaks.parquet")
        .unwrap()
        .build()
        .unwrap();
    let mut checked = 0;
    for batch in columns {
        let batch = batch.unwrap();
        let rows = batch.column(0).as_struct();
        let grid = rows.column_by_name("mz_grid").unwrap().as_struct();
        let values = rows
            .column_by_name("mz_chunk_values")
            .unwrap()
            .as_list::<i64>();
        for i in 0..rows.len() {
            if grid.is_valid(i) {
                assert_eq!(values.value(i).len(), 0);
                assert!(
                    values.is_valid(i),
                    "grid values list must be present and empty"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 0);

    let edge = 238.15599997436144;
    let window = (edge - 1e-10, edge + 1e-10);
    let mut expected = Vec::new();
    for i in 0..reader.len() as u64 {
        if let Some(arrays) = reader.get_spectrum_peak_arrays_for(i).unwrap() {
            range_query::expected(i, &arrays, Some(window), &mut expected);
        }
    }
    assert!(!expected.is_empty());
    let (batches, _) = reader
        .query_peaks(
            SimpleInterval::new(-1.0, 1e9),
            Some(SimpleInterval::new(window.0, window.1)),
            None,
            None,
        )
        .unwrap();
    assert_eq!(range_query::rows(batches), expected);
    std::fs::remove_file(output).unwrap();
}

#[test]
fn numpress_boundary_rounding_preserves_chunk_order() {
    use mzdata::spectrum::BinaryArrayMap;
    use mzpeak_prototyping::BufferContext;
    use mzpeak_prototyping::chunk_series::ArrowArrayChunk;

    let start = 100.0009765625_f64;
    let boundary = start + 50.0;
    let following = boundary.next_up();
    let mut axis = DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
    axis.extend(&[
        start,
        start + 4.0,
        boundary,
        boundary,
        following,
        following + 1.0,
    ])
    .unwrap();
    let mut arrays = BinaryArrayMap::new();
    arrays.add(axis);
    let (chunks, _, points) = ArrowArrayChunk::from_arrays(
        0,
        None,
        BufferContext::Spectrum.main_axis(),
        &arrays,
        &ChunkingStrategy::NumpressLinear { chunk_size: 50.0 },
        &Default::default(),
        false,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!((chunks.len(), points), (2, 6));
    assert_eq!(chunks[0].chunk_end, boundary);
    assert_eq!(chunks[1].chunk_start, following);
}
