//! An mzQC file (HUPO-PSI quality control, `MS:1003160` mzQC format) embedded in an mzPeak archive.
//!
//! The layout is FASTag's (`src/MzPeakEmbed.h`, FASTag 1.18), so both tools write and read the same
//! archives: the member `run.mzQC` at the archive root, stored uncompressed like every member, and
//! one index entry
//!
//! ```json
//! {"name": "run.mzQC", "entity_type": "other", "data_kind": "other", "column_mapping": [],
//!  "parameters": [{"accession": "MS:1003160", "name": "mzQC format"}], "checksum": "<SHA-512 hex>"}
//! ```
//!
//! mzPeak 0.9 (Draft 6) needs no change for this: `data_kind` `other` "might not be Parquet", and
//! `other` members are unlimited per entity type. A reader that does not know the member ignores
//! it, so the spectra read the same. The mzQC's own `inputFile` describes the original run; it
//! carries no checksum of the archive, which embedding changes.
//!
//! Two ways in: `--mzqc FILE` on any conversion that writes an `.mzpeak` ([`finish`], called from
//! `finish_archive`), and the same flag on an existing archive, which goes through the filter lane
//! and writes a NEW archive (never the input in place). A signed archive is refused ([`refuse_signed`]):
//! the new member would be one no signature covers, and re-signing is the signer's call.

use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use mzpeak_prototyping::archive::{DataKind, EntityType, FileEntry, ZipArchiveWriter};

/// The member name, fixed (never derived from the source file's name), as FASTag writes it.
pub const MEMBER: &str = "run.mzQC";
/// The format term of the index entry's `parameters`.
pub const FORMAT_ACCESSION: &str = "MS:1003160";
pub const FORMAT_NAME: &str = "mzQC format";

/// A read and checked mzQC file.
#[derive(Debug, Clone)]
pub struct MzQc {
    pub source: PathBuf,
    pub bytes: Vec<u8>,
}

/// Read `path` and check that it is an mzQC 1.x file: JSON whose `mzQC.version` is `1` or `1.…`.
/// The bytes are embedded as they are; nothing is re-serialized.
pub fn load(path: &Path) -> Result<MzQc> {
    let bytes = std::fs::read(path).with_context(|| format!("reading --mzqc {}", path.display()))?;
    let json: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("--mzqc {}: not a JSON file, so not an mzQC file", path.display()))?;
    let Some(version) = json.pointer("/mzQC/version").and_then(serde_json::Value::as_str) else {
        bail!("--mzqc {}: no `mzQC.version` string, so not an mzQC file", path.display());
    };
    if !(version == "1" || version.starts_with("1.")) {
        bail!("--mzqc {}: mzQC version {version:?}; only mzQC 1.x is embedded", path.display());
    }
    Ok(MzQc { source: path.to_path_buf(), bytes })
}

static GLOBAL: OnceLock<MzQc> = OnceLock::new();

/// Publish the run's `--mzqc` for [`finish`] (the conversion lanes reach the archive epilogue through
/// many signatures; this is the one setting they all share, as `LOSSLESS` is).
pub fn set(mzqc: MzQc) {
    let _ = GLOBAL.set(mzqc);
}

pub fn get() -> Option<&'static MzQc> {
    GLOBAL.get()
}

/// The index entry as FASTag writes it, without the checksum: `finish_preserving_index` fills that
/// in from the bytes written.
pub fn index_entry() -> serde_json::Value {
    serde_json::json!({
        "name": MEMBER,
        "entity_type": "other",
        "data_kind": "other",
        "column_mapping": [],
        "parameters": [{"accession": FORMAT_ACCESSION, "name": FORMAT_NAME}],
    })
}

/// Stream `mzqc` into `zip` as `run.mzQC` (stored, SHA-512 taken on the way). The index entry's
/// `parameters` are set when the archive is finished ([`finish`], or the filter lane's own
/// `finish_preserving_index` with [`index_entry`] in its manifest).
pub fn embed(zip: &mut ZipArchiveWriter<File>, mzqc: &MzQc) -> Result<()> {
    if zip.index().files.iter().any(|entry| entry.name == MEMBER) {
        bail!("the archive already has a member {MEMBER}");
    }
    let entry = FileEntry::new(MEMBER.to_string(), EntityType::Other("other".into()), DataKind::Other("other".into()));
    zip.add_file_from_read(&mut Cursor::new(&mzqc.bytes), None::<&String>, Some(entry))
        .with_context(|| format!("embedding {} as {MEMBER}", mzqc.source.display()))?;
    log::info!("embedded the mzQC {} as {MEMBER}", mzqc.source.display());
    Ok(())
}

/// Embed `mzqc` and close the archive, the index entry carrying the format parameter. Every other
/// entry and block is written as `ZipArchiveWriter::finish` writes it.
pub fn finish(mut zip: ZipArchiveWriter<File>, mzqc: &MzQc) -> Result<()> {
    embed(&mut zip, mzqc)?;
    zip.finish_preserving_index(serde_json::json!({ "files": [index_entry()] }))
        .map_err(|e| anyhow::anyhow!("finalizing archive: {e}"))
}

/// Refuse to add a member to a signed archive. mzPeak 0.9 provenance: every member but the
/// provenance table and the index must be covered by a signature, and every later change adds
/// provenance rows; this tool does not sign, so it does not change a signed archive.
pub fn refuse_signed<'a>(input: &Path, files: impl IntoIterator<Item = &'a FileEntry>) -> Result<()> {
    if let Some(sig) = files.into_iter().find(|e| e.entity_type == EntityType::Provenance && e.data_kind == DataKind::Signature) {
        bail!(
            "{} is signed (provenance member {}): adding {MEMBER} would leave a member no signature \
             covers, and this tool does not sign. Nothing was written. Embed the mzQC before the \
             archive is signed, or have the signer add it and re-sign.",
            input.display(),
            sig.name
        );
    }
    Ok(())
}

/// SHA-512 of `bytes`, lowercase hex: the index's member checksum.
pub fn sha512_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha512::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The `other` members of an index (entity type `other`, or `sample-metadata`, the SDRF entity type
/// this converter wrote through 0.19.2), one line each: name, data kind, and the format parameters.
pub fn describe_other_members(index: &serde_json::Value) -> Vec<String> {
    let Some(files) = index["files"].as_array() else { return Vec::new() };
    files
        .iter()
        .filter(|f| matches!(f["entity_type"].as_str(), Some("other" | "sample-metadata")))
        .filter_map(|f| {
            let name = f["name"].as_str()?;
            let kind = f["data_kind"].as_str().unwrap_or("?");
            let params: Vec<String> = f["parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| match (p["accession"].as_str(), p["name"].as_str()) {
                    (Some(a), Some(n)) => format!("{a} {n}"),
                    (Some(a), None) => a.to_string(),
                    (None, Some(n)) => n.to_string(),
                    (None, None) => p.to_string(),
                })
                .collect();
            Some(if params.is_empty() { format!("{name} ({kind})") } else { format!("{name} ({kind}; {})", params.join(", ")) })
        })
        .collect()
}

/// The index entry of the embedded mzQC: the one whose parameters name `MS:1003160`, else the one
/// named `run.mzQC`.
pub fn find_entry(index: &serde_json::Value) -> Option<&serde_json::Value> {
    let files = index["files"].as_array()?;
    let by_format = |f: &&serde_json::Value| {
        f["parameters"].as_array().is_some_and(|ps| ps.iter().any(|p| p["accession"] == FORMAT_ACCESSION))
    };
    files.iter().find(by_format).or_else(|| files.iter().find(|f| f["name"] == MEMBER))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_checks_json_and_version() {
        let dir = std::env::temp_dir().join(format!("mzpc_mzqc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        assert!(load(&write("ok.mzQC", r#"{"mzQC":{"version":"1.0.0"}}"#)).is_ok());
        let err = |p: PathBuf| format!("{:#}", load(&p).unwrap_err());
        assert!(err(write("v2.mzQC", r#"{"mzQC":{"version":"2.0.0"}}"#)).contains("only mzQC 1.x"));
        assert!(err(write("none.mzQC", r#"{"qc":{}}"#)).contains("no `mzQC.version`"));
        assert!(err(write("tsv.mzQC", "a\tb\n")).contains("not a JSON file"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_entry_is_found_by_its_format_and_described() {
        let index = serde_json::json!({"files": [
            {"name": "spectra_data.parquet", "entity_type": "spectrum", "data_kind": "data_arrays"},
            {"name": "qc/other-name.json", "entity_type": "other", "data_kind": "other",
             "parameters": [{"accession": FORMAT_ACCESSION, "name": FORMAT_NAME}]},
            {"name": "sample_metadata/sdrf.tsv", "entity_type": "sample-metadata", "data_kind": "sdrf"},
        ]});
        assert_eq!(find_entry(&index).unwrap()["name"], "qc/other-name.json");
        assert_eq!(
            describe_other_members(&index),
            ["qc/other-name.json (other; MS:1003160 mzQC format)", "sample_metadata/sdrf.tsv (sdrf)"]
        );
    }
}
