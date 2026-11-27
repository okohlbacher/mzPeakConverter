use std::{
    io::{Cursor, Read, Write},
    path::Path,
    process::Command,
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayRef, AsArray, Float64Builder, LargeListBuilder, RecordBatch, StructArray},
    datatypes::{DataType, Float64Type},
};
use mzdata::{
    mzpeaks::coordinate::SimpleInterval,
    prelude::*,
    spectrum::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray},
};
use mzpeak_prototyping::{
    MzPeakReader, MzPeakWriter,
    chunk_series::ChunkingStrategy,
    grid::{GridModelLike, SquareRootLinearGrid},
};
use parquet::{
    arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
    file::properties::{EnabledStatistics, WriterProperties},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha512};

const FACET: &str = "spectra_data.parquet";

fn change_grid(bytes: &[u8], omit_scale: bool) -> Vec<u8> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::copy_from_slice(bytes)).unwrap();
    let props = WriterProperties::builder()
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_key_value_metadata(
            builder
                .metadata()
                .file_metadata()
                .key_value_metadata()
                .cloned(),
        )
        .build();
    let mut writer =
        ArrowWriter::try_new(Vec::new(), builder.schema().clone(), Some(props)).unwrap();
    for batch in builder.build().unwrap() {
        let batch = batch.unwrap();
        let chunk = batch.column(0).as_struct();
        let grid = chunk.column_by_name("mz_grid").unwrap().as_struct();
        let parameters = grid.column_by_name("parameters").unwrap();
        let DataType::LargeList(item) = parameters.data_type() else {
            panic!("wrong grid list width")
        };
        let mut out = LargeListBuilder::new(Float64Builder::new()).with_field(item.clone());
        for p in parameters.as_list::<i64>().iter() {
            if let Some(p) = p {
                let v = p.as_primitive::<Float64Type>();
                assert_eq!(v.value(2), 0.0005);
                let count = if omit_scale { 2 } else { 3 };
                out.values().append_slice(&v.values()[..count]);
                out.append(true);
            } else {
                out.append(false);
            }
        }
        let replace = |source: &StructArray, column: &str, value: ArrayRef| {
            let columns = source
                .fields()
                .iter()
                .zip(source.columns())
                .map(|(field, old)| {
                    if field.name() == column {
                        value.clone()
                    } else {
                        old.clone()
                    }
                })
                .collect();
            StructArray::new(source.fields().clone(), columns, source.nulls().cloned())
        };
        let grid = replace(grid, "parameters", Arc::new(out.finish()));
        let mut chunk = replace(chunk, "mz_grid", Arc::new(grid));
        if !omit_scale {
            // A foreign writer bounded the chunk using original coordinates, then fitted the grid.
            for (field, factor) in [("mz_chunk_start", 1.000001), ("mz_chunk_end", 0.999999)] {
                let bounds = chunk.column_by_name(field).unwrap().as_primitive::<Float64Type>();
                let stored: arrow::array::Float64Array = bounds.unary(|value| (value * factor) as f32 as f64);
                chunk = replace(&chunk, field, Arc::new(stored));
            }
        }
        let batch = RecordBatch::try_new(batch.schema(), vec![Arc::new(chunk)]).unwrap();
        writer.write(&batch).unwrap();
    }
    writer.into_inner().unwrap()
}

fn rewrite(source: &[u8], missing_scale: &[u8], valid_producer: bool, path: &Path) {
    let mut source = zip::ZipArchive::new(Cursor::new(source)).unwrap();
    let mut output = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for i in 0..source.len() {
        let mut entry = source.by_index(i).unwrap();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        if entry.name() == FACET {
            data = missing_scale.to_vec();
        } else if entry.name() == "mzpeak_index.json" {
            let mut index: Value = serde_json::from_slice(&data).unwrap();
            let facet = index["files"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|f| f["name"] == FACET)
                .unwrap();
            facet["checksum"] = json!(format!("{:x}", Sha512::digest(missing_scale)));
            let metadata = &mut index["metadata"];
            metadata["run"]["default_data_processing_id"] = json!("original");
            metadata["data_processing_method_list"] = json!([{
                "id": "original", "methods": [{"order": 0,
                    "software_reference": if valid_producer { "mzpeak-convert" } else { "other" },
                    "parameters": [{"accession": "MS:1000530", "name": "file format conversion"}]
                }]
            }]);
            metadata["software_list"] = json!([
                {"id":"mzpeak-convert", "version":"0.17.2", "parameters":[{"accession":"MS:1000799","value":"mzpeak-convert"}]},
                {"id":"other", "version":"0.17.2", "parameters":[]},
            ]);
            data = serde_json::to_vec(&index).unwrap();
        }
        output
            .start_file(
                entry.name(),
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        output.write_all(&data).unwrap();
    }
    output.finish().unwrap();
}

#[test]
fn historical_square_root_grid_is_recovered_in_full_and_range_reads() {
    let mut source = mzdata::MZReader::open_path(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.pwiz.1.1.mzML"),
    )
    .unwrap();
    let mut spectrum = source.get_spectrum_by_index(1).unwrap();
    spectrum.description.index = 0;
    let model = SquareRootLinearGrid::new(0.2, 0.01, 0.0005);
    let values: Vec<_> = [0, 4, 12]
        .into_iter()
        .map(|i| model.from_index(i))
        .collect();
    let mut arrays = BinaryArrayMap::new();
    let mut mz = DataArray::from_name_and_type(&ArrayType::MZArray, BinaryDataArrayType::Float64);
    mz.extend(&values).unwrap();
    arrays.add(mz);
    let mut intensity =
        DataArray::from_name_and_type(&ArrayType::IntensityArray, BinaryDataArrayType::Float32);
    intensity.extend(&[3.0_f32, 6.0, 9.0]).unwrap();
    arrays.add(intensity);
    spectrum.arrays = Some(arrays);
    let mut out = Cursor::new(Vec::new());
    let mut writer = MzPeakWriter::<Cursor<Vec<u8>>>::builder()
        .chunked_encoding(Some(ChunkingStrategy::Grid {
            chunk_size: 1000.0,
            grid: Some(model.into()),
        }))
        .sample_array_types_from_spectra(std::iter::once(spectrum.clone()))
        .build(&mut out, false);
    writer.copy_metadata_from(&source);
    writer.write_owned(spectrum).unwrap();
    writer.finish().unwrap();
    drop(writer);
    let original = out.into_inner();
    let changed = {
        let mut zip = zip::ZipArchive::new(Cursor::new(&original)).unwrap();
        let mut bytes = Vec::new();
        zip.by_name(FACET).unwrap().read_to_end(&mut bytes).unwrap();
        bytes
    };

    let dir = std::env::temp_dir().join(format!("mzpc-legacy-grid-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let recovered = dir.join("recovered.mzpeak");
    let unsupported = dir.join("unsupported.mzpeak");
    let missing = change_grid(&changed, true);
    rewrite(&original, &missing, true, &recovered);
    rewrite(&original, &missing, false, &unsupported);
    let rounded = dir.join("foreign-rounded-bounds.mzpeak");
    rewrite(&original, &change_grid(&changed, false), false, &rounded);
    let mut foreign = MzPeakReader::new(rounded).unwrap();
    assert_eq!(foreign.get_spectrum_arrays(0).unwrap().unwrap().mzs().unwrap().as_ref(), values);
    // Both decoded endpoints fall just outside the stored bounds. Page selection must retain them.
    for endpoint in [values[0], values[2]] {
        let (batches, _) = foreign.extract_signal(
            0.0..1.0e9, Some(SimpleInterval::new(endpoint - 1e-10, endpoint + 1e-10)), None, None,
        ).unwrap();
        let found: Vec<f64> = batches.flat_map(|batch| {
            batch.unwrap().column(0).as_struct().column_by_name("mz").unwrap()
                .as_primitive::<Float64Type>().values().to_vec()
        }).collect();
        assert_eq!(found, [endpoint]);
    }
    let mut reader = MzPeakReader::new(recovered).unwrap();
    assert_eq!(
        reader
            .get_spectrum_arrays(0)
            .unwrap()
            .unwrap()
            .mzs()
            .unwrap()
            .as_ref(),
        &values
    );
    let target = values[1];
    let (rows, _) = reader
        .extract_signal(
            0.0..1.0e9,
            Some(SimpleInterval::new(target - 1e-10, target + 1e-10)),
            None,
            None,
        )
        .unwrap();
    let observed: Vec<_> = rows
        .flat_map(|row| {
            row.unwrap()
                .column(0)
                .as_struct()
                .column_by_name("mz")
                .unwrap()
                .as_primitive::<Float64Type>()
                .values()
                .to_vec()
        })
        .collect();
    assert_eq!(observed, [target]);
    let mut reader = MzPeakReader::new(&unsupported).unwrap();
    assert!(
        reader
            .try_get_spectrum(0)
            .unwrap_err()
            .to_string()
            .contains("disagrees")
    );
    let (rows, _) = reader
        .extract_signal(
            0.0..1.0e9,
            Some(SimpleInterval::new(target - 1e-10, target + 1e-10)),
            None,
            None,
        )
        .unwrap();
    assert!(rows.into_iter().any(|row| row.is_err()));
    let output = dir.join("must-not-exist.mzML");
    let invocation = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(&unsupported)
        .args(["--to", "mzml", "--force", "-o"])
        .arg(&output)
        .output()
        .unwrap();
    assert!(!invocation.status.success());
    assert!(!output.exists());
    assert!(String::from_utf8_lossy(&invocation.stderr).contains("disagrees"));
    std::fs::remove_dir_all(dir).unwrap();
}
