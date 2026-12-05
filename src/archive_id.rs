//! The archive's own identifier: every archive this tool writes carries a fresh random UUID
//! (version 4), as `urn:uuid:<lowercase hyphenated>`, in a user parameter `archive UUID` of
//! `metadata.run.parameters`. It names this one archive, not its data and not its source: two
//! conversions of the same file get two UUIDs, and nothing makes it persistent (a copy keeps it,
//! a rewrite replaces it). Until the specification has a field for it (proposed: `metadata.id`),
//! the run's parameter list is where a reader finds it.
//!
//! A `.mzpeak` → `.mzpeak` rewrite (the filter lane, a plain repack included) is a new archive:
//! it gets a new UUID, and the input's is kept beside it as `derived from archive UUID`. An input
//! written before the identifier existed has none to name, and the link is left out.
//!
//! The mzML export writes neither parameter: the UUID identifies the archive, and an mzML is
//! another file (the export names the archive it came from as a source file, with its SHA-1).
//! Carried into the mzML, a reimport would bring a stale identity back; [`stamp`] replaces any
//! such parameter all the same, so an archive never holds two.
//!
//! `MZPC_ARCHIVE_UUID` fixes the UUID, for the test suite only: a test that compares two
//! conversions byte for byte, or checks a known value, sets it. It is not an option to give an
//! archive a chosen identity — a UUID that is not drawn at random is not unique.

use anyhow::{Context, Result};
use serde_json::{Value, json};

/// The parameter holding the archive's UUID.
pub const ARCHIVE_UUID: &str = "archive UUID";
/// The parameter holding the UUID of the archive a rewrite was made from.
pub const DERIVED_FROM: &str = "derived from archive UUID";
/// Test-only: a UUID every archive written by this process takes instead of a random one.
pub const TEST_ENV: &str = "MZPC_ARCHIVE_UUID";

/// A new archive URN: random (version 4), or the one `MZPC_ARCHIVE_UUID` fixes (tests only).
pub fn new_urn() -> Result<String> {
    let id = match std::env::var(TEST_ENV) {
        Ok(fixed) => {
            let text = fixed.trim();
            let text = text.strip_prefix("urn:uuid:").unwrap_or(text);
            uuid::Uuid::parse_str(text).with_context(|| format!("{TEST_ENV}={fixed} is not a UUID"))?
        }
        Err(_) => uuid::Uuid::new_v4(),
    };
    Ok(format!("urn:uuid:{}", id.hyphenated()))
}

/// Whether a parameter is one of the two this module writes (by name, without an accession).
fn is_identity(p: &Value) -> bool {
    p["accession"].is_null() && matches!(p["name"].as_str(), Some(ARCHIVE_UUID | DERIVED_FROM))
}

/// The same test on a parsed run parameter (the mzML export leaves these out).
pub fn is_identity_param(p: &mzpeak_prototyping::reader::ProductParameter) -> bool {
    p.accession.is_none() && matches!(p.name.as_str(), ARCHIVE_UUID | DERIVED_FROM)
}

/// The archive UUID a `metadata.run` block states, if any.
pub fn of_run(run: Option<&Value>) -> Option<String> {
    run?["parameters"].as_array()?.iter()
        .find(|p| p["accession"].is_null() && p["name"] == ARCHIVE_UUID)
        .and_then(|p| p["value"].as_str())
        .map(str::to_owned)
}

/// Write `urn` as the archive UUID into a `metadata.run` block (created when absent), and
/// `derived_from` as the derived-from link, replacing whatever identity parameters it held.
pub fn stamp(run: &mut Value, urn: &str, derived_from: Option<&str>) {
    if !run.is_object() {
        *run = json!({});
    }
    let params = run.as_object_mut().unwrap().entry("parameters").or_insert_with(|| json!([]));
    if !params.is_array() {
        *params = json!([]);
    }
    let list = params.as_array_mut().unwrap();
    list.retain(|p| !is_identity(p));
    list.push(json!({"name": ARCHIVE_UUID, "accession": null, "unit": null, "value": urn}));
    if let Some(from) = derived_from {
        list.push(json!({"name": DERIVED_FROM, "accession": null, "unit": null, "value": from}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_urn_is_a_lowercase_v4() {
        // Not under the test variable: this process may have it set.
        let urn = format!("urn:uuid:{}", uuid::Uuid::new_v4().hyphenated());
        let id = uuid::Uuid::parse_str(urn.strip_prefix("urn:uuid:").unwrap()).unwrap();
        assert_eq!(id.get_version_num(), 4);
        assert_eq!(urn, urn.to_lowercase());
        assert_eq!(urn.len(), 9 + 36);
    }

    #[test]
    fn stamp_replaces_and_links() {
        let mut run = json!({"id": "r", "parameters": [
            {"name": "Batch", "accession": null, "unit": null, "value": "1"},
            {"name": ARCHIVE_UUID, "accession": null, "unit": null, "value": "urn:uuid:old"},
            {"name": DERIVED_FROM, "accession": null, "unit": null, "value": "urn:uuid:older"},
        ]});
        assert_eq!(of_run(Some(&run)).as_deref(), Some("urn:uuid:old"));
        stamp(&mut run, "urn:uuid:new", Some("urn:uuid:old"));
        let names: Vec<_> = run["parameters"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Batch", ARCHIVE_UUID, DERIVED_FROM]);
        assert_eq!(of_run(Some(&run)).as_deref(), Some("urn:uuid:new"));
        assert_eq!(run["parameters"][2]["value"], "urn:uuid:old");
        assert_eq!(run["id"], "r");

        let mut empty = Value::Null;
        stamp(&mut empty, "urn:uuid:x", None);
        assert_eq!(empty["parameters"].as_array().unwrap().len(), 1);
        assert_eq!(of_run(Some(&json!({"id": "r"}))), None);
    }
}
