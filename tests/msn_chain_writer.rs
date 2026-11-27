//! Draft 6 MSn chain replication in the writer's `SpectrumBuilder::append_value`, driven directly.
//! Pins the two defects of the first implementation: a 65,536-spectrum window that evicted far
//! parents (their MS1 rows were lost), and a dedupe by parent reference that dropped the second of
//! two selections from one spectrum. Re-import must still write a restated chain unchanged.

use arrow::array::{Array, ArrayBuilder, AsArray, Float64Array};
use arrow::datatypes::{DataType, UInt64Type};
use mzdata::prelude::*;
use mzdata::spectrum::{MultiLayerSpectrum, Precursor, SelectedIon};
use mzpeak_prototyping::writer::SpectrumBuilder;

fn prec(parent: &str, mz: f64) -> Precursor {
    let mut p = Precursor::default();
    p.precursor_id = Some(parent.to_string());
    p.isolation_window.target = mz as f32;
    p.ions.push(SelectedIon { mz, ..Default::default() });
    p
}

fn push(b: &mut SpectrumBuilder, id: &str, level: u8, precursors: Vec<Precursor>) {
    let mut s: MultiLayerSpectrum = MultiLayerSpectrum::default();
    let d = s.description_mut();
    d.id = id.to_string();
    d.ms_level = level;
    d.precursor = precursors;
    b.append_value(&s, Default::default());
}

type Rows = (Vec<(u64, Option<u64>)>, Vec<(u64, Option<u64>, f64)>);

/// (source_index, precursor_index) per precursor row and (source_index, precursor_index, m/z) per
/// selected-ion row, of spectrum `of`, in written order.
fn rows(b: &SpectrumBuilder, of: u64) -> Rows {
    let p = b.precursor().finish_cloned();
    let p = p.as_struct();
    let ps = p.column_by_name("source_index").unwrap().as_primitive::<UInt64Type>();
    let pp = p.column_by_name("precursor_index").unwrap().as_primitive::<UInt64Type>();
    let prec = (0..ps.len())
        .filter(|&i| ps.value(i) == of)
        .map(|i| (ps.value(i), (!pp.is_null(i)).then(|| pp.value(i))))
        .collect();
    let s = b.selected_ion().finish_cloned();
    let s = s.as_struct();
    let ss = s.column_by_name("source_index").unwrap().as_primitive::<UInt64Type>();
    let sp = s.column_by_name("precursor_index").unwrap().as_primitive::<UInt64Type>();
    let mz_col = s
        .fields()
        .iter()
        .position(|f| f.name().contains("1000744") || f.name() == "selected_ion_mz" || f.name() == "mz")
        .unwrap_or_else(|| panic!("no selected-ion m/z column in {:?}", s.fields()));
    let mz = arrow::compute::cast(s.column(mz_col), &DataType::Float64).unwrap();
    let mz: &Float64Array = mz.as_primitive();
    let ions = (0..ss.len())
        .filter(|&i| ss.value(i) == of)
        .map(|i| (ss.value(i), (!sp.is_null(i)).then(|| sp.value(i)), mz.value(i)))
        .collect();
    (prec, ions)
}

fn mzs(r: &Rows) -> Vec<f64> {
    r.1.iter().map(|x| x.2).collect()
}

/// The former window held the last 65,536 spectra with precursors; this parent sits 70,000 back.
#[test]
fn far_parent_is_still_replicated() {
    let mut b = SpectrumBuilder::default();
    push(&mut b, "s0", 1, vec![]);
    push(&mut b, "s1", 2, vec![prec("s0", 500.0)]);
    let n = 70_000u64;
    for i in 0..n {
        push(&mut b, &format!("x{i}"), 2, vec![prec("s0", 300.0)]);
    }
    push(&mut b, "m3", 3, vec![prec("s1", 200.0)]);
    let me = n + 2;
    let r = rows(&b, me);
    assert_eq!(r.0, vec![(me, Some(1)), (me, Some(0))]);
    assert_eq!(r.1, vec![(me, Some(1), 200.0), (me, Some(0), 500.0)]);
}

/// A parent with two selections from one MS1 (co-isolation): both are replicated. The former dedupe
/// by reference took the second for one already carried and dropped it.
#[test]
fn every_selection_of_a_multi_selection_parent_is_replicated() {
    let mut b = SpectrumBuilder::default();
    push(&mut b, "s0", 1, vec![]);
    push(&mut b, "s1", 2, vec![prec("s0", 500.0), prec("s0", 600.0)]);
    push(&mut b, "s2", 3, vec![prec("s1", 200.0)]);
    let r = rows(&b, 2);
    assert_eq!(r.0, vec![(2, Some(1)), (2, Some(0)), (2, Some(0))]);
    assert_eq!(r.1, vec![(2, Some(1), 200.0), (2, Some(0), 500.0), (2, Some(0), 600.0)]);
}

/// SPS-MS3: every selection from the one MS2 keeps its row; that MS2's chain is owed once.
#[test]
fn sps_selections_owe_the_parent_chain_once() {
    let mut b = SpectrumBuilder::default();
    push(&mut b, "s0", 1, vec![]);
    push(&mut b, "s1", 2, vec![prec("s0", 500.0)]);
    push(&mut b, "s2", 3, vec![prec("s1", 200.0), prec("s1", 210.0), prec("s1", 220.0)]);
    let r = rows(&b, 2);
    assert_eq!(r.0, vec![(2, Some(1)), (2, Some(1)), (2, Some(1)), (2, Some(0))]);
    assert_eq!(mzs(&r), vec![200.0, 210.0, 220.0, 500.0]);
}

/// MS4: the chain runs through every level, MS3's selection, MS2's, MS1's.
#[test]
fn ms4_replicates_two_levels() {
    let mut b = SpectrumBuilder::default();
    push(&mut b, "s0", 1, vec![]);
    push(&mut b, "s1", 2, vec![prec("s0", 500.0)]);
    push(&mut b, "s2", 3, vec![prec("s1", 200.0)]);
    push(&mut b, "s3", 4, vec![prec("s2", 100.0)]);
    let r = rows(&b, 3);
    assert_eq!(r.0, vec![(3, Some(2)), (3, Some(1)), (3, Some(0))]);
    assert_eq!(mzs(&r), vec![100.0, 200.0, 500.0]);
}

/// Re-import: spectra that already state their chain (what a reader returns) are written unchanged,
/// including selections that share a target and a reference; a child of a re-imported spectrum still
/// gets the full chain.
#[test]
fn restated_chain_is_not_replicated_again() {
    let mut b = SpectrumBuilder::default();
    push(&mut b, "s0", 1, vec![]);
    // Two identical selections from s0: same reference, target and ion.
    push(&mut b, "s1", 2, vec![prec("s0", 500.0), prec("s0", 500.0)]);
    // As read back: its own selection, then s1's two rows.
    push(&mut b, "s2", 3, vec![prec("s1", 200.0), prec("s0", 500.0), prec("s0", 500.0)]);
    // SPS as read back, two of its selections sharing a target: three own, then s1's two.
    push(
        &mut b,
        "s3",
        3,
        vec![prec("s1", 200.0), prec("s1", 200.0), prec("s1", 210.0), prec("s0", 500.0), prec("s0", 500.0)],
    );
    // An MS4 from the re-imported MS3, stated without its chain.
    push(&mut b, "s4", 4, vec![prec("s2", 100.0)]);
    assert_eq!(rows(&b, 2).0, vec![(2, Some(1)), (2, Some(0)), (2, Some(0))]);
    assert_eq!(rows(&b, 3).0, vec![(3, Some(1)), (3, Some(1)), (3, Some(1)), (3, Some(0)), (3, Some(0))]);
    assert_eq!(mzs(&rows(&b, 3)), vec![200.0, 200.0, 210.0, 500.0, 500.0]);
    let r4 = rows(&b, 4);
    assert_eq!(r4.0, vec![(4, Some(2)), (4, Some(1)), (4, Some(0)), (4, Some(0))]);
    assert_eq!(mzs(&r4), vec![100.0, 200.0, 500.0, 500.0]);
}

#[test]
fn selected_ion_indices_continue_across_writer_buffers() {
    let mut builder = SpectrumBuilder::default();
    push(&mut builder, "parent", 1, vec![]);
    for (spectrum, expected) in [("first", [0, 1]), ("second", [2, 3])] {
        push(&mut builder, spectrum, 2, vec![prec("parent", 412.0), prec("parent", 612.0)]);
        let rows = builder.finish_selected_ion();
        let indices = rows.as_struct().column_by_name("selected_ion_index").unwrap()
            .as_primitive::<UInt64Type>();
        assert_eq!(indices.values().as_ref(), &expected);
    }
}
