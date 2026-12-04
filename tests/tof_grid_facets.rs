//! M6 — a TOF-grid archive files each spectrum by the representation its SOURCE declares, and the
//! integer axis is declared on both facets:
//!
//! * a PROFILE spectrum on the lattice → `spectra_data`, one `MS:1003826` grid row (`mz_grid`),
//!   `spectrum_representation = MS:1000128`, `number_of_data_points` set;
//! * a CENTROID spectrum on the lattice → `spectra_peaks`, one `MS:1003826` grid row,
//!   `MS:1000127`, `number_of_peaks` set;
//! * a CENTROID spectrum off the lattice → `spectra_peaks`, one raw `MS:1000576` row (exact f64 m/z:
//!   `mz_chunk_start` + the remaining values).
//!
//! Until 0.10.0 every gridded spectrum was forced to Centroid to reach the one facet that knew the
//! axis, and every off-grid one to Profile — the representation was a routing knob. The mzML export
//! of the archive must hand back m/z + intensity only (the raw axis leaked as a third, nameless
//! `MS:1000786` array), with intensities identical and m/z within the declared 5 ppm bound.
//!
//! Self-contained: the input mzML is synthesized with mzdata's writer, so no corpus is needed. The
//! sqrt-space step is forced with `MZPC_TOF_GRID_C1` (the fitter's inference wants real detector
//! spacing statistics; the forced path still gates every point at the ppm bound).

use std::fs::File;
use std::path::Path;
use std::process::Command;

use arrow::array::{Array, AsArray};
use arrow::datatypes::UInt64Type;
use mzdata::io::mzml::MzMLWriter;
use mzdata::mzpeaks::{CentroidPeak, DeconvolutedPeak};
use mzdata::prelude::*;
use mzdata::spectrum::bindata::{ArrayType, BinaryDataArrayType, DataArray};
use mzdata::spectrum::{BinaryArrayMap, MultiLayerSpectrum, SignalContinuity, SpectrumDescription};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

#[path = "common/range_query.rs"]
mod range_query;

const C0: f64 = 10.0;
// Coarse enough that the half-step quantization at m/z ~137 exceeds the 5 ppm bound, so the
// off-lattice spectra really are off the lattice (at a fine step any m/z snaps within tolerance).
const C1: f64 = 1.0e-4;
const N_PROFILE: usize = 6;
/// Index of the on-lattice centroid spectrum; the three after it are off-lattice centroids.
const CENTROID_ON: usize = N_PROFILE;
const N_TOTAL: usize = N_PROFILE + 4;

fn mz_of(k: i64) -> f64 {
    let r = C0 + C1 * k as f64;
    r * r
}

/// The synthetic run: (m/z, intensity, continuity) per spectrum, in index order.
fn synthetic() -> Vec<(Vec<f64>, Vec<f32>, SignalContinuity)> {
    let mut out = Vec::new();
    for s in 0..N_PROFILE {
        // 200 lattice points per profile spectrum, a different window each (k ≈ 4e4…4.8e4, m/z
        // ~196–225), no zero runs so the writer's zero-run compaction cannot change the point count.
        let mz: Vec<f64> = (0..200).map(|i| mz_of(40_000 + 1_200 * s as i64 + 5 * i)).collect();
        let it: Vec<f32> = (0..200).map(|i| 1.0 + ((i * 7 + s) % 13) as f32).collect();
        out.push((mz, it, SignalContinuity::Profile));
    }
    let mz: Vec<f64> = (0..50).map(|i| mz_of(42_000 + 11 * i)).collect();
    out.push((mz, vec![3.0; 50], SignalContinuity::Centroid));
    for s in 0..3 {
        let mz: Vec<f64> = (0..30).map(|i| 137.0 + 0.131 * i as f64 + 0.017 * (i as f64 + s as f64).sin()).collect();
        out.push((mz, vec![2.0 + s as f32; 30], SignalContinuity::Centroid));
    }
    assert_eq!(out.len(), N_TOTAL);
    out
}

fn write_mzml(path: &Path) {
    let mut w = MzMLWriter::new(File::create(path).unwrap());
    w.set_spectrum_count(N_TOTAL as u64);
    for (i, (mz, it, cont)) in synthetic().into_iter().enumerate() {
        let mut arrays = BinaryArrayMap::new();
        let mut a = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
        a.update_buffer(&mz).unwrap();
        arrays.add(a);
        let mut b = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
        b.update_buffer(&it).unwrap();
        arrays.add(b);
        let mut d = SpectrumDescription::default();
        d.index = i;
        d.id = format!("scan={}", i + 1);
        d.ms_level = if cont == SignalContinuity::Profile { 1 } else { 2 };
        d.signal_continuity = cont;
        // A stated start time: a spectrum without a scan states none, and a time-range query (the
        // whole run below) holds no spectrum without a time.
        d.acquisition.scans.push(mzdata::spectrum::ScanEvent { start_time: 0.1 * (i + 1) as f64, ..Default::default() });
        let spec: MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak> = MultiLayerSpectrum::new(d, Some(arrays), None, None);
        w.write(&spec).unwrap();
    }
    w.close().unwrap();
}

fn run(args: &[&Path], env: &[(&str, &str)]) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"));
    c.args(args).arg("--force");
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().expect("failed to run mzpeak-convert");
    assert!(out.status.success(), "mzpeak-convert {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
}

fn member(archive: &Path, name: &str, dir: &Path) -> Vec<arrow::record_batch::RecordBatch> {
    let mut z = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let Ok(mut e) = z.by_name(name) else { return Vec::new() };
    let p = dir.join(name);
    std::io::copy(&mut e, &mut File::create(&p).unwrap()).unwrap();
    ParquetRecordBatchReaderBuilder::try_new(File::open(&p).unwrap())
        .unwrap()
        .with_batch_size(1 << 16)
        .build()
        .unwrap()
        .map(|b| b.unwrap())
        .collect()
}

/// Per spectrum index: (chunk rows, points stored as grid indices, points stored raw) in a facet.
/// Since the chunk-grid layout a gridded spectrum is ONE `MS:1003826` row whose `mz_grid.indices`
/// holds every point; an off-grid spectrum is ONE raw `MS:1000576` row whose `mz_chunk_values`
/// holds every exact f64 m/z.
fn facet_rows(archive: &Path, name: &str, dir: &Path) -> std::collections::BTreeMap<u64, (usize, usize, usize)> {
    let mut m = std::collections::BTreeMap::new();
    for b in member(archive, name, dir) {
        let st = b
            .columns()
            .iter()
            .filter_map(|c| c.as_struct_opt())
            .find(|st| st.column_by_name("spectrum_index").is_some())
            .expect("a struct column with spectrum_index");
        let idx = st.column_by_name("spectrum_index").unwrap().as_primitive::<UInt64Type>();
        let enc = st.column_by_name("chunk_encoding").expect("a chunk facet").as_string::<i32>();
        let grid = st.column_by_name("mz_grid").expect("both facets declare mz_grid").as_struct();
        let indices = grid.column_by_name("indices").unwrap().as_list::<i64>();
        let values = st.column_by_name("mz_chunk_values").unwrap().as_list::<i64>();
        for i in 0..st.len() {
            let e = m.entry(idx.value(i)).or_insert((0, 0, 0));
            e.0 += 1;
            match enc.value(i) {
                "MS:1003826" => e.1 += indices.value(i).len(),
                "MS:1000576" => e.2 += values.value(i).len(),
                other => panic!("spectrum {}: unexpected chunk encoding {other}", idx.value(i)),
            }
        }
    }
    m
}

#[test]
fn facet_follows_the_declared_representation_and_the_export_is_clean() {
    let dir = std::env::temp_dir().join(format!("mzpc-tofgrid-facets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("synthetic.mzML");
    let archive = dir.join("synthetic.mzpeak");
    let exported = dir.join("exported.mzML");
    write_mzml(&src);
    run(&[&src, Path::new("-o"), &archive, Path::new("--tof-grid"), Path::new("on")], &[("MZPC_TOF_GRID_C1", "1e-4")]);

    // --- metadata: the representation is the source's, and the count column follows it ---
    let mut rep: Vec<Option<String>> = vec![None; N_TOTAL];
    let mut n_pts: Vec<Option<u64>> = vec![None; N_TOTAL];
    let mut n_pks: Vec<Option<u64>> = vec![None; N_TOTAL];
    for b in member(&archive, "spectra_metadata.parquet", &dir) {
        let index = b.column_by_name("index").unwrap().as_primitive::<UInt64Type>();
        let r = b.column_by_name("spectrum_representation").unwrap();
        let r = r.as_string_opt::<i32>().map(|a| a.iter().map(|v| v.map(str::to_string)).collect::<Vec<_>>())
            .or_else(|| r.as_string_opt::<i64>().map(|a| a.iter().map(|v| v.map(str::to_string)).collect()))
            .expect("spectrum_representation is a string column");
        let pts = b.column_by_name("number_of_data_points").unwrap().as_primitive::<UInt64Type>();
        let pks = b.column_by_name("number_of_peaks").unwrap().as_primitive::<UInt64Type>();
        for i in 0..b.num_rows() {
            let ix = index.value(i) as usize;
            rep[ix] = r[i].clone();
            n_pts[ix] = (!pts.is_null(i)).then(|| pts.value(i));
            n_pks[ix] = (!pks.is_null(i)).then(|| pks.value(i));
        }
    }
    for ix in 0..N_PROFILE {
        assert_eq!(rep[ix].as_deref(), Some("MS:1000128"), "spectrum {ix}: a gridded PROFILE spectrum stays profile");
        assert_eq!(n_pts[ix], Some(200), "spectrum {ix}: number_of_data_points describes the source");
        assert_eq!(n_pks[ix], None, "spectrum {ix}: no number_of_peaks on a profile row");
    }
    for ix in N_PROFILE..N_TOTAL {
        assert_eq!(rep[ix].as_deref(), Some("MS:1000127"), "spectrum {ix}: a centroid spectrum stays centroid, gridded or not");
        assert_eq!(n_pks[ix], Some(if ix == CENTROID_ON { 50 } else { 30 }), "spectrum {ix}: number_of_peaks");
        assert_eq!(n_pts[ix], None, "spectrum {ix}: no number_of_data_points on a centroid row");
    }

    // --- facets: profile → spectra_data with the axis; centroid → spectra_peaks, axis or f64 ---
    let data = facet_rows(&archive, "spectra_data.parquet", &dir);
    let peaks = facet_rows(&archive, "spectra_peaks.parquet", &dir);
    assert_eq!(data.keys().copied().collect::<Vec<_>>(), (0..N_PROFILE as u64).collect::<Vec<_>>(), "spectra_data holds exactly the profile spectra");
    for (ix, (rows, tof, mz)) in &data {
        assert_eq!((*rows, *tof, *mz), (1, 200, 0), "spectrum {ix}: a gridded profile spectrum is one grid row of 200 indices");
    }
    assert_eq!(peaks.keys().copied().collect::<Vec<_>>(), (N_PROFILE as u64..N_TOTAL as u64).collect::<Vec<_>>(), "spectra_peaks holds exactly the centroid spectra");
    assert_eq!(peaks[&(CENTROID_ON as u64)], (1, 50, 0), "the on-lattice centroid spectrum is one grid row of 50 indices in the peaks facet");
    for ix in CENTROID_ON as u64 + 1..N_TOTAL as u64 {
        // A raw (`MS:1000576`) row keeps the chunk's first m/z in `mz_chunk_start` and the other 29 in
        // `mz_chunk_values` — the start point is excluded from the values list, as for delta chunks.
        assert_eq!(peaks[&ix], (1, 0, 29), "spectrum {ix}: an off-lattice centroid is one raw row (30 exact f64 m/z: start + 29 values) in the peaks facet");
    }

    // --- export: two arrays per spectrum, no leaked axis, values within the declared bound ---
    run(&[&archive, Path::new("-o"), &exported], &[]);
    let xml = std::fs::read_to_string(&exported).unwrap();
    assert!(!xml.contains("MS:1000786"), "the raw grid axis must not be exported as a non-standard array");
    // Spectra only: the writer's own TIC / base-peak chromatograms follow in the chromatogramList.
    let spectra_xml = xml.split("<chromatogramList").next().unwrap();
    assert_eq!(spectra_xml.matches("binaryDataArrayList count=\"3\"").count(), 0);
    assert_eq!(spectra_xml.matches("binaryDataArrayList count=\"2\"").count(), N_TOTAL, "one m/z + one intensity array per spectrum");
    let mut reader = mzdata::MZReader::open_path(&exported).unwrap();
    let truth = synthetic();
    let mut seen = 0;
    for spec in reader.iter() {
        let ix = spec.description().index;
        let (mz, it, cont) = &truth[ix];
        assert_eq!(spec.signal_continuity(), *cont, "spectrum {ix}: representation survives the round trip");
        let arrays = spec.arrays.as_ref().unwrap();
        let got_mz = arrays.mzs().unwrap();
        let got_it = arrays.intensities().unwrap();
        assert_eq!(got_it.as_ref(), it.as_slice(), "spectrum {ix}: intensities are stored verbatim");
        assert_eq!(got_mz.len(), mz.len(), "spectrum {ix}: point count");
        let gridded = ix < N_PROFILE || ix == CENTROID_ON;
        for (a, b) in got_mz.iter().zip(mz) {
            let ppm = (a - b).abs() / b * 1e6;
            if gridded {
                assert!(ppm <= 5.0, "spectrum {ix}: reconstructed m/z {a} vs {b} is {ppm:.3} ppm off (bound 5)");
            } else {
                assert_eq!(a, b, "spectrum {ix}: an off-lattice spectrum keeps exact f64 m/z");
            }
        }
        seen += 1;
    }
    assert_eq!(seen, N_TOTAL);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two things a grid archive got wrong through 0.17.0-rc.1, on the run above (six gridded profile
/// spectra, one gridded and three off-lattice centroid spectra).
///
/// * `fidelity.mz_error` stated only the 5 ppm a fit is ACCEPTED within. It now also states the
///   largest error the accepted grid left, measured over every gridded point while the archive
///   was written (`observed_max_rel_error_ppm`, `observed_max_abs_error`): what decoding the
///   archive against the source measures, here four orders of magnitude inside the tolerance.
/// * The off-lattice m/z of a grid facet (`mz_chunk_values` of its raw `MS:1000576` rows: whole
///   spectra of exact 64-bit values, nearly all distinct) were left to Parquet's global
///   dictionary, which held every value over again in each row group. They are written
///   byte-stream-split without it, like the chunk bounds. A chunk facet WITHOUT a grid column
///   keeps the dictionary on that column: its values are delta differences, another default.
#[test]
fn a_grid_archive_states_the_error_its_grid_left_and_keeps_off_lattice_mz_out_of_the_dictionary() {
    use parquet::basic::Encoding;
    use parquet::file::reader::{FileReader, SerializedFileReader};
    let dir = std::env::temp_dir().join(format!("mzpc-tofgrid-observed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("synthetic.mzML");
    let archive = dir.join("synthetic.mzpeak");
    write_mzml(&src);
    run(&[&src, Path::new("-o"), &archive, Path::new("--tof-grid"), Path::new("on")], &[("MZPC_TOF_GRID_C1", "1e-4")]);

    // --- the error the grid left, against the same figure measured by decoding the archive ---
    let index: serde_json::Value = {
        let mut z = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        serde_json::from_reader(z.by_name("mzpeak_index.json").unwrap()).unwrap()
    };
    let errors = index["metadata"]["fidelity"]["mz_error"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let e = &errors[0];
    assert_eq!((&e["encoding"], &e["basis"], e["max_rel_error_ppm"].as_f64()), (&"tof-grid:5ppm".into(), &"tolerance".into(), Some(5.0)), "{e}");
    let (observed_abs, observed_ppm) = (
        e["observed_max_abs_error"].as_f64().unwrap_or_else(|| panic!("no observed_max_abs_error in {e}")),
        e["observed_max_rel_error_ppm"].as_f64().unwrap_or_else(|| panic!("no observed_max_rel_error_ppm in {e}")),
    );
    let truth = synthetic();
    let mut reader = mzpeak_prototyping::MzPeakReader::new(&archive).unwrap();
    let (mut measured_abs, mut measured_ppm) = (0.0f64, 0.0f64);
    for (ix, (mz, _, continuity)) in truth.iter().enumerate() {
        if !(ix < N_PROFILE || ix == CENTROID_ON) {
            continue;
        }
        let arrays = if *continuity == SignalContinuity::Profile {
            reader.get_spectrum_arrays(ix as u64).unwrap().expect("signal arrays")
        } else {
            reader.get_spectrum_peak_arrays_for(ix as u64).unwrap().expect("peak arrays")
        };
        let decoded = arrays.mzs().unwrap();
        assert_eq!(decoded.len(), mz.len(), "spectrum {ix}");
        for (stored, source) in decoded.iter().zip(mz) {
            measured_abs = measured_abs.max((stored - source).abs());
            measured_ppm = measured_ppm.max((stored - source).abs() / source * 1e6);
        }
    }
    assert!(measured_ppm > 0.0, "the grid gave every m/z back exactly: nothing to measure");
    // Recorded rounded up to six digits: at least what decoding measures, and no more than that.
    assert!(observed_ppm >= measured_ppm && observed_ppm <= measured_ppm * 1.001, "recorded {observed_ppm:e} ppm, decoding measures {measured_ppm:e}");
    assert!(observed_abs >= measured_abs && observed_abs <= measured_abs * 1.001, "recorded {observed_abs:e}, decoding measures {measured_abs:e}");
    assert!(observed_ppm < 5.0 / 1000.0 && observed_abs < e["max_abs_error"].as_f64().unwrap() / 1000.0, "{e}");

    // --- the encodings of the m/z values column, per facet of an archive ---
    let values_column = |archive: &Path, name: &str| -> (bool, Vec<Encoding>, i64) {
        let mut z = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
        let p = dir.join(format!("footer-{name}"));
        std::io::copy(&mut z.by_name(name).unwrap(), &mut File::create(&p).unwrap()).unwrap();
        let md = SerializedFileReader::new(File::open(&p).unwrap()).unwrap().metadata().clone();
        let (mut dictionary, mut encodings, mut values) = (false, Vec::new(), 0);
        for rg in md.row_groups() {
            let col = rg.columns().iter().find(|c| c.column_path().string() == "chunk.mz_chunk_values.list.item").unwrap_or_else(|| panic!("{name}: no m/z values column"));
            dictionary |= col.dictionary_page_offset().is_some();
            encodings.extend(col.encodings());
            values += col.num_values();
        }
        (dictionary, encodings, values)
    };
    // The peaks facet: one grid row and three raw rows of 29 values each (+ the nulls of the grid row).
    let (dictionary, encodings, values) = values_column(&archive, "spectra_peaks.parquet");
    assert!(values >= 3 * 29, "{values} values");
    assert!(!dictionary && encodings.contains(&Encoding::BYTE_STREAM_SPLIT), "off-lattice m/z of a grid facet: dictionary {dictionary}, {encodings:?}");
    assert!(!encodings.iter().any(|e| matches!(e, Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY)), "{encodings:?}");
    // The data facet holds grid rows only: the same rule, on a column of nulls.
    let (dictionary, _, _) = values_column(&archive, "spectra_data.parquet");
    assert!(!dictionary);
    // The values are the source's, bit for bit (the first test reads them through the export).
    for ix in CENTROID_ON + 1..N_TOTAL {
        let arrays = reader.get_spectrum_peak_arrays_for(ix as u64).unwrap().expect("peak arrays");
        assert_eq!(arrays.mzs().unwrap().iter().map(|x| x.to_bits()).collect::<Vec<_>>(), truth[ix].0.iter().map(|x| x.to_bits()).collect::<Vec<_>>(), "spectrum {ix}");
    }

    // The same file without a grid, delta-encoded: no grid column; the peaks facet's delta m/z is
    // byte-stream split too (since 0.19.x: centroid deltas overflow a dictionary).
    let plain = dir.join("plain.mzpeak");
    run(&[&src, Path::new("-o"), &plain, Path::new("--no-numpress")], &[]);
    let (dictionary, encodings, _) = values_column(&plain, "spectra_peaks.parquet");
    assert!(!dictionary && encodings.contains(&Encoding::BYTE_STREAM_SPLIT), "a delta peaks facet's values column: dictionary {dictionary}, {encodings:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `intensity_values_rounded` of a `--tof-grid` archive is the number of stored intensities that
/// differ from the source's, per facet. A grid row carries float32 intensities and an off-lattice
/// spectrum keeps its source arrays, which the writer casts into the facet's column; neither
/// goes through mzdata's peak set. The first version of the count took the route of the spectrum
/// READ (a centroid spectrum: stored from its peak set, rounded) and then added the grid row's
/// narrowing on top, so a gridded centroid spectrum was counted twice: 441,372 rounded
/// intensities stated for a facet of 264,726 points.
#[test]
fn a_grid_archive_counts_each_rounded_intensity_once() {
    let dir = std::env::temp_dir().join(format!("mzpc-tofgrid-rounding-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // 64-bit intensities: three per spectrum that a float32 holds, the rest that none does.
    let intensity = |n: usize, s: usize| -> Vec<f64> { (0..n).map(|i| if i < 3 { 2.0 + i as f64 } else { 1000.0 + 0.1234567 * (i + 7 * s) as f64 }).collect() };
    let mut spectra: Vec<(Vec<f64>, Vec<f64>, SignalContinuity)> = Vec::new();
    for s in 0..3 {
        spectra.push(((0..200).map(|i| mz_of(40_000 + 1_200 * s as i64 + 5 * i)).collect(), intensity(200, s), SignalContinuity::Profile));
    }
    for s in 0..4 {
        spectra.push(((0..50).map(|i| mz_of(42_000 + 11 * i + s as i64)).collect(), intensity(50, s), SignalContinuity::Centroid));
    }
    for s in 0..2 {
        let mz = (0..30).map(|i| 137.0 + 0.131 * i as f64 + 0.017 * (i as f64 + s as f64).sin()).collect();
        spectra.push((mz, intensity(30, s), SignalContinuity::Centroid));
    }
    let src = dir.join("wide.mzML");
    let mut w = MzMLWriter::new(File::create(&src).unwrap());
    w.set_spectrum_count(spectra.len() as u64);
    for (i, (mz, it, continuity)) in spectra.iter().enumerate() {
        let mut arrays = BinaryArrayMap::new();
        for (kind, values) in [(ArrayType::MZArray, mz), (ArrayType::IntensityArray, it)] {
            let mut a = DataArray::wrap(&kind, BinaryDataArrayType::Float64, Vec::new());
            a.update_buffer(values).unwrap();
            arrays.add(a);
        }
        let d = SpectrumDescription { index: i, id: format!("scan={}", i + 1), ms_level: 1, signal_continuity: *continuity, ..Default::default() };
        let spec: MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak> = MultiLayerSpectrum::new(d, Some(arrays), None, None);
        w.write(&spec).unwrap();
    }
    w.close().unwrap();
    let archive = dir.join("wide.mzpeak");
    run(&[&src, Path::new("-o"), &archive, Path::new("--tof-grid"), Path::new("on")], &[("MZPC_TOF_GRID_C1", "1e-4")]);

    // Both kinds of row are there: four gridded centroid spectra, two kept as 64-bit m/z.
    let peaks = facet_rows(&archive, "spectra_peaks.parquet", &dir);
    assert_eq!(peaks.values().filter(|(_, grid, _)| *grid > 0).count(), 4, "{peaks:?}");
    assert_eq!(peaks.values().filter(|(_, _, raw)| *raw > 0).count(), 2, "{peaks:?}");

    let index: serde_json::Value = {
        let mut z = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        serde_json::from_reader(z.by_name("mzpeak_index.json").unwrap()).unwrap()
    };
    let fidelity = &index["metadata"]["fidelity"];

    // What the archive hands back against what the file holds, per facet (`spectra_data`,
    // `spectra_peaks`), and what should have changed: a grid row's intensities are float32
    // whatever the column, an off-lattice spectrum's are cast into the column, which is exact
    // unless the column is a float32.
    let mut reader = mzpeak_prototyping::MzPeakReader::new(&archive).unwrap();
    let (mut changed, mut points, mut expected) = ([0u64; 2], [0u64; 2], [0u64; 2]);
    for (ix, (_, it, continuity)) in spectra.iter().enumerate() {
        let (facet, key, arrays) = if *continuity == SignalContinuity::Profile {
            (0, "spectra_data", reader.get_spectrum_arrays(ix as u64).unwrap().expect("signal arrays"))
        } else {
            (1, "spectra_peaks", reader.get_spectrum_peak_arrays_for(ix as u64).unwrap().expect("peak arrays"))
        };
        let stored = arrays.get(&ArrayType::IntensityArray).expect("intensities").to_f64().unwrap().to_vec();
        assert_eq!(stored.len(), it.len(), "spectrum {ix}");
        changed[facet] += stored.iter().zip(it).filter(|(a, b)| a != b).count() as u64;
        points[facet] += it.len() as u64;
        let not_f32 = it.iter().filter(|x| f64::from(**x as f32) != **x).count() as u64;
        assert_eq!(not_f32, it.len() as u64 - 3, "the premise: all but three intensities of a spectrum are no float32 values");
        let gridded = ix < 7;
        if gridded || fidelity[key]["stored_types"]["intensity"] == "float32" {
            expected[facet] += not_f32;
        }
    }
    assert_eq!(changed, expected, "stored types: {} and {}", fidelity["spectra_data"]["stored_types"], fidelity["spectra_peaks"]["stored_types"]);
    assert!(changed[0] == 3 * 197 && changed[1] >= 4 * 47, "{changed:?}");

    for (facet, key) in ["spectra_data", "spectra_peaks"].iter().enumerate() {
        assert_eq!(fidelity[key]["intensity_values_rounded"].as_u64(), Some(changed[facet]), "{key}: {}", fidelity[key]);
        assert_eq!(fidelity[key]["stored_points"].as_u64(), Some(points[facet]), "{key}");
        assert!(fidelity[key].get("intensity_values_narrowed").is_none(), "{key}: {}", fidelity[key]);
    }
    let declared: Vec<&str> = index["metadata"]["transformations"].as_array().unwrap().iter().filter_map(|t| t.as_str()).collect();
    assert!(declared.contains(&"intensity-f32-rounding") && !declared.contains(&"intensity-type-narrowing"), "{declared:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An m/z range query over a grid facet hands back exactly the points of a full read filtered in
/// memory. Until 0.12.5 it handed back NOTHING for every gridded spectrum: the facet's `mz` column is
/// NULL on those rows, the m/z predicate pushed into Parquet dropped every NULL, and `tof_index` was
/// never projected — only the off-lattice spectra (real `mz`) survived. Both facets, both row kinds.
#[test]
fn an_mz_window_over_a_grid_facet_returns_what_a_full_read_filtered_in_memory_does() {
    let dir = std::env::temp_dir().join(format!("mzpc-tofgrid-range-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("synthetic.mzML");
    let archive = dir.join("synthetic.mzpeak");
    write_mzml(&src);
    run(&[&src, Path::new("-o"), &archive, Path::new("--tof-grid"), Path::new("on")], &[("MZPC_TOF_GRID_C1", "1e-4")]);

    let mut reader = mzpeak_prototyping::MzPeakReader::new(&archive).unwrap();
    let everything = || mzdata::mzpeaks::coordinate::SimpleInterval::new(-1.0, 1.0e9);

    // Profile facet: a window that cuts through the gridded spectra (m/z 196-225).
    for window in [Some((200.0, 215.0)), None] {
        let mut want = Vec::new();
        for i in 0..N_PROFILE as u64 {
            range_query::expected(i, &reader.get_spectrum_arrays(i).unwrap().expect("profile arrays"), window, &mut want);
        }
        want.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!(want.len() > 100, "the window must select a real share of the profile points, got {}", want.len());
        let (it, _) = reader.extract_signal(everything(), window.map(|(lo, hi)| mzdata::mzpeaks::coordinate::SimpleInterval::new(lo, hi)), None, None).unwrap();
        assert_eq!(range_query::rows(it), want, "profile facet, window {window:?}");
    }

    // Peaks facet: one window over the off-lattice spectra (real m/z, 137-141) AND the gridded one
    // (201.6-203.2), cutting through both.
    for window in [Some((138.0, 202.5)), None] {
        let mut want = Vec::new();
        let (mut gridded, mut plain) = (0, 0);
        for i in CENTROID_ON as u64..N_TOTAL as u64 {
            let before = want.len();
            range_query::expected(i, &reader.get_spectrum_peak_arrays_for(i).unwrap().expect("peak arrays"), window, &mut want);
            if i == CENTROID_ON as u64 { gridded += want.len() - before } else { plain += want.len() - before }
        }
        want.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!(gridded > 0 && plain > 0, "the window must hit both row kinds (gridded {gridded}, plain {plain})");
        let (it, _) = reader.query_peaks(everything(), window.map(|(lo, hi)| mzdata::mzpeaks::coordinate::SimpleInterval::new(lo, hi)), None, None).unwrap();
        assert_eq!(range_query::rows(it), want, "peaks facet, window {window:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
