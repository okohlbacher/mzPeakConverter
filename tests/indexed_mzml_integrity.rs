//! An `<indexedmzML>` whose index or checksum disagrees with the file (report 2026-12-05).
//!
//! Every mzML lane reads its spectra through the offset index. ThermoRawFileParser writes every
//! `<offset>` and the `<indexListOffset>` 3 bytes early, OpenMS its `<indexListOffset>` 1 byte early
//! and `<fileChecksum>` `0`. Those land in whitespace and read the right spectra. An offset on
//! another spectrum's element wrote that spectrum in this one's place (stale index), one inside a
//! start tag read nothing and the lane refused the file. The fixture is `tiny.pwiz.1.1.mzML`
//! (4 spectra, 2 chromatograms) declared as UTF-8, so no rewrite stage rebuilds its index first.

use std::path::{Path, PathBuf};
use std::process::Command;

use sha1::{Digest, Sha1};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");
const IDS: [&str; 4] = ["scan=19", "scan=20", "scan=21", "sample=1 period=1 cycle=22 experiment=1"];

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mzpc-indexed-integrity-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The fixture as UTF-8 (pure ASCII, the declaration 5 bytes shorter) with its index moved by
/// `shift` per offset (`None`: left as stated) and its `<indexListOffset>` by `list_shift`, and
/// `checksum` (`None`: the SHA-1 the mzML specification defines).
fn variant(shift: impl Fn(&str, i64) -> i64, list_shift: i64, checksum: Option<&str>) -> Vec<u8> {
    let text = std::fs::read_to_string(FIXTURE).unwrap().replacen("encoding=\"ISO-8859-1\"", "encoding=\"UTF-8\"", 1);
    let at = text.rfind("<indexList ").unwrap();
    let (head, tail) = text.split_at(at);
    // The declaration lost 5 bytes, so every stated position moves by -5 before the edit.
    let mut out = String::from(head);
    let mut rest = tail;
    while let Some(o) = rest.find("<offset idRef=\"") {
        let gt = o + rest[o..].find('>').unwrap() + 1;
        let close = o + rest[o..].find("</offset>").unwrap();
        let id = &rest[o + "<offset idRef=\"".len()..][..rest[o + "<offset idRef=\"".len()..].find('"').unwrap()];
        let value: i64 = rest[gt..close].parse().unwrap();
        out.push_str(&rest[..gt]);
        out.push_str(&shift(id, value - 5).to_string());
        rest = &rest[close..];
    }
    let open = rest.find("<indexListOffset>").unwrap() + "<indexListOffset>".len();
    let end = open + rest[open..].find('<').unwrap();
    out.push_str(&rest[..open]);
    out.push_str(&(at as i64 + list_shift).to_string());
    rest = &rest[end..];
    let c = rest.find("<fileChecksum>").unwrap() + "<fileChecksum>".len();
    out.push_str(&rest[..c]);
    let sha = hex::encode(Sha1::digest(out.as_bytes()));
    out.push_str(checksum.unwrap_or(&sha));
    out.push_str(&rest[c + rest[c..].find('<').unwrap()..]);
    out.into_bytes()
}

fn exact(_: &str, at: i64) -> i64 {
    at
}

/// Run the converter; returns (success, stderr).
fn convert(input: &Path, output: &Path) -> (bool, String) {
    let r = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--force")
        .output()
        .expect("failed to run mzpeak-convert");
    (r.status.success(), String::from_utf8_lossy(&r.stderr).into_owned())
}

/// The spectrum ids of an mzML, in document order.
fn mzml_ids(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap();
    text.match_indices("<spectrum ")
        .map(|(i, _)| {
            let tag = &text[i..i + text[i..].find('>').unwrap()];
            let v = &tag[tag.find(" id=\"").unwrap() + 5..];
            v[..v.find('"').unwrap()].to_string()
        })
        .collect()
}

/// Convert `doc` to mzPeak and to mzML (and the archive back to mzML): both carry the fixture's
/// spectra in order. Returns the archive lane's log.
fn assert_spectra_in_order(doc: &[u8], tag: &str) -> String {
    let dir = scratch(tag);
    let input = dir.join("in.mzML");
    std::fs::write(&input, doc).unwrap();
    let archive = dir.join("out.mzpeak");
    let (ok, log) = convert(&input, &archive);
    assert!(ok, "{tag}: archive lane failed: {log}");
    let exported = dir.join("export.mzML");
    let (ok, export_log) = convert(&archive, &exported);
    assert!(ok, "{tag}: export failed: {export_log}");
    assert_eq!(mzml_ids(&exported), IDS, "{tag}: archive lane\n{log}");
    let direct = dir.join("direct.mzML");
    let (ok, direct_log) = convert(&input, &direct);
    assert!(ok, "{tag}: mzML lane failed: {direct_log}");
    assert_eq!(mzml_ids(&direct), IDS, "{tag}: mzML lane\n{direct_log}");
    let _ = std::fs::remove_dir_all(&dir);
    log
}

fn warnings(log: &str) -> Vec<&str> {
    log.lines().filter(|l| l.contains("WARN") && (l.contains("indexedmzML index") || l.contains("<fileChecksum>"))).collect()
}

#[test]
fn an_exact_index_is_read_without_a_word() {
    let log = assert_spectra_in_order(&variant(exact, 0, None), "exact");
    assert!(warnings(&log).is_empty(), "{log}");
}

/// ThermoRawFileParser: every offset and the `<indexListOffset>` 3 bytes early.
#[test]
fn offsets_three_bytes_early_are_corrected_and_said_once() {
    let log = assert_spectra_in_order(&variant(|_, at| at - 3, -3, None), "trfp");
    let said = warnings(&log);
    assert_eq!(said.len(), 1, "{log}");
    assert!(said[0].contains("<indexListOffset>") && said[0].contains("3 bytes before <indexList>"), "{}", said[0]);
    assert!(said[0].contains("4 of 4 spectrum offsets") && said[0].contains("2 of 2 chromatogram offsets"), "{}", said[0]);
    assert!(said[0].contains("every element was found"), "{}", said[0]);
}

/// OpenMS: `<indexListOffset>` 1 byte early, `<fileChecksum>` 0.
#[test]
fn an_openms_index_and_checksum_are_reported() {
    let log = assert_spectra_in_order(&variant(exact, -1, Some("0")), "openms");
    let said = warnings(&log);
    assert_eq!(said.len(), 2, "{log}");
    assert!(said.iter().any(|l| l.contains("1 byte before <indexList>")), "{log}");
    let checksum = said.iter().find(|l| l.contains("<fileChecksum> 0 is not the SHA-1")).expect("the checksum warning");
    assert!(checksum.contains("computed from the file itself"), "{checksum}");
}

/// Shimadzu LabSolutions: a SHA-1 over one byte too many. The source file's SHA-1 is the file's own.
#[test]
fn a_checksum_off_by_one_byte_is_reported_and_never_copied() {
    let good = variant(exact, 0, None);
    let c = good.windows(14).position(|w| w == b"<fileChecksum>").unwrap() + 14;
    let stated = hex::encode(Sha1::digest(&good[..c + 1]));
    let doc = variant(exact, 0, Some(&stated));
    let dir = scratch("shimadzu");
    let input = dir.join("in.mzML");
    std::fs::write(&input, &doc).unwrap();
    let archive = dir.join("out.mzpeak");
    let (ok, log) = convert(&input, &archive);
    assert!(ok, "{log}");
    assert_eq!(warnings(&log).len(), 1, "{log}");
    assert!(warnings(&log)[0].contains(&format!("<fileChecksum> {stated} is not the SHA-1")), "{log}");
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
    let index: serde_json::Value = serde_json::from_reader(zip.by_name("mzpeak_index.json").unwrap()).unwrap();
    let sources = index["metadata"]["file_description"]["source_files"].as_array().unwrap();
    let input_entry = sources.iter().find(|s| s["name"] == "in.mzML").expect("the input listed");
    let sha1 = input_entry["parameters"].as_array().unwrap().iter().find(|p| p["accession"] == "MS:1000569").unwrap();
    assert_eq!(sha1["value"], hex::encode(Sha1::digest(&doc)), "the input's own SHA-1");
    assert!(!index.to_string().contains(&stated), "the stated checksum is not carried");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stale index (the first two spectra's offsets swapped) wrote them in each other's place.
#[test]
fn offsets_on_another_spectrum_are_replaced_by_a_scan() {
    let swap = |id: &str, at: i64| match id {
        "scan=19" => at + 3541,
        "scan=20" => at - 3541,
        _ => at,
    };
    let doc = variant(swap, 0, None);
    // The swap is exact: each offset names the other's element.
    let text = String::from_utf8_lossy(&doc);
    let offset = |id: &str| -> usize {
        let at = text.find(&format!("<offset idRef=\"{id}\">")).unwrap() + format!("<offset idRef=\"{id}\">").len();
        text[at..at + text[at..].find('<').unwrap()].parse().unwrap()
    };
    let tag = &text[offset("scan=19")..];
    assert!(tag.starts_with("<spectrum ") && tag[..tag.find('>').unwrap()].contains(" id=\"scan=20\""), "fixture");
    let log = assert_spectra_in_order(&doc, "stale");
    let said = warnings(&log);
    assert_eq!(said.len(), 1, "{log}");
    assert!(said[0].contains("2 of 4 spectrum offsets") && said[0].contains("located by a scan"), "{}", said[0]);
}

/// Offsets past the element's start (inside its tag) read nothing; the file was refused.
#[test]
fn offsets_inside_their_tag_are_replaced_by_a_scan() {
    let log = assert_spectra_in_order(&variant(|_, at| at + 3, 3, None), "late");
    let said = warnings(&log);
    assert_eq!(said.len(), 1, "{log}");
    assert!(said[0].contains("names no <indexList>") && said[0].contains("located by a scan"), "{}", said[0]);
}

/// Column mappings and parameters are written under PSI-MS 4.2.18 names, whatever the input or the
/// writer states (Draft 6 param.md:14).
#[test]
fn names_follow_the_declared_psi_ms_release() {
    use mzpeak_prototyping::param::{MIN_PSI_MS_RELEASE, MetadataColumn, current_cv_name};
    use mzpeak_prototyping::psi_ms_names;
    use mzdata::curie;
    assert_eq!(psi_ms_names::NAMED_RELEASE, MIN_PSI_MS_RELEASE);
    for (curie, old, current) in [
        (curie!(MS:1000042), "intensity", "peak intensity"),
        (curie!(MS:1003821), "polynomial delta coordinate interpolation", "polynomial delta coordinate interpolation parameters"),
        (curie!(MS:1004046), "Sage Poisson score", "Sage:Poisson score"),
    ] {
        assert_eq!(current_cv_name(&curie, old).as_deref(), Some(current), "{curie}");
        assert_eq!(current_cv_name(&curie, current), None, "{curie}");
        let column = MetadataColumn::new(old.to_string(), vec!["x".to_string()], Some(curie));
        let json = serde_json::to_value(&column).unwrap();
        assert_eq!(json["name"], current, "column mapping of {curie}");
        let back: MetadataColumn = serde_json::from_value(json).unwrap();
        assert_eq!(back.name, current);
    }
    // An instrument model keeps the input's name (owner decision), and a column without an
    // accession its own.
    assert_eq!(current_cv_name(&curie!(MS:1000639), "Thermo Exactive Orbitrap"), None);
    let free = MetadataColumn::new("intensity".to_string(), vec!["x".to_string()], None);
    assert_eq!(serde_json::to_value(&free).unwrap()["name"], "intensity");
}

/// The generated table matches the vocabulary mzdata embeds: generated against that release, sorted,
/// and listing only terms the embedded release lacks or names otherwise. A new mzdata vocabulary
/// fails here until `tools/gen_psi_ms_names.py` is run again.
#[test]
fn the_psi_ms_name_table_matches_the_embedded_vocabulary() {
    use mzdata::params::{ControlledVocabulary, CURIE, MSVocabulary};
    use mzpeak_prototyping::psi_ms_names::{EMBEDDED_RELEASE, NAMES};
    let vocab = MSVocabulary::init_static();
    assert_eq!(vocab.version().version.as_deref(), Some(EMBEDDED_RELEASE), "regenerate src/psi_ms_names.rs");
    assert!(NAMES.windows(2).all(|w| w[0].0 < w[1].0), "sorted, for the binary search");
    for &(accession, name) in NAMES {
        if let Some(term) = vocab.get_by_index(&CURIE::new(ControlledVocabulary::MS, accession)) {
            assert_ne!(&*term.name, name, "MS:{accession} needs no entry");
        }
    }
}

/// Every column mapping and parameter an archive of the fixture states carries the current name.
#[test]
fn an_archive_states_current_names_only() {
    use mzdata::params::{CURIE, MSVocabulary};
    let dir = scratch("names");
    let input = dir.join("in.mzML");
    std::fs::write(&input, variant(exact, 0, None)).unwrap();
    let archive = dir.join("out.mzpeak");
    let (ok, log) = convert(&input, &archive);
    assert!(ok, "{log}");
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
    let index: serde_json::Value = serde_json::from_reader(zip.by_name("mzpeak_index.json").unwrap()).unwrap();
    let mut stated = Vec::new();
    fn walk<'a>(v: &'a serde_json::Value, out: &mut Vec<(&'a str, &'a str)>) {
        match v {
            serde_json::Value::Object(m) => {
                if let (Some(a), Some(n)) = (m.get("accession").and_then(|a| a.as_str()), m.get("name").and_then(|n| n.as_str())) {
                    out.push((a, n));
                }
                m.values().for_each(|v| walk(v, out));
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    walk(&index, &mut stated);
    assert!(stated.iter().any(|&(a, n)| a == "MS:1000042" && n == "peak intensity"), "the selected-ion intensity column");
    let vocab = MSVocabulary::init_static();
    for (accession, name) in stated {
        let Ok(curie) = accession.parse::<CURIE>() else { continue };
        if mzpeak_prototyping::param::current_cv_name(&curie, name).is_some() {
            let expected = vocab.get_by_index(&curie).map(|t| t.name.to_string());
            panic!("{accession} is named {name:?}, the vocabulary {expected:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
