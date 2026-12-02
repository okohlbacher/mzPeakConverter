//! What an mzML this tool writes states about the RUN in its header: every id an XML name, every
//! reference resolving ([`mzml_meta::assert_header_contract`]); the run's own id, start time and
//! default source file; and, for an archive's export, the lists the archive's index holds.
//!
//! Through 0.17.0-rc.1
//! * an archive's export took the file content and the scan settings from the index and nothing
//!   else: no source file but the archive, no sample, no software but this tool, one EMPTY instrument
//!   configuration (`<componentList count="0">`, `<softwareRef ref=""/>`), and every scan of a
//!   second analyzer naming an `IC2` the export did not declare (976 FTMS scans of an LTQ-FT run);
//! * every export — direct or of an archive — stated the run as `<run id="1">`, undated, with the
//!   first listed source file as its default (`MRM Neg C5`, acquired 2006-09-10T02:11:56Z from
//!   `MSScan.bin`: run `1` of `acqmethod.xml`);
//! * the direct export of an mzML or imzML copied each cross-reference as mzdata read it, where the
//!   archive lane drops one that names nothing (`src/mzml_refs.rs`): the scans of a pyimzML export
//!   named `IC2` under a list of `IC1`;
//! * converting an export back wrote software `mzpeak-convert` twice, and filtering a filtered
//!   archive processing `mzpeak_convert_filter` twice.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "common/mzml_meta.rs"]
mod mzml_meta;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const THERMO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW");
const DANGLING: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dangling_refs.mzML");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mzpc-mzml-header-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run the converter and return its log (stderr).
fn convert(input: &Path, output: &Path, extra: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--force")
        .args(extra)
        .env_remove("RUST_LOG")
        .output()
        .expect("failed to run mzpeak-convert");
    let log = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "mzpeak-convert {} -o {} {extra:?} failed: {}\n{log}", input.display(), output.display(), out.status);
    log
}

fn index_metadata(archive: &Path) -> serde_json::Value {
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut text = String::new();
    zip.by_name("mzpeak_index.json").unwrap().read_to_string(&mut text).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["metadata"].clone()
}

fn ids(list: &serde_json::Value) -> Vec<String> {
    list.as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect()
}

/// The header up to the run's start tag, as text.
fn header(mzml: &Path) -> String {
    let text = std::fs::read_to_string(mzml).unwrap();
    let run = text.find("<run ").expect("a run");
    text[..run + text[run..].find('>').unwrap() + 1].to_string()
}

fn read(mzml: &Path, what: &str) -> mzml_meta::Mzml {
    let m = mzml_meta::read(mzml);
    mzml_meta::assert_processing_contract(&m, what);
    mzml_meta::assert_header_contract(&m, what);
    m
}

/// An mzML source through an archive and out again: the export states the source files (and the
/// archive, last, never the default), the sample, the software, the instrument configuration with
/// its components and its software, the scan settings with their source file reference, and the run
/// under its own id with the source's default source file — what the direct export of the same
/// source states. Its processing chain is the source's default, then the conversion that wrote the
/// archive, then the export.
#[test]
fn an_archive_export_states_the_lists_the_archive_holds() {
    let dir = scratch("archive");
    let (archive, exported, direct) = (dir.join("tiny.mzpeak"), dir.join("tiny.archive.mzML"), dir.join("tiny.direct.mzML"));
    convert(Path::new(TINY), &archive, &[]);
    convert(&archive, &exported, &[]);
    convert(Path::new(TINY), &direct, &["--to", "mzml"]);
    let (a, d) = (read(&exported, "tiny → mzPeak → mzML"), read(&direct, "tiny → mzML"));

    // The input mzML is a derived file of the raw files it lists, so it is listed after them.
    assert_eq!(d.source_files, ["tiny1.yep", "tiny.wiff", "sf_parameters", "sourceFile"]);
    assert_eq!(a.source_files, ["tiny1.yep", "tiny.wiff", "sf_parameters", "sourceFile", "mzpeak_archive"]);
    assert_eq!(a.samples, d.samples);
    assert_eq!(a.samples, ["_x0032_0090101_x0020_-_x0020_Sample_x0020_1"], "the archive holds it as stated; a name already");
    assert_eq!(a.softwares[..3], d.softwares[..3]);
    assert_eq!(a.softwares[..3], [("Bioworks".into(), "3.3.1 sp1".into()), ("pwiz".into(), "1.0".into()), ("CompassXtract".into(), "2.0.5".into())]);
    for m in [&a, &d] {
        assert_eq!(m.configurations.len(), 1);
        let c = &m.configurations[0];
        assert_eq!((c.id.as_str(), c.components, c.software_ref.as_deref()), ("IC1", Some((3, 3)), Some("CompassXtract")));
        assert_eq!(m.scan_settings, ["tiny_x0020_scan_x0020_settings"]);
        assert_eq!(m.source_file_refs, ["sf_parameters"], "the export lists the file, so the reference stays");
        assert_eq!(m.run["id"], "Experiment_x0020_1", "the archive holds `Experiment 1`");
        assert_eq!(m.run["defaultSourceFileRef"], "tiny1.yep");
        assert_eq!(m.run["defaultInstrumentConfigurationRef"], "IC1");
    }
    let h = header(&exported);
    assert!(h.contains(r#"<cvParam accession="MS:1000554" cvRef="MS" name="LCQ Deca"/>"#), "the instrument model: {h}");
    assert!(h.contains(r#"<sourceFile id="mzpeak_archive" name="tiny.mzpeak" location="file://">"#) && h.contains("MS:1000569"), "the archive, with its SHA-1");

    // The chain: the source's default (`pwiz_processing`), the archive's conversion, the export.
    let steps = |m: &mzml_meta::Mzml| -> Vec<(String, Option<i64>)> {
        let default = m.spectrum_list_default.clone().flatten().unwrap();
        let (_, methods) = m.data_processings.iter().find(|(id, _)| *id == default).unwrap();
        methods.iter().map(|meth| (meth.software_ref.clone(), meth.order)).collect()
    };
    assert_eq!(steps(&d), [("pwiz".to_string(), Some(2)), ("mzpeak-convert".to_string(), Some(3))]);
    assert_eq!(steps(&a), [("pwiz".to_string(), Some(1)), ("mzpeak-convert".to_string(), Some(2)), ("mzpeak-convert".to_string(), Some(3))]);
    let listed: Vec<&str> = a.data_processings.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(listed, ["mzpeak_convert_to_mzml", "CompassXtract_x0020_processing", "pwiz_processing", "mzpeak_convert_conversion"]);
    // cvParams before userParams in every method, as the schema orders them.
    for method in h.split("<processingMethod").skip(1) {
        let method = &method[..method.find("</processingMethod>").unwrap()];
        let first_user = method.find("<userParam").unwrap_or(method.len());
        assert!(method.rfind("<cvParam").is_none_or(|cv| cv < first_user), "a cvParam after a userParam: {method}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run of two analyzers (small.RAW: an LTQ-FT, FTMS and ITMS scans): the archive's export
/// declares both configurations and every scan names the one it was acquired on, as in the direct
/// export; the run is the file's, dated.
#[test]
fn an_archive_export_declares_every_configuration_its_scans_name() {
    let dir = scratch("two-analyzers");
    let (archive, exported, direct) = (dir.join("small.mzpeak"), dir.join("small.archive.mzML"), dir.join("small.direct.mzML"));
    convert(Path::new(THERMO), &archive, &[]);
    convert(&archive, &exported, &[]);
    convert(Path::new(THERMO), &direct, &["--to", "mzml"]);
    let (a, d) = (read(&exported, "small.RAW → mzPeak → mzML"), read(&direct, "small.RAW → mzML"));
    let names = |m: &mzml_meta::Mzml| m.configurations.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
    assert_eq!(names(&d), ["IC1", "IC2"]);
    assert_eq!(names(&a), ["IC1", "IC2"]);
    assert!(d.scan_configurations.iter().any(|c| c.as_deref() == Some("IC2")), "the fixture has scans of the second analyzer");
    assert_eq!(a.scan_configurations, d.scan_configurations, "each scan under the configuration it was acquired on");
    for m in [&a, &d] {
        assert_eq!(m.run["id"], "small");
        assert_eq!(m.run["defaultSourceFileRef"], "RAW1");
        assert_eq!(m.run["startTimeStamp"], "2005-07-20T14:44:22.377Z", "{:?}", m.run);
        assert!(m.configurations.iter().all(|c| c.components.is_some_and(|(n, _)| n >= 3)), "{:?}", m.configurations);
    }
    assert_eq!(a.samples, d.samples);
    assert_eq!(a.softwares[0], d.softwares[0], "the acquisition software");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run whose name is not an XML name — it starts with a digit and holds a space — is written
/// escaped as ProteoWizard escapes it, by the direct export (the Thermo reader names the run after
/// the file) and by the archive's (which holds the name plain); converting the export back decodes it.
#[test]
fn a_run_id_that_is_not_an_xml_name_is_escaped() {
    let dir = scratch("run-id");
    let raw = dir.join("2 small.RAW");
    std::fs::copy(THERMO, &raw).unwrap();
    let (archive, exported, direct, back) = (dir.join("a.mzpeak"), dir.join("a.mzML"), dir.join("d.mzML"), dir.join("back.mzpeak"));
    let cap = ["--to", "mzml"];
    convert(&raw, &direct, &cap);
    convert(&raw, &archive, &[]);
    convert(&archive, &exported, &[]);
    assert_eq!(index_metadata(&archive)["run"]["id"], "2 small");
    for (mzml, what) in [(&direct, "direct"), (&exported, "archive")] {
        let m = read(mzml, what);
        assert_eq!(m.run["id"], "_x0032__x0020_small", "{what}");
    }
    convert(&exported, &back, &[]);
    assert_eq!(index_metadata(&back)["run"]["id"], "2 small");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A start time the source states without a zone: `xs:dateTime` has that form, so the direct export
/// writes the clock as stated (mzdata discards it: its run model holds a zoned time only), and so
/// does the export of an archive that keeps the clock in its `acquisition_time` block. A zoned
/// time is written in RFC 3339.
#[test]
fn a_start_time_is_written_zoned_or_as_the_clock_the_source_states() {
    let dir = scratch("start-time");
    let direct = dir.join("tiny.mzML");
    convert(Path::new(TINY), &direct, &["--to", "mzml"]);
    assert_eq!(read(&direct, "tiny → mzML").run["startTimeStamp"], "2007-06-27T15:23:45.00035");
    // The archive keeps that clock in its `acquisition_time` block (a fraction of a second in 3, 6
    // or 9 digits), and its export writes the block's clock: both routes date the run.
    let (kept, back) = (dir.join("tiny.mzpeak"), dir.join("tiny.archive.mzML"));
    convert(Path::new(TINY), &kept, &[]);
    assert_eq!(index_metadata(&kept)["acquisition_time"]["wall_clock"], "2007-06-27T15:23:45.000350");
    convert(&kept, &back, &[]);
    assert_eq!(read(&back, "tiny → mzPeak → mzML").run["startTimeStamp"], "2007-06-27T15:23:45.000350");
    // One reader of the stamp for both lanes: an offset without its colon (ISO 8601's basic form,
    // which mzdata drops) is the offset it states, in the direct export as in the archive; text
    // that is no date-time is not written, and the run says so.
    let variant = |name: &str, stamp: &str| {
        let path = dir.join(name);
        let text = String::from_utf8_lossy(&std::fs::read(TINY).unwrap())
            .replace(r#"startTimeStamp="2007-06-27T15:23:45.00035""#, &format!(r#"startTimeStamp="{stamp}""#));
        std::fs::write(&path, text).unwrap();
        path
    };
    let basic = dir.join("basic.mzML");
    convert(&variant("basic.src.mzML", "2007-06-27T15:23:45.00035+0200"), &basic, &["--to", "mzml"]);
    assert_eq!(read(&basic, "basic offset → mzML").run["startTimeStamp"], "2007-06-27T15:23:45.000350+02:00");
    let odd = dir.join("odd.mzML");
    let log = convert(&variant("odd.src.mzML", "June 27th"), &odd, &["--to", "mzml"]);
    assert!(!read(&odd, "no date-time → mzML").run.contains_key("startTimeStamp"));
    assert!(log.contains("\"June 27th\" is not a date-time this converter reads; the export's startTimeStamp is not written"), "{log}");

    let zoned = dir.join("zoned.src.mzML");
    let text = String::from_utf8_lossy(&std::fs::read(TINY).unwrap()).replace(r#"startTimeStamp="2007-06-27T15:23:45.00035""#, r#"startTimeStamp="2007-06-27T15:23:45.5+02:00""#);
    std::fs::write(&zoned, text).unwrap();
    let (archive, out, exported) = (dir.join("zoned.mzpeak"), dir.join("zoned.mzML"), dir.join("zoned.archive.mzML"));
    convert(&zoned, &out, &["--to", "mzml"]);
    convert(&zoned, &archive, &[]);
    convert(&archive, &exported, &[]);
    for (mzml, what) in [(&out, "zoned → mzML"), (&exported, "zoned → mzPeak → mzML")] {
        assert_eq!(read(mzml, what).run["startTimeStamp"], "2007-06-27T15:23:45.500+02:00", "{what}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The direct export of an mzML whose references dangle runs the archive lane's repair: scan=2's
/// `IC9` is written under the run's default configuration, the run's defaults name the first entry
/// of their lists, IC1's `softwareRef` to nothing is left out, the method naming software `ghost`
/// names `software_not_stated`, the self-closing `exporter` is back in the software list — and one
/// warning counts them. Through 0.17.0-rc.1 the export named `IC10` and `IC8`, declared neither,
/// and kept `acquisition` and `ghost` as references to nothing.
#[test]
fn a_direct_mzml_export_drops_the_references_that_name_nothing() {
    let dir = scratch("dangling");
    let out = dir.join("dangling.mzML");
    let log = convert(Path::new(DANGLING), &out, &["--to", "mzml"]);
    let m = read(&out, "dangling_refs → mzML");
    assert_eq!(m.configurations.len(), 1);
    assert_eq!((m.configurations[0].software_ref.as_deref(), m.configurations[0].components), (None, None), "{:?}", m.configurations);
    assert_eq!(m.scan_configurations, [Some("IC1".to_string()), Some("IC1".to_string())]);
    assert_eq!(m.run["defaultInstrumentConfigurationRef"], "IC1");
    assert_eq!(m.run["defaultSourceFileRef"], "sf1");
    let software: Vec<&str> = m.softwares.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(software, ["pwiz", "exporter", "mzpeak-convert", "software_not_stated"]);
    let named = |id: &str| m.data_processings.iter().find(|(i, _)| i == id).unwrap().1[0].software_ref.clone();
    assert_eq!((named("export"), named("ghost_processing")), ("exporter".to_string(), "software_not_stated".to_string()));
    let warnings: Vec<&str> = log.lines().filter(|l| l.contains("dropped references")).collect();
    assert_eq!(warnings.len(), 1, "{log}");
    assert!(
        warnings[0].contains(
            "1 defaultDataProcessingRef (dp1), 1 defaultInstrumentConfigurationRef (IC7), \
             1 defaultSourceFileRef (sf9), 1 instrumentConfigurationRef (IC9), 2 softwareRef (acquisition, ghost)"
        ) && warnings[0].contains("mzML has no transformations list"),
        "{}",
        warnings[0]
    );

    // The archive of the same source, exported: the same header but for the archive's own entries.
    let (archive, exported) = (dir.join("dangling.mzpeak"), dir.join("dangling.archive.mzML"));
    convert(Path::new(DANGLING), &archive, &[]);
    let log = convert(&archive, &exported, &[]);
    assert!(!log.contains("dropped references"), "the archive holds no reference that dangles: {log}");
    let a = read(&exported, "dangling_refs → mzPeak → mzML");
    assert_eq!(a.scan_configurations, m.scan_configurations);
    assert_eq!(a.configurations[0].software_ref.as_deref(), Some("acquisition_software_not_stated"));
    assert_eq!(a.run["defaultSourceFileRef"], "sf1");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A configuration the source states as a self-closing element, which mzdata skips, and that only
/// scans name: an mzML declares its configurations before its scans, so the direct export numbers
/// it ahead of them and scan=2 keeps it; scan=1's `IC1` and a scan naming nothing are told apart.
#[test]
fn a_direct_mzml_export_declares_a_configuration_only_scans_name() {
    let dir = scratch("selfclosing");
    let mut source = std::fs::read_to_string(DANGLING).unwrap();
    for (from, to) in [
        (r#"<softwareRef ref="acquisition"/>"#, r#"<softwareRef ref="pwiz"/>"#),
        (r#"softwareRef="ghost""#, r#"softwareRef="pwiz""#),
        (r#"defaultInstrumentConfigurationRef="IC7""#, r#"defaultInstrumentConfigurationRef="IC1""#),
        (r#"defaultDataProcessingRef="dp1""#, r#"defaultDataProcessingRef="pwiz_conversion""#),
        (r#"defaultSourceFileRef="sf9""#, r#"defaultSourceFileRef="sf1""#),
        (r#"instrumentConfigurationRef="IC9""#, r#"instrumentConfigurationRef="IC2""#),
        (
            "    </instrumentConfiguration>\n  </instrumentConfigurationList>",
            "    </instrumentConfiguration>\n    <instrumentConfiguration id=\"IC2\"/>\n  </instrumentConfigurationList>",
        ),
    ] {
        assert!(source.contains(from), "{from}");
        source = source.replacen(from, to, 1);
    }
    let (src, out) = (dir.join("self_closing.mzML"), dir.join("out.mzML"));
    std::fs::write(&src, source).unwrap();
    let log = convert(&src, &out, &["--to", "mzml"]);
    let m = read(&out, "self-closing configuration → mzML");
    let names: Vec<&str> = m.configurations.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(names, ["IC1", "IC2"]);
    assert_eq!(m.scan_configurations, [Some("IC1".to_string()), Some("IC2".to_string())]);
    assert!(!log.contains("dropped references") && !log.contains("does not declare"), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A scan whose reference names nothing is written under the run's default configuration by BOTH
/// exports, also where that default is not the first of the list: the archive stores such a scan
/// without a configuration, its reader hands a null over as configuration 0, and the archive's
/// export wrote it under `IC1` whatever the run's default was. Here the default is `IC2`; scan=1's
/// spectrum has two scans, the second dangling, and scan=2's only scan dangles.
#[test]
fn a_dropped_scan_reference_is_written_under_the_runs_default_by_both_exports() {
    let dir = scratch("default-configuration");
    let mut source = std::fs::read_to_string(DANGLING).unwrap();
    let scan = |ic: &str, minutes: &str| {
        format!(
            r#"<scan instrumentConfigurationRef="{ic}"><cvParam cvRef="MS" accession="MS:1000016" name="scan start time" value="{minutes}" unitCvRef="UO" unitAccession="UO:0000031" unitName="minute"/></scan>"#
        )
    };
    for (from, to) in [
        (r#"<instrumentConfigurationList count="1">"#.to_string(), r#"<instrumentConfigurationList count="2">"#.to_string()),
        (
            "    </instrumentConfiguration>\n  </instrumentConfigurationList>".to_string(),
            "    </instrumentConfiguration>\n    <instrumentConfiguration id=\"IC2\"><cvParam cvRef=\"MS\" accession=\"MS:1000031\" name=\"instrument model\" value=\"\"/></instrumentConfiguration>\n  </instrumentConfigurationList>".to_string(),
        ),
        (r#"defaultInstrumentConfigurationRef="IC7""#.to_string(), r#"defaultInstrumentConfigurationRef="IC2""#.to_string()),
        (r#"<scanList count="1">"#.to_string(), r#"<scanList count="2">"#.to_string()),
        (scan("IC1", "1.0"), format!("{}\n          {}", scan("IC1", "1.0"), scan("IC9", "1.0"))),
    ] {
        assert!(source.contains(&from), "{from}");
        source = source.replacen(&from, &to, 1);
    }
    let (src, direct, archive, exported) = (dir.join("default_ic2.mzML"), dir.join("direct.mzML"), dir.join("a.mzpeak"), dir.join("archive.mzML"));
    std::fs::write(&src, source).unwrap();
    convert(&src, &direct, &["--to", "mzml"]);
    convert(&src, &archive, &[]);
    convert(&archive, &exported, &[]);
    let expected = [Some("IC1".to_string()), Some("IC2".to_string()), Some("IC2".to_string())];
    for (mzml, what) in [(&direct, "direct"), (&exported, "archive")] {
        let m = read(mzml, what);
        let names: Vec<&str> = m.configurations.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(names, ["IC1", "IC2"], "{what}");
        assert_eq!(m.run["defaultInstrumentConfigurationRef"], "IC2", "{what}");
        assert_eq!(m.scan_configurations, expected, "{what}: IC1 as stated, then the two dropped references under the default");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A step run twice with the same options is in the export's chain twice: two filters over the same
/// window are two methods equal in software and parameters, and the chain, which leaves out a step
/// its default already holds, listed them once.
#[test]
fn a_step_repeated_with_the_same_options_is_in_the_chain_each_time() {
    let dir = scratch("same-filter-twice");
    let p = |name: &str| dir.join(name);
    convert(Path::new(TINY), &p("a.mzpeak"), &[]);
    convert(&p("a.mzpeak"), &p("f1.mzpeak"), &["--rt", "0-100000"]);
    convert(&p("f1.mzpeak"), &p("f2.mzpeak"), &["--rt", "0-100000"]);
    convert(&p("f2.mzpeak"), &p("f2.mzML"), &[]);
    let filters = |m: &mzml_meta::Mzml| -> Vec<Option<i64>> {
        let default = m.spectrum_list_default.clone().flatten().unwrap();
        let chain = &m.data_processings.iter().find(|(id, _)| *id == default).unwrap().1;
        assert_eq!(chain.len(), 5, "pwiz, conversion, filter, filter, export: {chain:?}");
        chain.iter().filter(|meth| meth.accessions.contains(&"MS:1001486".to_string())).map(|meth| meth.order).collect()
    };
    assert_eq!(filters(&read(&p("f2.mzML"), "filtered twice alike → mzML")), [Some(3), Some(4)]);
    // Converted back and exported again, the chain's steps are not added a second time: the default
    // holds conversion, filter, filter and export, and each answers for one of the list's steps.
    convert(&p("f2.mzML"), &p("b.mzpeak"), &[]);
    convert(&p("b.mzpeak"), &p("b.mzML"), &[]);
    let m = read(&p("b.mzML"), "filtered twice alike → mzML → mzPeak → mzML");
    let default = m.spectrum_list_default.clone().flatten().unwrap();
    let chain = &m.data_processings.iter().find(|(id, _)| *id == default).unwrap().1;
    assert_eq!(chain.len(), 7, "pwiz, conversion, filter, filter, export, conversion, export: {chain:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Round trips keep the software and processing ids unique: an export converted back records its
/// conversion beside the export's (one `mzpeak-convert` entry for the one version), exporting that
/// again and filtering a filtered archive number their steps, and each step names software of the
/// version that ran.
#[test]
fn software_and_processing_ids_stay_unique_across_round_trips() {
    let dir = scratch("round-trip");
    let p = |name: &str| dir.join(name);
    convert(Path::new(TINY), &p("a.mzpeak"), &[]);
    convert(&p("a.mzpeak"), &p("a.mzML"), &[]);
    convert(&p("a.mzML"), &p("b.mzpeak"), &[]);
    let md = index_metadata(&p("b.mzpeak"));
    let unique = |list: &serde_json::Value, what: &str| {
        let ids = ids(list);
        let mut seen = std::collections::BTreeSet::new();
        assert!(ids.iter().all(|id| seen.insert(id.clone())), "{what}: {ids:?}");
        ids
    };
    let software = unique(&md["software_list"], "software of export → archive");
    assert_eq!(software.iter().filter(|id| id.starts_with("mzpeak-convert")).count(), 1, "{software:?}");
    let processing = unique(&md["data_processing_method_list"], "processing of export → archive");
    assert!(processing.contains(&"mzpeak_convert_conversion".to_string()) && processing.contains(&"mzpeak_convert_conversion_2".to_string()), "{processing:?}");
    assert_eq!(md["run"]["id"], "Experiment 1");

    // Out again: the chain holds each step once.
    convert(&p("b.mzpeak"), &p("b.mzML"), &[]);
    let m = read(&p("b.mzML"), "mzML → mzPeak → mzML → mzPeak → mzML");
    let default = m.spectrum_list_default.clone().flatten().unwrap();
    assert_eq!(default, "mzpeak_convert_to_mzml_2");
    let chain: Vec<Option<i64>> = m.data_processings.iter().find(|(id, _)| *id == default).unwrap().1.iter().map(|meth| meth.order).collect();
    assert_eq!(chain, [Some(1), Some(2), Some(3), Some(4), Some(5)], "pwiz, conversion, export, conversion, export");
    assert_eq!(m.softwares.iter().filter(|(id, _)| id.starts_with("mzpeak-convert")).count(), 1, "{:?}", m.softwares);

    // A filter of a filter.
    convert(&p("a.mzpeak"), &p("f1.mzpeak"), &["--ms-level", "1,2"]);
    convert(&p("f1.mzpeak"), &p("f2.mzpeak"), &["--rt", "0-100000"]);
    let md = index_metadata(&p("f2.mzpeak"));
    let processing = unique(&md["data_processing_method_list"], "processing of a filter of a filter");
    assert_eq!(processing[processing.len() - 2..], ["mzpeak_convert_filter", "mzpeak_convert_filter_2"]);
    unique(&md["software_list"], "software of a filter of a filter");
    for dp in md["data_processing_method_list"].as_array().unwrap().iter().filter(|dp| dp["id"].as_str().unwrap().starts_with("mzpeak_convert_filter")) {
        let named = dp["methods"][0]["software_id"].as_str().unwrap();
        let entry = md["software_list"].as_array().unwrap().iter().find(|s| s["id"] == named).unwrap_or_else(|| panic!("{named} is not listed"));
        assert_eq!(entry["version"], VERSION);
    }
    // And its export states both filters in its chain, after the conversion.
    convert(&p("f2.mzpeak"), &p("f2.mzML"), &[]);
    let m = read(&p("f2.mzML"), "filtered twice → mzML");
    let default = m.spectrum_list_default.clone().flatten().unwrap();
    let chain = &m.data_processings.iter().find(|(id, _)| *id == default).unwrap().1;
    assert_eq!(chain.len(), 5, "pwiz, conversion, filter, filter, export: {chain:?}");
    assert!(chain[2].accessions.contains(&"MS:1001486".to_string()) && chain[3].accessions.contains(&"MS:1001486".to_string()), "{chain:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn draft6_processing_scopes_resolve_from_chromatogram_arrays_to_their_pipeline() {
    use mzdata::params::ParamDescribed;
    use mzdata::spectrum::ArrayType;
    use mzpeak_prototyping::MzPeakReader;

    let dir = scratch("processing-scopes");
    let archive = dir.join("tiny.mzpeak");
    convert(Path::new(TINY), &archive, &["--no-chromatograms"]);
    let meta = index_metadata(&archive);
    assert_eq!(meta["run"]["default_data_processing_id"], "pwiz_processing");
    assert!(meta["run"].get("default_instrument_id").is_none());
    assert_eq!(meta["run"]["default_instrument_configuration_id"], 0);

    let mut reader = MzPeakReader::new(&archive).unwrap();
    let tic = reader.get_chromatogram(0).unwrap();
    assert!(tic.params().iter().any(|p| p.name == mzpeak_prototyping::param::ENTITY_PROCESSING_PARAM && p.value == "CompassXtract_x0020_processing"));
    for kind in [ArrayType::TimeArray, ArrayType::IntensityArray] {
        let entry = reader.metadata.chromatogram_array_indices().get(&kind).unwrap();
        assert_eq!(entry.data_processing_id.as_deref(), Some("pwiz_processing"));
        assert_eq!(tic.arrays.get(&kind).unwrap().data_processing_reference(), Some("pwiz_processing"));
    }
    for id in ["pwiz_processing", "CompassXtract_x0020_processing"] {
        let methods = meta["data_processing_method_list"].as_array().unwrap()
            .iter().find(|pipeline| pipeline["id"] == id).unwrap()["methods"].as_array().unwrap();
        let orders: Vec<_> = methods.iter().map(|method| method["order"].as_u64().unwrap()).collect();
        assert_eq!(orders, [1, 2]);
        assert_eq!(methods[1]["software_id"], "mzpeak-convert");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn extra_sample_vocabularies_keep_their_prefix_and_declaration() {
    let dir = scratch("sample-vocabularies");
    let source = dir.join("sample.mzML");
    let archive = dir.join("sample.mzpeak");
    let exported = dir.join("sample-back.mzML");
    let xml = std::fs::read_to_string(DANGLING).unwrap()
        .replace("<cvList count=\"2\">", "<cvList count=\"4\">")
        .replace("</cvList>", concat!(
            "<cv id=\"EFO\" fullName=\"Experimental Factor Ontology\" version=\"3.90.0\" URI=\"http://www.ebi.ac.uk/efo/releases/v3.90.0/efo.obo\"/>",
            "<cv id=\"BTO\" fullName=\"BRENDA Tissue Ontology\" version=\"2021-10-26\" URI=\"http://purl.obolibrary.org/obo/bto/releases/2021-10-26/bto.owl\"/>",
            "</cvList>"
        ))
        .replace("</fileDescription>", concat!(
            "</fileDescription><sampleList count=\"1\"><sample id=\"S1\">",
            "<cvParam cvRef=\"EFO\" accession=\"EFO:0000042\" name=\"experimental factor\" value=\"\"/>",
            "<cvParam cvRef=\"BTO\" accession=\"BTO:0000759\" name=\"liver\" value=\"\"/>",
            "</sample></sampleList>"
        ));
    std::fs::write(&source, xml).unwrap();
    convert(&source, &archive, &[]);
    let meta = index_metadata(&archive);
    assert_eq!(meta["sample_list"][0]["parameters"][0]["accession"], "EFO:0000042");
    assert_eq!(meta["sample_list"][0]["parameters"][1]["accession"], "BTO:0000759");
    for (prefix, version) in [("EFO", "3.90.0"), ("BTO", "2021-10-26")] {
        let cv = meta["cv_list"].as_array().unwrap().iter().find(|cv| cv["id"] == prefix).unwrap();
        assert_eq!(cv["version"], version);
        assert!(cv["uri"].as_str().unwrap().contains(version));
    }
    convert(&archive, &exported, &[]);
    let mzml = header(&exported);
    for prefix in ["EFO", "BTO"] {
        assert!(mzml.contains(&format!("cv id=\"{prefix}\"")));
        assert!(mzml.contains(&format!("cvRef=\"{prefix}\"")));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn entity_processing_defaults_are_null_on_new_writes_and_archive_rewrites() {
    use arrow::{array::{Array, LargeStringArray, RecordBatch}, datatypes::Schema};
    use mzdata::{params::ParamDescribed, prelude::{MSDataFileMetadata, SpectrumSource}, MzMLReader};
    use mzpeak_prototyping::{writer::AbstractMzPeakWriter, MzPeakWriter};
    use parquet::{
        arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
        file::properties::{EnabledStatistics, WriterProperties},
    };
    use std::sync::Arc;
    use std::io::Write;

    fn entity_refs(path: &Path, table_name: &str) -> Vec<Option<String>> {
        let mut zip = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut table = Vec::new();
        zip.by_name(table_name).unwrap().read_to_end(&mut table).unwrap();
        ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(table)).unwrap()
            .build().unwrap().flat_map(|batch| {
                batch.unwrap().column_by_name("data_processing_id").unwrap()
                    .as_any().downcast_ref::<LargeStringArray>().unwrap()
                    .iter().map(|id| id.map(str::to_owned)).collect::<Vec<_>>()
            }).collect()
    }

    let dir = scratch("processing-defaults");
    let path = dir.join("new.mzpeak");
    let mut source: MzMLReader<_> = MzMLReader::new_indexed(File::open(TINY).unwrap());
    let mut writer = MzPeakWriter::<File>::builder().build(File::create(&path).unwrap(), false);
    writer.copy_metadata_from(&source);
    writer.run_description_mut().unwrap().default_data_processing_id = Some("pwiz_processing".into());
    let names = ["pwiz_processing", "CompassXtract_x0020_processing"];
    for (idx, name) in names.into_iter().enumerate() {
        let mut spectrum = source.get_spectrum_by_index(idx).unwrap();
        spectrum.add_param(mzdata::Param::new_key_value(
            mzpeak_prototyping::param::ENTITY_PROCESSING_PARAM, mzdata::params::Value::String(name.into()),
        ));
        writer.write_spectrum(&spectrum).unwrap();
    }
    for (idx, name) in names.into_iter().enumerate() {
        let mut trace = source.get_chromatogram_by_index(idx).unwrap();
        trace.add_param(mzdata::Param::new_key_value(
            mzpeak_prototyping::param::ENTITY_PROCESSING_PARAM, mzdata::params::Value::String(name.into()),
        ));
        writer.write_chromatogram(&trace).unwrap();
    }
    writer.finish().unwrap();
    drop(writer);
    let vendor_override = Some("CompassXtract_x0020_processing".to_owned());
    let tables = ["chromatograms_metadata.parquet", "spectra_metadata.parquet"];
    for table in tables {
        assert_eq!(entity_refs(&path, table), [None, vendor_override.clone()]);
    }
    assert_eq!(index_metadata(&path)["run"]["default_data_processing_id"], "pwiz_processing");

    // Model an older archive with a redundant default. The chromatogram writer made its
    // reference column REQUIRED and explicitly named the other pipeline on the first row.
    let legacy = dir.join("legacy.mzpeak");
    let rewritten = dir.join("rewrite.mzpeak");
    let mut zip = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
    let mut output = zip::ZipWriter::new(File::create(&legacy).unwrap());
    let chrom_table = tables[0];
    let mut data = Vec::new();
    zip.by_name(chrom_table).unwrap().read_to_end(&mut data).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data)).unwrap();
    let (column_index, field) = builder.schema().column_with_name("data_processing_id").unwrap();
    let tags: std::collections::HashMap<_, _> = [("wire-test".to_owned(), "retained".to_owned())].into();
    let mut fields = builder.schema().fields().to_vec();
    fields[column_index] = Arc::new(field.clone().with_nullable(false).with_metadata(tags));
    let schema = Arc::new(Schema::new(fields));
    let kv = builder.metadata().file_metadata().key_value_metadata().unwrap().iter()
        .filter(|kv| kv.key != "ARROW:schema").cloned().collect();
    let props = WriterProperties::builder().set_statistics_enabled(EnabledStatistics::Page)
        .set_offset_index_disabled(false).set_key_value_metadata(Some(kv)).build();
    let batch = builder.build().unwrap().next().unwrap().unwrap();
    let mut columns = batch.columns().to_vec();
    columns[column_index] = Arc::new(LargeStringArray::from(names.to_vec()));
    let mut payload = Vec::new();
    let mut parquet = ArrowWriter::try_new(&mut payload, schema.clone(), Some(props)).unwrap();
    parquet.write(&RecordBatch::try_new(schema, columns).unwrap()).unwrap();
    parquet.close().unwrap();
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).unwrap();
        if member.name() == "mzpeak_index.json" {
            let mut text = String::new();
            member.read_to_string(&mut text).unwrap();
            let mut index: serde_json::Value = serde_json::from_str(&text).unwrap();
            index["metadata"]["run"]["default_data_processing_id"] =
                serde_json::json!("CompassXtract_x0020_processing");
            use sha2::Digest;
            let entry = index["files"].as_array_mut().unwrap().iter_mut()
                .find(|f| f["name"] == chrom_table).unwrap();
            entry["checksum"] = serde_json::json!(hex::encode(sha2::Sha512::digest(&payload)));
            output.start_file("mzpeak_index.json", zip::write::SimpleFileOptions::default()).unwrap();
            output.write_all(&serde_json::to_vec(&index).unwrap()).unwrap();
        } else if member.name() == chrom_table {
            output.start_file(chrom_table, zip::write::SimpleFileOptions::default()).unwrap();
            output.write_all(&payload).unwrap();
        } else {
            output.raw_copy_file(member).unwrap();
        }
    }
    output.finish().unwrap();
    convert(&legacy, &rewritten, &[]);
    let stated_override = Some("pwiz_processing".to_owned());
    assert_eq!(entity_refs(&legacy, chrom_table), [stated_override.clone(), vendor_override.clone()]);
    assert_eq!(entity_refs(&rewritten, chrom_table), [stated_override, None]);
    assert_eq!(entity_refs(&legacy, tables[1]), [None, vendor_override]);
    assert_eq!(entity_refs(&rewritten, tables[1]), [None, None]);
    let mut check = zip::ZipArchive::new(File::open(&rewritten).unwrap()).unwrap();
    let mut data = Vec::new();
    check.by_name(chrom_table).unwrap().read_to_end(&mut data).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data)).unwrap();
    let (_, field) = builder.schema().column_with_name("data_processing_id").unwrap();
    assert!(field.is_nullable());
    assert_eq!(field.metadata()["wire-test"], "retained");
    assert_eq!(index_metadata(&rewritten)["run"]["default_data_processing_id"], "CompassXtract_x0020_processing");

    let exported = dir.join("rewrite.mzML");
    convert(&rewritten, &exported, &["--no-chromatograms"]);
    let xml = std::fs::read_to_string(&exported).unwrap();
    assert!(xml.lines().any(|line| line.contains("<chromatogram ") &&
        line.contains("dataProcessingRef=\"pwiz_processing\"")));
    assert!(!xml.contains(mzpeak_prototyping::param::ENTITY_PROCESSING_PARAM));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mzml_processing_attributes_preserve_entity_and_array_precedence() {
    const RUN: &str = "pwiz_processing";
    const ROW: &str = "CompassXtract_x0020_processing";

    let dir = scratch("processing-xml-attributes");
    let p = |name: &str| dir.join(name);
    let text = std::fs::read_to_string(TINY).unwrap();
    let (_, text) = text.split_once("<mzML ").unwrap();
    let (text, _) = text.split_once("</mzML>").unwrap();
    let text = format!("<mzML {text}</mzML>");
    let text = text.replacen(
        r#"<spectrum index="0" id="scan=19" defaultArrayLength="15">"#,
        r#"<spectrum index="0" id="scan=19" defaultArrayLength="15" dataProcessingRef="CompassXtract_x0020_processing">"#, 1,
    ).replacen(
        r#"<binaryDataArray encodedLength="160" dataProcessingRef="CompassXtract_x0020_processing">"#,
        r#"<binaryDataArray encodedLength="160" dataProcessingRef="pwiz_processing">"#, 1,
    ).replacen(
        r#"<chromatogramList count="2" defaultDataProcessingRef="pwiz_processing">"#,
        r#"<chromatogramList count="2" defaultDataProcessingRef="CompassXtract_x0020_processing">"#, 1,
    ).replacen(
        r#"<chromatogram index="0" id="tic" defaultArrayLength="15" dataProcessingRef="CompassXtract_x0020_processing">"#,
        r#"<chromatogram index="0" id="tic" defaultArrayLength="15">"#, 1,
    );
    let stale = serde_json::to_string(&[(mzdata::spectrum::ArrayType::MZArray, ROW)]).unwrap();
    let stale = quick_xml::escape::escape(&stale);
    let text = text.replacen(
        r#"<scanList count="1">"#,
        &format!(r#"<userParam name="mzML array processing overrides" value="{stale}"/><scanList count="1">"#),
        1,
    );
    let text = text.replacen(
        r#"<spectrum index="2" id="scan=21" defaultArrayLength="0">"#,
        &format!(r#"<spectrum index="2" id="scan=21" defaultArrayLength="0">
        <userParam name="mzPeak entity processing id" value="{ROW}"/>
        <userParam name="mzPeak internal entity processing id" value="{ROW}"/>
        <userParam name="mzML array processing overrides" value="{stale}"/>
        <userParam name="mzpeak-convert: literal parameter: ordinary name" value="literal prefix"/>"#),
        1,
    );
    let (head, tail) = text.split_once("<chromatogramList ").unwrap();
    let head = head.replacen(
        r#"<binaryDataArray encodedLength="108" dataProcessingRef="CompassXtract_x0020_processing">"#,
        r#"<binaryDataArray encodedLength="108" dataProcessingRef="pwiz_processing">"#, 1,
    );
    let tail = tail.replacen(
        r#"<binaryDataArray encodedLength="160" dataProcessingRef="pwiz_processing">"#,
        r#"<binaryDataArray encodedLength="160">"#, 1,
    ).replace(
        r#"<cvParam cvRef="MS" accession="MS:1000627" name="selected ion current chromatogram" value=""/>"#,
        r#"<cvParam cvRef="MS" accession="MS:1000627" name="selected ion current chromatogram" value=""/>
        <userParam name="mzPeak entity processing id" value="ordinary note, no pipeline"/>"#,
    );
    std::fs::write(p("input.mzML"), format!("{head}<chromatogramList {tail}")).unwrap();

    convert(&p("input.mzML"), &p("direct.mzML"), &["--no-chromatograms"]);
    convert(&p("input.mzML"), &p("archive.mzpeak"), &["--lossless", "--no-chromatograms"]);
    convert(&p("archive.mzpeak"), &p("archived.mzML"), &["--no-chromatograms"]);
    convert(&p("archive.mzpeak"), &p("rewritten.mzpeak"), &[]);
    convert(&p("rewritten.mzpeak"), &p("rewritten.mzML"), &["--no-chromatograms"]);
    convert(&p("rewritten.mzML"), &p("reimported.mzpeak"), &["--lossless", "--no-chromatograms"]);
    convert(&p("reimported.mzpeak"), &p("reexported.mzML"), &["--no-chromatograms"]);

    for file in ["direct.mzML", "archived.mzML", "rewritten.mzML", "reexported.mzML"] {
        let report = read(&p(file), file);
        assert!(report.data_processings.iter().any(|(id, _)| id == ROW));
        assert!(report.data_processings.iter().any(|(id, _)| id == RUN));
        let text = std::fs::read_to_string(p(file)).unwrap();
        assert!(text.contains("ordinary note, no pipeline"));
        let literal = text.split_once(r#"<spectrum id="scan=21""#).unwrap().1.split_once("</spectrum>").unwrap().0;
        assert!(!literal.contains("dataProcessingRef="), "{file} {literal}");
        for name in ["mzPeak entity processing id", "mzPeak internal entity processing id",
                     "mzML array processing overrides", "mzpeak-convert: literal parameter: ordinary name"] {
            assert!(literal.contains(&format!(r#"name="{name}""#)), "{file} {name}");
        }
        assert!(literal.contains("literal prefix"));
        assert!(literal.contains(stale.as_ref()));
        assert!(!text.contains("mzpeak-convert: literal parameter: mzPeak"));
        let second = text.split_once(r#"<spectrum id="scan=20""#).unwrap().1.split_once("</spectrum>").unwrap().0;
        assert!(!second.split_once('>').unwrap().0.contains("dataProcessingRef="));
        assert!(second.contains(&format!(r#"dataProcessingRef="{RUN}""#)));
        for (kind, id) in [("spectrum", "scan=19"), ("chromatogram", "tic")] {
            let (open, body) = text.split_once(&format!(r#"<{kind} id="{id}""#))
                .unwrap().1.split_once('>').unwrap();
            assert!(open.contains(&format!(r#"dataProcessingRef="{ROW}""#)), "{file} {kind} {open}");
            let body = body.split_once(&format!("</{kind}>")).unwrap().0;
            let array_lines: Vec<_> = body.lines().filter(|line| line.contains("<binaryDataArray ")).collect();
            // One array inherits the distinct entity scope. The other must explicitly name the
            // global original pipeline, even though it would be redundant under an unmarked row.
            assert_eq!(array_lines.len(), 2);
            assert_eq!(array_lines.iter().filter(|line|
                line.contains(&format!(r#"dataProcessingRef="{RUN}""#))).count(), 1, "{file} {kind} {array_lines:?}");
            assert_eq!(array_lines.iter().filter(|line| !line.contains("dataProcessingRef=")).count(), 1);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
