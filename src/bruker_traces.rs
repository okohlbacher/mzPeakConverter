//! Bruker HyStar device traces → non-MS chromatograms.
//!
//! A timsTOF `.d` (TDF or TSF) carries its LC system's traces — pump pressure and flow, solvent
//! composition, column and tray temperature, UV — in `chromatography-data.sqlite`, which HyStar
//! writes beside `analysis.tdf`/`analysis.tsf`. ProteoWizard reads it
//! (`pwiz_aux/msrc/utility/vendor_api/Bruker/ChromatographyDataSqliteReader.cpp`), so until this
//! module only the mzML lane had them. The layout, as HyStar 6.0–6.3 writes it on the corpus runs
//! (`ims-examples/PXD059079/…_2485.d`, PXD076703, PXD078573, PXD079300) and the private TSF run:
//!   * `TraceSources(Id, Description, Instrument, InstrumentId, Type, Unit, TimeOffset, Color)` —
//!     one row per trace. `Type` and `Unit` are HyStar enums whose values Bruker gave ProteoWizard
//!     (`pwiz/data/vendor_readers/Bruker/hystar_enum_definitions.txt`).
//!   * `TraceChunks(Trace, Times, Intensities)` — the samples, chunk by chunk in rowid order:
//!     `Times` little-endian f64 seconds on the frame clock (plus the trace's `TimeOffset`),
//!     `Intensities` little-endian f32, one per time. Chunks can overlap: each Thermo pump trace on
//!     PXD079300's `…_27806.d` holds every sample three times, out of time order.
//!
//! Each trace becomes one chromatogram whose value array is the one its kind names — pressure,
//! flow rate or temperature array; the intensity array only when the values are detector counts;
//! otherwise a non-standard array named after the trace — in the unit HyStar states, and whose times
//! are HyStar's seconds; `finish_chromatograms` stores them in minutes, as every chromatogram time,
//! and declares `chromatogram-time-to-minutes`, and `--to mzml` writes them as recorded. The writer
//! stores an array outside the facet's `time`/`intensity` columns as an auxiliary array that keeps
//! its own unit; an intensity array in percent would instead land in the `intensity` column, which
//! is declared as detector counts, and silently lose it.
//!
//! The database is opened through [`crate::vendor_sqlite`], which writes nothing beside it whatever
//! its journal mode. Every HyStar file known (the corpus TDF runs and the private TSF run) uses a
//! rollback journal; a WAL-mode one was skipped with a warning until review 2026-09-30.

use std::collections::HashSet;
use std::path::Path;

use mzdata::params::{Param, Unit};
use mzdata::prelude::*;
use mzdata::spectrum::bindata::{ArrayType, BinaryArrayMap, BinaryDataArrayType, DataArray};
use mzdata::spectrum::{Chromatogram, ChromatogramDescription, ChromatogramType};
use rusqlite::Connection;

/// One device trace, and what reading it did to its samples — each a `transformations` entry the
/// lane declares when the trace is written (`finish_chromatograms` names them).
pub struct Trace {
    pub chromatogram: Chromatogram,
    /// `bruker:trace-unit-rescale`: HyStar's unit has no mzdata unit (bar, mbar, kPa, MPa, mL/min,
    /// nL/min, mAU, kV, mV, µs, h, Å), so the values were multiplied by the exact factor into one
    /// that has (pascal, µL/min, absorbance unit, volt, millisecond, minute, nm), as 64-bit floats
    /// that divide back to the stored value exactly.
    pub rescaled: bool,
    /// `bruker:trace-sort-dedup`: the samples were stored out of time order or repeated, and were
    /// put in time order with each exact (time, value) repeat kept once.
    pub merged: bool,
}

/// One `TraceSources` row.
struct Source {
    id: i64,
    description: String,
    instrument: String,
    kind: i64,
    unit: i64,
    time_offset: f64,
}

/// The device traces in `dot_d/chromatography-data.sqlite`, opened read-only. No such file (any
/// input that is not a HyStar-acquired Bruker `.d`) means no traces; an unreadable one is a warning
/// rather than a failed conversion, since no spectrum depends on it.
pub fn read(dot_d: &Path) -> Vec<Trace> {
    let path = dot_d.join("chromatography-data.sqlite");
    if !path.is_file() {
        return Vec::new();
    }
    match crate::vendor_sqlite::open(&path).and_then(|conn| read_traces(&conn)) {
        Ok(traces) => {
            log::info!("{}: {} device traces", path.display(), traces.len());
            traces
        }
        Err(e) => {
            log::warn!("{}: device traces not read ({e}); the archive has no LC chromatograms", path.display());
            Vec::new()
        }
    }
}

fn read_traces(conn: &Connection) -> rusqlite::Result<Vec<Trace>> {
    let mut stmt = conn.prepare("SELECT Id, Description, Instrument, Type, Unit, TimeOffset FROM TraceSources ORDER BY Id")?;
    let sources = stmt
        .query_map([], |r| {
            Ok(Source {
                id: r.get(0)?,
                description: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                instrument: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                kind: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                unit: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                time_offset: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut chunks = conn.prepare("SELECT Times, Intensities FROM TraceChunks WHERE Trace = ?1 ORDER BY rowid")?;
    let mut out = Vec::new();
    for s in &sources {
        let (mut seconds, mut values) = (Vec::new(), Vec::new());
        let mut aligned = true;
        let mut rows = chunks.query([s.id])?;
        while let Some(row) = rows.next()? {
            let (t, v): (Vec<u8>, Vec<u8>) = (row.get(0)?, row.get(1)?);
            if t.len() % 8 != 0 || v.len() % 4 != 0 || t.len() / 8 != v.len() / 4 {
                aligned = false;
                break;
            }
            seconds.extend(t.chunks_exact(8).map(|b| f64::from_le_bytes(b.try_into().unwrap()) + s.time_offset));
            values.extend(v.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())));
        }
        if !aligned {
            log::warn!("device trace {} ({:?}): a chunk's times and values differ in length; trace skipped", s.id, s.description);
            continue;
        }
        let stored = seconds.len();
        let merged = merge_repeats(&mut seconds, &mut values);
        if merged {
            log::info!(
                "device trace {} ({:?}): {stored} samples stored out of time order or repeated; {} kept, in time order",
                s.id,
                s.description,
                seconds.len()
            );
        }
        let (unit, scale) = unit(s);
        out.push(Trace { chromatogram: chromatogram(s, unit, scale, &seconds, &values), rescaled: scale != 1.0, merged });
    }
    Ok(out)
}

/// Put a trace's samples in time order, keeping each exact (time, value) repeat once; returns
/// whether that changed anything. A time with two different values keeps both, in stored order.
fn merge_repeats(seconds: &mut Vec<f64>, values: &mut Vec<f32>) -> bool {
    if seconds.windows(2).all(|w| w[0] < w[1]) {
        return false; // strictly increasing: in order, and no time to repeat
    }
    let mut seen = HashSet::with_capacity(seconds.len());
    let mut samples: Vec<(f64, f32)> = seconds
        .iter()
        .zip(values.iter())
        .map(|(&t, &v)| (t, v))
        .filter(|(t, v)| seen.insert((t.to_bits(), v.to_bits())))
        .collect();
    samples.sort_by(|a, b| a.0.total_cmp(&b.0)); // stable
    if samples.len() == seconds.len() && samples.iter().zip(seconds.iter()).all(|(s, t)| s.0.to_bits() == t.to_bits()) {
        return false;
    }
    let (t, v) = samples.into_iter().unzip();
    (*seconds, *values) = (t, v);
    true
}

/// One trace as a chromatogram: times in seconds, as HyStar records them (`finish_chromatograms`
/// stores every chromatogram time in minutes and declares it), values multiplied by `scale` into
/// `unit`, the type as a parameter as well as the typed field, the title and instrument as
/// ProteoWizard states them.
fn chromatogram(s: &Source, unit: Unit, scale: f64, seconds: &[f64], values: &[f32]) -> Chromatogram {
    let kind = chromatogram_type(s);
    let name = if s.description.is_empty() { format!("trace {}", s.id) } else { s.description.clone() };
    let value_type = match kind {
        ChromatogramType::PressureChromatogram => ArrayType::PressureArray,
        ChromatogramType::FlowRateChromatogram => ArrayType::FlowRateArray,
        ChromatogramType::TemperatureChromatogram => ArrayType::TemperatureArray,
        _ if matches!(unit, Unit::DetectorCounts) => ArrayType::IntensityArray,
        _ => ArrayType::nonstandard(&name),
    };
    // mzdata keeps decoded samples as native-endian bytes.
    let times = seconds.iter().flat_map(|t| t.to_ne_bytes()).collect();
    let mut value = if scale == 1.0 {
        DataArray::wrap(&value_type, BinaryDataArrayType::Float32, values.iter().flat_map(|v| v.to_ne_bytes()).collect())
    } else {
        // 64-bit: rounded back to 32 bits, 0.6 % of the corpus's bar samples (170.02 bar among
        // them) no longer divided back to the value HyStar stored.
        let scaled = values.iter().flat_map(|&v| (v as f64 * scale).to_ne_bytes()).collect();
        DataArray::wrap(&value_type, BinaryDataArrayType::Float64, scaled)
    };
    value.unit = unit;
    let mut time = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, times);
    time.unit = Unit::Second;
    let mut arrays = BinaryArrayMap::new();
    arrays.add(time);
    arrays.add(value);
    let mut descr = ChromatogramDescription { id: name, chromatogram_type: kind, ..Default::default() };
    // mzML states a chromatogram's type only as a cvParam, and mzdata's mzML writer writes the
    // parameters alone, so the type travels as one too (as on the synthesized TIC/BPC). An untyped
    // trace gets ProteoWizard's generic `chromatogram`.
    descr.add_param(
        crate::chromatogram_type_param(kind)
            .unwrap_or_else(|| Param::builder().name("chromatogram").curie(mzdata::curie!(MS:1000625)).build()),
    );
    if !s.description.is_empty() {
        descr.add_param(
            Param::builder().name("chromatogram title").curie(mzdata::curie!(MS:1000809)).value(s.description.clone()).build(),
        );
    }
    if !s.instrument.is_empty() {
        descr.add_param(Param::builder().name("Instrument").value(s.instrument.clone()).build());
    }
    Chromatogram::new(descr, arrays)
}

/// HyStar's `Unit` as the mzdata unit that states it and the factor into that unit. A code mzdata
/// has no unit for even after an exact rescale (UnknownUnit, current, luminescence, molarity, power,
/// refractive index, °F, viscosity, energy) stays [`Unit::Unknown`] with its values as stored — the
/// trace's title usually names it ("Pump A:Displacement - [µL]").
fn unit(s: &Source) -> (Unit, f64) {
    match s.unit {
        // NoneUnit: ProteoWizard takes a pressure trace's unit from its title and calls the rest
        // intensity; only an MS trace's values are detector counts, so the others stay unknown.
        0 if s.kind == 4 && s.description.contains("[psi]") => (Unit::Psi, 1.0),
        0 if s.kind == 4 && s.description.to_ascii_lowercase().contains("[bar]") => (Unit::Pascal, 1e5),
        0 if s.kind == 1 => (Unit::DetectorCounts, 1.0),
        1 => (Unit::Nanometer, 1.0),
        2 => (Unit::MicrolitersPerMinute, 1.0),
        3 => (Unit::Pascal, 1e5),
        4 => (Unit::Percent, 1.0),
        5 => (Unit::Celsius, 1.0),
        6 | 10 => (Unit::DetectorCounts, 1.0),
        8 => (Unit::AbsorbanceUnit, 1.0),
        9 => (Unit::AbsorbanceUnit, 1e-3),
        14 => (Unit::MicrolitersPerMinute, 1e3),
        15 => (Unit::MicrolitersPerMinute, 1e-3),
        16 => (Unit::Centimeter, 1.0),
        17 => (Unit::Millimeter, 1.0),
        18 => (Unit::Micrometer, 1.0),
        24 => (Unit::Pascal, 1e2),
        25 => (Unit::Pascal, 1e3),
        26 => (Unit::Pascal, 1e6),
        27 => (Unit::Psi, 1.0),
        31 => (Unit::Minute, 60.0),
        32 => (Unit::Minute, 1.0),
        33 => (Unit::Second, 1.0),
        34 => (Unit::Millisecond, 1.0),
        35 => (Unit::Millisecond, 1e-3),
        37 => (Unit::Volt, 1e3),
        38 => (Unit::Volt, 1.0),
        39 => (Unit::Volt, 1e-3),
        40 => (Unit::Liter, 1.0),
        41 => (Unit::Milliliter, 1.0),
        42 => (Unit::Microliter, 1.0),
        46 => (Unit::Nanometer, 0.1),
        _ => (Unit::Unknown, 1.0),
    }
}

/// HyStar's `Type` as the PSI-MS chromatogram type — ProteoWizard's `traceTypeToCVID`, extended in
/// one respect: a user-defined trace (9999) whose unit is a pressure or a flow rate is that
/// chromatogram, as ProteoWizard already rules for a temperature (the corpus TDF run's Agilent pump
/// traces are all user-defined). Solvent composition and everything else stay unknown, which the
/// writer stores as a null `chromatogram_type`.
///
/// A pressure, flow or temperature type, whether HyStar's `Type` or the unit's, is given only to a
/// trace whose name does not say it holds no measured quantity ([`names_no_measurement`]: a
/// setpoint, a valve, a `%`) and, for `Type` 4, 6 or 7, whose unit does not contradict it: a
/// `Type` 4 trace in percent is no pressure chromatogram (review 2026-12-05).
fn chromatogram_type(s: &Source) -> ChromatogramType {
    use ChromatogramType as C;
    const PRESSURE: [i64; 5] = [3, 24, 25, 26, 27];
    const FLOW: [i64; 3] = [2, 14, 15];
    const TEMPERATURE: [i64; 2] = [5, 30];
    let physical = |kind: C, units: &[Unit]| {
        let (u, _) = unit(s);
        if names_no_measurement(&s.description.to_lowercase()) || !(u == Unit::Unknown || units.contains(&u)) { C::Unknown } else { kind }
    };
    match s.kind {
        1 if s.description.starts_with("BPC") => C::BasePeakChromatogram,
        1 => C::TotalIonCurrentChromatogram,
        3 => C::AbsorptionChromatogram,
        4 => physical(C::PressureChromatogram, &[Unit::Pascal, Unit::Psi]),
        6 => physical(C::FlowRateChromatogram, &[Unit::MicrolitersPerMinute]),
        7 => physical(C::TemperatureChromatogram, &[Unit::Celsius, Unit::Kelvin]),
        9999 if PRESSURE.contains(&s.unit) => physical(C::PressureChromatogram, &[Unit::Pascal, Unit::Psi]),
        9999 if FLOW.contains(&s.unit) => physical(C::FlowRateChromatogram, &[Unit::MicrolitersPerMinute]),
        9999 if TEMPERATURE.contains(&s.unit) => physical(C::TemperatureChromatogram, &[Unit::Celsius, Unit::Kelvin]),
        // NoneUnit or UnknownUnit: no unit contradicts the name (PXD079300's Thermo pump traces,
        // `LoadingPump_Pressure`, `NC_Pump_Flow`, state UnknownUnit).
        _ if matches!(s.unit, 0 | 7) => type_by_unit_or_name(Unit::Unknown, &s.description),
        _ => C::Unknown,
    }
}

/// Whether a trace's (lower-case) name says its values are no measured pressure, flow or
/// temperature: it holds a `%`, or one of its words is `valve`, `angle`, `position`, `setpoint` or
/// `composition` (`Back pressure valve angle`, `Flow Setpoint - [uL/min]`).
fn names_no_measurement(name: &str) -> bool {
    name.contains('%')
        || name
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| matches!(w, "valve" | "angle" | "position" | "setpoint" | "composition"))
}

/// A device trace's PSI-MS chromatogram type from its unit, else from its name (census
/// 2026-12-03: every chromatogram row needs a child of MS:1000626, and a trace without one is not
/// written as a chromatogram, `crate::device_traces`). The unit decides first: a pressure (Pa, psi),
/// flow rate (µL/min) or temperature (°C, K) unit types the trace, any other stated unit leaves it
/// untyped whatever the name says. Without a unit, the units the name states in brackets decide
/// the same way, every one of them (`Fraction A - [%]`, `Pump A:Displacement - [µL]` stay untyped,
/// and so does a name whose brackets disagree; an empty `[]` states none). Then the name's words:
/// `pressure`, `flow` or `flowrate`, `temp` or `temperature`, each a whole word (`LoadingPump_Pressure`,
/// `NC_Pump_Flow`, `ColumnOven_Temp`; not `Template`). A name that says it is a valve, an angle, a
/// position, a setpoint or a composition, or holds a `%`, is typed by nothing, its unit and its
/// brackets included (`Back pressure valve angle`, `Flow Setpoint - [uL/min]`, `Pressure Setpoint`
/// in Pa): a setpoint is no measurement ([`names_no_measurement`]; through 0.19.5 the unit steps
/// came first and typed it).
pub fn type_by_unit_or_name(unit: Unit, name: &str) -> ChromatogramType {
    use ChromatogramType as C;
    let name = name.to_lowercase();
    if names_no_measurement(&name) {
        return C::Unknown;
    }
    match unit {
        Unit::Pascal | Unit::Psi => return C::PressureChromatogram,
        Unit::MicrolitersPerMinute => return C::FlowRateChromatogram,
        Unit::Celsius | Unit::Kelvin => return C::TemperatureChromatogram,
        Unit::Unknown => {}
        _ => return C::Unknown,
    }
    let mut bracketed = None;
    let mut rest = name.as_str();
    while let Some((_, after)) = rest.split_once('[') {
        let Some((unit, tail)) = after.split_once(']') else { break };
        rest = tail;
        let kind = match unit.trim() {
            "" => continue,
            "bar" | "mbar" | "psi" | "pa" | "hpa" | "kpa" | "mpa" => C::PressureChromatogram,
            "µl/min" | "μl/min" | "ul/min" | "nl/min" | "ml/min" => C::FlowRateChromatogram,
            "°c" | "k" => C::TemperatureChromatogram,
            _ => return C::Unknown,
        };
        match bracketed {
            Some(seen) if seen != kind => return C::Unknown,
            _ => bracketed = Some(kind),
        }
    }
    if let Some(kind) = bracketed {
        return kind;
    }
    let words: Vec<&str> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |options: &[&str]| words.iter().any(|w| options.contains(w));
    match (has(&["pressure"]), has(&["flow", "flowrate"]), has(&["temp", "temperature"])) {
        (true, false, false) => C::PressureChromatogram,
        (false, true, false) => C::FlowRateChromatogram,
        (false, false, true) => C::TemperatureChromatogram,
        _ => C::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two tables exactly as HyStar 6.0 declares them (`…_2485.d`).
    const SCHEMA: &str = "CREATE TABLE TraceSources (Id INTEGER PRIMARY KEY,Description TEXT,Instrument TEXT,InstrumentId TEXT,Type INTEGER,Unit INTEGER,TimeOffset REAL,Color INTEGER);
        CREATE TABLE TraceChunks (Trace INTEGER NOT NULL,Times BLOB NOT NULL,Intensities BLOB NOT NULL,FOREIGN KEY (Trace) REFERENCES TraceSources(Id));";

    type Chunk<'a> = (i64, &'a [f64], &'a [f32]);

    fn hystar(sources: &[(i64, &str, &str, i64, i64, f64)], chunks: &[Chunk]) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        for (id, description, instrument, kind, unit, offset) in sources {
            c.execute(
                "INSERT INTO TraceSources (Id, Description, Instrument, Type, Unit, TimeOffset) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![id, description, instrument, kind, unit, offset],
            )
            .unwrap();
        }
        for (trace, seconds, values) in chunks {
            let t: Vec<u8> = seconds.iter().flat_map(|x| x.to_le_bytes()).collect();
            let v: Vec<u8> = values.iter().flat_map(|x| x.to_le_bytes()).collect();
            c.execute("INSERT INTO TraceChunks VALUES (?1, ?2, ?3)", rusqlite::params![trace, t, v]).unwrap();
        }
        c
    }

    /// The value array and the times (seconds, as HyStar records them) of a trace chromatogram.
    fn arrays(c: &Chromatogram) -> (&DataArray, Vec<f64>) {
        let value = c.arrays.iter().map(|(_, a)| a).find(|a| a.name != ArrayType::TimeArray).unwrap();
        let time = c.arrays.get(&ArrayType::TimeArray).unwrap();
        assert_eq!(time.unit, Unit::Second, "{}: times in HyStar's unit", c.id());
        (value, time.to_f64().unwrap().to_vec())
    }

    /// A `.d`-like scratch directory, removed when the test ends, pass or fail.
    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!("mzpc-hystar-{tag}-{}.d", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Scratch(d)
        }
        fn listing(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every kind on the corpus runs: the TSF run's Elute traces (a pressure whose unit is only in
    /// its title, solvent percent, °C), the TDF run's Agilent ICF traces (user-defined, in bar and
    /// µL/min, typed by that unit; a setpoint of unknown unit) and HyStar's own MS trace.
    #[test]
    fn hystar_traces_become_typed_chromatograms_in_their_units() {
        let c = hystar(
            &[
                (1, "BPC,±MS", "Bruker OTOF MS", 1, 6, 0.0),
                (2, "Pressure - [psi]", "Elute Pump", 4, 0, 0.0),
                (3, "Fraction A - [%]", "Elute Pump", 5, 4, 0.0),
                (4, "Oven temperature - [°C]", "Elute Column Oven", 7, 5, 0.0),
                (5, "Pump HP:Pressure - [bar]", "Agilent ICF System", 9999, 3, 0.0),
                (6, "Pump HP:Actual flow - [µL/min]", "Agilent ICF System", 9999, 2, 1.5),
                (7, "Pump A:Setpoint - []", "Agilent ICF System", 9999, 7, 0.0),
            ],
            &[
                (2, &[2.109, 2.5], &[3785.5, 3783.25]),
                (1, &[1.15], &[8938.0]),
                (2, &[3.0], &[3779.75]),
                (3, &[2.109], &[98.0]),
                (4, &[2.109], &[50.0]),
                (5, &[1.75, 2.0], &[180.0, 170.02]),
                (6, &[1.75], &[4.25]),
                (7, &[1.95], &[20.0]),
            ],
        );
        let traces = read_traces(&c).unwrap();
        let ch: Vec<&Chromatogram> = traces.iter().map(|t| &t.chromatogram).collect();
        assert_eq!(
            ch.iter().map(|c| c.id()).collect::<Vec<_>>(),
            [
                "BPC,±MS",
                "Pressure - [psi]",
                "Fraction A - [%]",
                "Oven temperature - [°C]",
                "Pump HP:Pressure - [bar]",
                "Pump HP:Actual flow - [µL/min]",
                "Pump A:Setpoint - []"
            ]
        );
        use ChromatogramType::*;
        assert_eq!(
            ch.iter().map(|c| c.chromatogram_type()).collect::<Vec<_>>(),
            [BasePeakChromatogram, PressureChromatogram, Unknown, TemperatureChromatogram, PressureChromatogram, FlowRateChromatogram, Unknown]
        );
        // The type as a cvParam as well, ProteoWizard's generic `chromatogram` where there is none.
        assert_eq!(
            ch.iter()
                .map(|c| c.params().iter().filter_map(|p| p.curie()).filter(|&k| k != mzdata::curie!(MS:1000809)).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            [
                [mzdata::curie!(MS:1000628)],
                [mzdata::curie!(MS:1003019)],
                [mzdata::curie!(MS:1000625)],
                [mzdata::curie!(MS:1002715)],
                [mzdata::curie!(MS:1003019)],
                [mzdata::curie!(MS:1003020)],
                [mzdata::curie!(MS:1000625)]
            ]
        );
        assert_eq!(
            ch.iter().map(|c| { let (v, _) = arrays(c); (v.name.clone(), v.unit) }).collect::<Vec<_>>(),
            [
                (ArrayType::IntensityArray, Unit::DetectorCounts),
                (ArrayType::PressureArray, Unit::Psi),
                (ArrayType::nonstandard("Fraction A - [%]"), Unit::Percent),
                (ArrayType::TemperatureArray, Unit::Celsius),
                (ArrayType::PressureArray, Unit::Pascal),
                (ArrayType::FlowRateArray, Unit::MicrolitersPerMinute),
                (ArrayType::nonstandard("Pump A:Setpoint - []"), Unit::Unknown),
            ]
        );
        let (psi, seconds) = arrays(ch[1]);
        assert_eq!(psi.to_f32().unwrap().as_ref(), [3785.5f32, 3783.25, 3779.75], "chunks concatenate in rowid order");
        assert_eq!(psi.dtype, BinaryDataArrayType::Float32, "a value kept as stored stays 32-bit");
        assert_eq!(seconds, [2.109, 2.5, 3.0]);
        let (bar, _) = arrays(ch[4]);
        assert_eq!(bar.dtype, BinaryDataArrayType::Float64);
        assert_eq!(bar.to_f64().unwrap().as_ref(), [180.0f32 as f64 * 1e5, 170.02f32 as f64 * 1e5], "bar is stated as pascal");
        assert_eq!(
            bar.to_f64().unwrap().iter().map(|pa| (pa / 1e5) as f32).collect::<Vec<_>>(),
            [180.0, 170.02],
            "and divides back to the stored bar exactly (a 32-bit 17,002,000 Pa gave 170.01997)"
        );
        assert_eq!(traces.iter().map(|t| t.rescaled).collect::<Vec<_>>(), [false, false, false, false, true, false, false], "the rescale is declared per trace");
        assert!(traces.iter().all(|t| !t.merged), "every trace here is stored in time order");
        assert_eq!(arrays(ch[5]).1, [1.75 + 1.5], "TimeOffset is seconds, added to the stored time");
        let title = ch[4].params().iter().find(|p| p.name == "chromatogram title").unwrap();
        assert_eq!((title.curie(), title.value.to_string()), (Some(mzdata::curie!(MS:1000809)), "Pump HP:Pressure - [bar]".to_string()));
        assert!(ch[4].params().iter().any(|p| p.name == "Instrument" && p.value.to_string() == "Agilent ICF System" && p.curie().is_none()));
    }

    /// The HyStar enum tables, code by code, against `hystar_enum_definitions.txt` and
    /// ProteoWizard's `traceUnitToCVID`/`traceTypeToCVID` (a unit mzdata lacks rescaled into one it
    /// has; user-defined pressure and flow typed by their unit).
    #[test]
    fn units_and_types_follow_the_hystar_enums() {
        use ChromatogramType as C;
        use Unit as U;
        let src = |kind: i64, unit: i64, description: &str| Source {
            id: 1,
            description: description.to_string(),
            instrument: String::new(),
            kind,
            unit,
            time_offset: 0.0,
        };
        for (code, want) in [
            (1, (U::Nanometer, 1.0)),
            (2, (U::MicrolitersPerMinute, 1.0)),
            (3, (U::Pascal, 1e5)),
            (4, (U::Percent, 1.0)),
            (5, (U::Celsius, 1.0)),
            (6, (U::DetectorCounts, 1.0)),
            (7, (U::Unknown, 1.0)),
            (8, (U::AbsorbanceUnit, 1.0)),
            (9, (U::AbsorbanceUnit, 1e-3)),
            (10, (U::DetectorCounts, 1.0)),
            (11, (U::Unknown, 1.0)),
            (14, (U::MicrolitersPerMinute, 1e3)),
            (15, (U::MicrolitersPerMinute, 1e-3)),
            (16, (U::Centimeter, 1.0)),
            (17, (U::Millimeter, 1.0)),
            (18, (U::Micrometer, 1.0)),
            (20, (U::Unknown, 1.0)),
            (24, (U::Pascal, 1e2)),
            (25, (U::Pascal, 1e3)),
            (26, (U::Pascal, 1e6)),
            (27, (U::Psi, 1.0)),
            (30, (U::Unknown, 1.0)),
            (31, (U::Minute, 60.0)),
            (32, (U::Minute, 1.0)),
            (33, (U::Second, 1.0)),
            (34, (U::Millisecond, 1.0)),
            (35, (U::Millisecond, 1e-3)),
            (36, (U::Unknown, 1.0)),
            (37, (U::Volt, 1e3)),
            (38, (U::Volt, 1.0)),
            (39, (U::Volt, 1e-3)),
            (40, (U::Liter, 1.0)),
            (41, (U::Milliliter, 1.0)),
            (42, (U::Microliter, 1.0)),
            (43, (U::Unknown, 1.0)),
            (46, (U::Nanometer, 0.1)),
        ] {
            assert_eq!(unit(&src(9999, code, "")), want, "Unit {code}");
        }
        // NoneUnit: a pressure's unit from its title, an MS trace's counts, anything else unknown.
        assert_eq!(unit(&src(4, 0, "Pressure - [psi]")), (U::Psi, 1.0));
        assert_eq!(unit(&src(4, 0, "Pump A:Pressure - [Bar]")), (U::Pascal, 1e5));
        assert_eq!(unit(&src(4, 0, "Pressure")), (U::Unknown, 1.0));
        assert_eq!(unit(&src(1, 0, "TIC,+MS")), (U::DetectorCounts, 1.0));
        assert_eq!(unit(&src(5, 0, "Fraction A - [%]")), (U::Unknown, 1.0));
        for (kind, code, description, want) in [
            (0, 0, "", C::Unknown),
            (1, 6, "BPC,±MS", C::BasePeakChromatogram),
            (1, 6, "TIC,±AllMS/MS", C::TotalIonCurrentChromatogram),
            (3, 9, "UV 214 nm", C::AbsorptionChromatogram),
            (4, 0, "Pressure - [psi]", C::PressureChromatogram),
            (5, 4, "Fraction A - [%]", C::Unknown),
            (6, 2, "Flow - [µl/min]", C::FlowRateChromatogram),
            (7, 5, "Oven temperature - [°C]", C::TemperatureChromatogram),
            (9999, 3, "", C::PressureChromatogram),
            (9999, 24, "", C::PressureChromatogram),
            (9999, 25, "", C::PressureChromatogram),
            (9999, 26, "", C::PressureChromatogram),
            (9999, 27, "", C::PressureChromatogram),
            (9999, 2, "", C::FlowRateChromatogram),
            (9999, 14, "", C::FlowRateChromatogram),
            (9999, 15, "", C::FlowRateChromatogram),
            (9999, 5, "", C::TemperatureChromatogram),
            (9999, 30, "", C::TemperatureChromatogram),
            (9999, 4, "", C::Unknown),
            (9999, 7, "LoadingPump_Pressure", C::PressureChromatogram),
            (9999, 7, "NC_Pump_Flow", C::FlowRateChromatogram),
            (9999, 7, "ColumnOven_Temp", C::TemperatureChromatogram),
            (9999, 7, "Pump A:Setpoint - []", C::Unknown),
            (9999, 0, "Pump B:Pressure Setpoint - [%]", C::Unknown),
            (9999, 42, "Pump A:Displacement - [µL]", C::Unknown),
            (9999, 41, "Pump A Volume", C::Unknown),
            (5, 0, "Fraction A - [%]", C::Unknown),
            (9999, 0, "Valve A Angle", C::Unknown),
            // Review 2026-12-03: whole words only, and no word typing of a valve, setpoint or
            // composition; every bracketed unit counts.
            (9999, 7, "Back pressure valve angle", C::Unknown),
            (9999, 7, "Flow Setpoint", C::Unknown),
            (9999, 0, "Template", C::Unknown),
            (9999, 0, "Temporal drift", C::Unknown),
            (9999, 0, "Column temperature", C::TemperatureChromatogram),
            (9999, 0, "Pump A [bar] - [%]", C::Unknown),
            (9999, 0, "Pump A [bar] (note [x])", C::Unknown),
            (9999, 0, "Pump A - [bar]", C::PressureChromatogram),
            (9999, 0, "Flow and pressure", C::Unknown),
            // Review 2026-12-05: a setpoint, valve or `%` is typed by nothing, its unit and
            // HyStar's `Type` included, and a `Type` 4/6/7 whose unit contradicts it is untyped.
            (9999, 3, "Pressure Setpoint - [bar]", C::Unknown),
            (9999, 0, "Pressure Setpoint - [bar]", C::Unknown),
            (4, 0, "Pressure Setpoint - [bar]", C::Unknown),
            (9999, 2, "Flow Setpoint - [uL/min]", C::Unknown),
            (6, 2, "Flow Setpoint - [uL/min]", C::Unknown),
            (9999, 5, "Temperature Setpoint - [degC]", C::Unknown),
            (7, 5, "Temperature Setpoint - [degC]", C::Unknown),
            (4, 4, "Pump B", C::Unknown),
            (4, 4, "Pressure", C::Unknown),
            (4, 3, "Pressure", C::PressureChromatogram),
            (4, 0, "Pressure", C::PressureChromatogram),
            (6, 3, "Flow", C::Unknown),
            (7, 2, "Column oven", C::Unknown),
            (9999, 27, "Valve pressure", C::Unknown),
        ] {
            assert_eq!(chromatogram_type(&src(kind, code, description)), want, "Type {kind}, Unit {code}, {description:?}");
        }
        // A stated unit no longer types a setpoint either (the mzML lane's untyped chromatograms).
        for (unit, name) in [
            (U::Pascal, "Pressure Setpoint - [bar]"),
            (U::MicrolitersPerMinute, "Flow Setpoint - [uL/min]"),
            (U::Celsius, "Temperature Setpoint - [degC]"),
            (U::Pascal, "Pump A % B"),
            (U::Psi, "Valve A"),
        ] {
            assert_eq!(type_by_unit_or_name(unit, name), C::Unknown, "{unit:?} {name:?}");
        }
        assert_eq!(type_by_unit_or_name(U::Pascal, "Pump A"), C::PressureChromatogram);
        assert_eq!(type_by_unit_or_name(U::Celsius, "Column oven"), C::TemperatureChromatogram);
    }

    /// Overlapping chunks, as on PXD079300 (every Thermo pump sample stored three times, out of
    /// order): the samples come out in time order, each exact (time, value) repeat once, and the
    /// trace says so. Two values at one time both stay; a trace already in order is left alone.
    #[test]
    fn overlapping_chunks_merge_into_time_order() {
        let c = hystar(
            &[
                (1, "NC_Pump_Flow", "Thermo Scientific Instrument Control", 9999, 7, 0.0),
                (2, "ColumnOven_Temp", "Thermo Scientific Instrument Control", 9999, 5, 0.0),
            ],
            &[
                (1, &[1.4, 1.5, 1.6], &[300.0, 301.0, 302.0]),
                (2, &[1.4, 1.4, 1.5], &[40.0, 41.0, 42.0]),
                (1, &[1.5, 1.6, 1.7, 1.6], &[301.0, 302.0, 303.0, 299.0]),
            ],
        );
        let traces = read_traces(&c).unwrap();
        let (flow, seconds) = arrays(&traces[0].chromatogram);
        assert_eq!(seconds, [1.4, 1.5, 1.6, 1.6, 1.7]);
        assert_eq!(flow.to_f32().unwrap().as_ref(), [300.0f32, 301.0, 302.0, 299.0, 303.0]);
        assert!(traces[0].merged, "the merge is declared");
        let (temperature, seconds) = arrays(&traces[1].chromatogram);
        assert_eq!((seconds, temperature.to_f32().unwrap().to_vec()), (vec![1.4, 1.4, 1.5], vec![40.0, 41.0, 42.0]));
        assert!(!traces[1].merged, "two values at one time are not a repeat, and the order was already right");
    }

    /// A chunk whose blobs disagree in length is corrupt: its trace is skipped rather than
    /// re-aligned, and the other traces still read.
    #[test]
    fn a_malformed_chunk_drops_only_its_own_trace() {
        let c = hystar(
            &[(1, "Flow - [µl/min]", "Elute Pump", 6, 2, 0.0), (2, "Oven temperature - [°C]", "Elute Column Oven", 7, 5, 0.0)],
            &[(1, &[1.0, 2.0], &[400.0]), (2, &[1.0], &[50.0])],
        );
        let traces = read_traces(&c).unwrap();
        assert_eq!(traces.iter().map(|t| t.chromatogram.id()).collect::<Vec<_>>(), ["Oven temperature - [°C]"]);
        assert!(traces.iter().all(|t| !t.rescaled && !t.merged), "no trace here needed a rescale or a merge");
    }

    /// No `chromatography-data.sqlite` (every non-Bruker input, and `.d`s from before HyStar wrote
    /// one) is no traces, and looking for it creates nothing; a database without the tables is an
    /// error `read` turns into a warning.
    #[test]
    fn no_file_no_traces_and_nothing_created() {
        let d = Scratch::new("none");
        assert!(read(&d.0).is_empty());
        assert!(d.listing().is_empty(), "read() created a file in the input directory");
        assert!(read_traces(&Connection::open_in_memory().unwrap()).is_err());
    }

    /// A WAL-mode database is read, and nothing is created beside it: checkpointed, and with rows
    /// still in a non-empty `-wal` while HyStar's connection is open. Until review 2026-09-30 both
    /// were skipped.
    #[test]
    fn a_wal_database_is_read_and_nothing_created() {
        let d = Scratch::new("wal");
        let flow = |c: &Connection, t: f64| {
            let (t, v): (Vec<u8>, Vec<u8>) = (t.to_le_bytes().to_vec(), 400f32.to_le_bytes().to_vec());
            c.execute("INSERT INTO TraceChunks VALUES (1, ?1, ?2)", rusqlite::params![t, v]).unwrap();
        };
        let times = |traces: &[Trace]| traces.iter().map(|t| arrays(&t.chromatogram).1).collect::<Vec<_>>();
        {
            let c = Connection::open(d.0.join("chromatography-data.sqlite")).unwrap();
            assert_eq!(c.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)).unwrap(), "wal");
            c.execute_batch(SCHEMA).unwrap();
            c.execute("INSERT INTO TraceSources (Id, Description, Type, Unit) VALUES (1, 'Flow - [µl/min]', 6, 2)", []).unwrap();
            flow(&c, 1.0);
        }
        assert_eq!(d.listing(), ["chromatography-data.sqlite"], "closing the writer removes its -wal and -shm");
        assert_eq!(times(&read(&d.0)), [vec![1.0]]);
        assert_eq!(d.listing(), ["chromatography-data.sqlite"], "read() created a file in the input directory");

        let writer = Connection::open(d.0.join("chromatography-data.sqlite")).unwrap();
        writer.execute_batch("PRAGMA wal_autocheckpoint=0").unwrap();
        flow(&writer, 2.0);
        let before = d.listing();
        assert!(before.contains(&"chromatography-data.sqlite-wal".to_string()), "{before:?}");
        assert_eq!(times(&read(&d.0)), [vec![1.0, 2.0]], "the chunk in the -wal is read");
        assert_eq!(d.listing(), before, "read() created a file in the input directory");
    }
}
