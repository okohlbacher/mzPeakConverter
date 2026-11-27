//! DELIBERATE DEVIATION (mzPeakConverter, Draft 6 audit #3): `metadata.cv_list` declares every CV
//! prefix the archive uses anywhere, each with a `uri` and `version` (conformance.md §Conformant
//! archive / writer). Through 0.18 only the run-metadata JSON was searched for prefixes, so a CURIE
//! in a Parquet row, an auxiliary array or an array index went undeclared, and a prefix with no
//! pinned release was skipped without a word.
//!
//! [`CvUsage`] collects the prefixes of CURIE-valued strings: JSON keys and Parquet leaves named in
//! [`is_curie_leaf`], plus the term-marker columns a column mapping names. Free text (`name`, `value`,
//! ids) is never read as a CURIE. [`reconcile`] then completes a `cv_list`: a prefix the list lacks
//! gets this crate's pinned release, and one with neither is refused with the place it was seen.
//! The cost is bounded by the CURIE columns: the writer scans its metadata tables in memory, and an
//! archive's Parquet member is read for its footer and its CURIE leaves only.

use std::collections::{BTreeMap, HashSet};

use arrow::array::{Array, AsArray, RecordBatch, StructArray};
use arrow::datatypes::DataType;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::file::reader::ChunkReader;
use serde_json::{Value, json};

use crate::param::{ControlledVocabularyEntry, MZP_CV_PREFIX, mzp_cv_entry};

/// Leaf and JSON key names whose string values are CURIEs wherever they occur.
const CURIE_NAMES: [&str; 8] =
    ["accession", "unit", "data_type", "array_type", "compression", "chunk_encoding", "transform", "grid_type"];

/// Is a leaf (or JSON key) with this name CURIE-valued? `marked` holds the leaf names of the term
/// marker columns of the table at hand (from its column mapping).
pub fn is_curie_leaf(name: &str, marked: &HashSet<String>) -> bool {
    CURIE_NAMES.contains(&name) || name.ends_with("_unit") || marked.contains(name)
}

/// The prefix of a CURIE `PREFIX:local` (`MS:1000511`, `NCBITaxon:9606`), or `None` for a string of
/// another shape (a URL, a column path, free text).
pub fn curie_prefix(s: &str) -> Option<&str> {
    let (prefix, local) = s.split_once(':')?;
    let mut head = prefix.chars();
    let ok = head.next()?.is_ascii_alphabetic()
        && head.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !local.is_empty()
        && local.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    ok.then_some(prefix)
}

/// The leaf names of a column mapping's term-marker columns (the JSON `column_mapping` of a
/// `files[]` entry, or the writer's own serialised mapping).
pub fn term_marker_leaves(column_mapping: &Value) -> HashSet<String> {
    column_mapping
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["term_marker"] == true)
        .filter_map(|c| c["path"].as_str().and_then(|path| path.rsplit('.').next()).or_else(|| c["path"].as_array()?.last()?.as_str()).map(str::to_owned))
        .collect()
}

/// Every CV prefix used, each with the first place it was seen (for a refusal).
#[derive(Debug, Default, Clone)]
pub struct CvUsage(BTreeMap<String, String>);

impl CvUsage {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn prefixes(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    fn note(&mut self, value: &str, at: &str, leaf: &str) {
        if let Some(prefix) = curie_prefix(value) {
            if !self.0.contains_key(prefix) {
                self.0.insert(prefix.to_owned(), format!("{at} `{leaf}` = {value}"));
            }
        }
    }

    pub fn extend(&mut self, other: CvUsage) {
        for (prefix, at) in other.0 {
            self.0.entry(prefix).or_insert(at);
        }
    }

    /// The CURIE-valued keys of a JSON document (run metadata, an index, an array index).
    pub fn json(&mut self, value: &Value, at: &str) {
        match value {
            Value::Object(object) => {
                for (key, child) in object {
                    match child {
                        Value::String(s) if is_curie_leaf(key, &HashSet::new()) => self.note(s, at, key),
                        _ => self.json(child, at),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.json(item, at)),
            _ => {}
        }
    }

    /// The CURIE leaves of an Arrow array, at any depth of structs and lists. `all` takes every
    /// string leaf (a batch already projected to CURIE leaves).
    pub fn array(&mut self, array: &dyn Array, leaf: &str, at: &str, marked: &HashSet<String>, all: bool) {
        match array.data_type() {
            DataType::Struct(_) => {
                let s = array.as_struct();
                for (field, child) in s.fields().iter().zip(s.columns()) {
                    self.array(child.as_ref(), field.name(), at, marked, all);
                }
            }
            DataType::List(_) => self.array(array.as_list::<i32>().values().as_ref(), leaf, at, marked, all),
            DataType::LargeList(_) => self.array(array.as_list::<i64>().values().as_ref(), leaf, at, marked, all),
            DataType::FixedSizeList(..) => self.array(array.as_fixed_size_list().values().as_ref(), leaf, at, marked, all),
            DataType::Dictionary(..) => self.array(array.as_any_dictionary().values().as_ref(), leaf, at, marked, all),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View if all || is_curie_leaf(leaf, marked) => {
                let values: Box<dyn Iterator<Item = &str>> = match array.data_type() {
                    DataType::Utf8 => Box::new(array.as_string::<i32>().iter().flatten()),
                    DataType::LargeUtf8 => Box::new(array.as_string::<i64>().iter().flatten()),
                    _ => Box::new(array.as_string_view().iter().flatten()),
                };
                // Runs of one term (a column of `MS:1000127`) are noted once.
                let mut last = None;
                for s in values {
                    if last != Some(s) {
                        self.note(s, at, leaf);
                        last = Some(s);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn batch(&mut self, batch: &RecordBatch, at: &str, marked: &HashSet<String>) {
        self.array(&StructArray::from(batch.clone()), "", at, marked, false);
    }

    /// A Parquet file: the JSON values of its footer key-value metadata, and its CURIE leaves —
    /// only those columns are decoded, so a signal facet costs its footer and its `chunk_encoding`.
    pub fn parquet<R: ChunkReader + 'static>(&mut self, reader: R, at: &str, marked: &HashSet<String>) -> parquet::errors::Result<()> {
        let builder = ParquetRecordBatchReaderBuilder::try_new(reader)?;
        let metadata = builder.metadata().clone();
        for kv in metadata.file_metadata().key_value_metadata().into_iter().flatten() {
            let Some(text) = kv.value.as_deref().filter(|v| v.starts_with(['{', '['])) else { continue };
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                self.json(&value, &format!("{at} footer `{}`", kv.key));
            }
        }
        let schema = metadata.file_metadata().schema_descr();
        let leaves: Vec<usize> = schema
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, c)| c.physical_type() == parquet::basic::Type::BYTE_ARRAY && is_curie_leaf(c.name(), marked))
            .map(|(i, _)| i)
            .collect();
        if leaves.is_empty() {
            return Ok(());
        }
        let mask = ProjectionMask::leaves(schema, leaves);
        for batch in builder.with_projection(mask).build()? {
            self.array(&StructArray::from(batch?), "", at, marked, true);
        }
        Ok(())
    }
}

/// This crate's fixed release of a vocabulary, for the prefixes it knows.
pub fn pinned_cv_entry(prefix: &str) -> Option<ControlledVocabularyEntry> {
    use mzdata::params::ControlledVocabulary as CV;
    // Older ProteomeXchange mzML files often declare these ontologies as "unknown"
    // using an obsolete URL. Both releases identify their date in their OBO header.
    if prefix == "GO" {
        return Some(ControlledVocabularyEntry::new(
            "GO", "Gene Ontology", "https://release.geneontology.org/2025-07-22/ontology/go.obo",
            Some("2025-07-22"),
        ));
    }
    if prefix == "PATO" {
        return Some(ControlledVocabularyEntry::new(
            "PATO", "Phenotype and Trait Ontology",
            "https://raw.githubusercontent.com/pato-ontology/pato/v2025-05-14/pato.obo",
            Some("2025-05-14"),
        ));
    }
    if prefix == MZP_CV_PREFIX {
        return Some(mzp_cv_entry());
    }
    [CV::MS, CV::UO, CV::IMS, CV::EFO, CV::OBI, CV::HANCESTRO, CV::BFO, CV::NCIT, CV::BTO, CV::PRIDE]
        .into_iter()
        .find(|cv| cv.prefix() == prefix)
        .map(Into::into)
}

fn stated(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}

/// Reject explicitly floating URI components or placeholder versions. Other ontologies
/// can identify releases with opaque handles, so no particular URI layout is required.
fn identifies_release(cv: &Value) -> bool {
    if !stated(&cv["uri"]) || !stated(&cv["version"]) {
        return false;
    }
    let version = cv["version"].as_str().unwrap().trim().to_ascii_lowercase();
    let uri = cv["uri"].as_str().unwrap();
    !matches!(version.as_str(), "unknown" | "unspecified" | "latest" | "current" | "n/a" | "none")
        && !uri.split('/').any(|part| matches!(part, "master" | "main" | "latest" | "HEAD"))
}

/// Complete `cvs` (a `cv_list`) for every prefix in `usage`. A prefix already declared with a `uri`
/// and `version` keeps its entry (a source's own release of a vocabulary this crate does not know is
/// retained so); one missing or incomplete gets the pinned release. A prefix with neither is an
/// error naming each such prefix and where it was used: the archive would not be conformant.
pub fn reconcile(cvs: &mut Vec<Value>, usage: &CvUsage) -> Result<(), String> {
    // Normalize known unpinned declarations even when no term from that source CV
    // was retained. Never replace an extension vocabulary's stated fixed release.
    for cv in cvs.iter_mut().filter(|cv| !identifies_release(cv)) {
        if let Some(entry) = cv["id"].as_str().and_then(pinned_cv_entry) {
            *cv = json!(entry);
        }
    }
    let mut refused = Vec::new();
    for (prefix, at) in &usage.0 {
        let declared = cvs.iter().position(|cv| cv["id"] == prefix.as_str());
        if declared.is_some_and(|i| identifies_release(&cvs[i])) {
            continue;
        }
        match (pinned_cv_entry(prefix), declared) {
            (Some(entry), Some(i)) => cvs[i] = json!(entry),
            (Some(entry), None) => cvs.push(json!(entry)),
            (None, Some(_)) => refused.push(format!("`{prefix}` (used at {at}) is declared without an identifiable fixed release and matching version")),
            (None, None) => refused.push(format!("`{prefix}` (used at {at}) is not declared, and no fixed release of it is known")),
        }
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "cv_list cannot declare every CV prefix the archive uses ({}); refusing to write a non-conformant archive",
            refused.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_are_read_from_curie_values_only() {
        assert_eq!(curie_prefix("MS:1000511"), Some("MS"));
        assert_eq!(curie_prefix("NCBITaxon:9606"), Some("NCBITaxon"));
        assert_eq!(curie_prefix("http://purl.obolibrary.org/obo/ms.obo"), None);
        assert_eq!(curie_prefix("spectrum.time_unit"), None);
        assert_eq!(curie_prefix("scan=1"), None);
        let mut usage = CvUsage::default();
        usage.json(&json!({"parameters": [{"name": "a:1", "value": "B:2", "accession": "XLMOD:00001", "unit": "UO:0000031"}]}), "t");
        assert_eq!(usage.prefixes().collect::<Vec<_>>(), ["UO", "XLMOD"]);
    }

    #[test]
    fn source_placeholders_and_floating_branches_do_not_become_release_pins() {
        let mut usage = CvUsage::default();
        usage.json(&json!({"accession": "GO:0005575"}), "sample");
        let mut cvs: Vec<Value> = ["GO", "PATO", "BTO"].iter().map(|id|
            json!({"id": id, "uri":"https://example.org/ontology", "version":"unknown"})).collect();
        reconcile(&mut cvs, &usage).unwrap();
        assert!(cvs.iter().all(identifies_release));
        assert_eq!(cvs[0]["version"], "2025-07-22");
        usage.json(&json!({"accession":"XTEST:123"}), "parameter");
        cvs.push(json!({"id":"XTEST","uri":"https://raw.githubusercontent.com/org/repo/main/vocab.obo","version":"1.0"}));
        assert!(reconcile(&mut cvs, &usage).unwrap_err().contains("XTEST"));
    }

    #[test]
    fn reconcile_pins_known_keeps_declared_and_refuses_the_rest() {
        let mut usage = CvUsage::default();
        usage.json(&json!({"accession": "BTO:0000759"}), "a");
        usage.json(&json!({"accession": "CHMO:0000470"}), "b");
        let declared = json!({"id": "CHMO", "full_name": "Chemical Methods Ontology", "uri": "http://purl.obolibrary.org/obo/chmo/releases/2022-04-19/chmo.owl", "version": "2022-04-19"});
        let mut cvs = vec![declared.clone()];
        reconcile(&mut cvs, &usage).unwrap();
        assert_eq!(cvs[0], declared);
        assert_eq!(cvs[1]["id"], "BTO");
        assert!(stated(&cvs[1]["version"]));

        let mut bare = vec![json!({"id": "CHMO", "uri": "", "version": null})];
        let err = reconcile(&mut bare, &usage).unwrap_err();
        assert!(err.contains("`CHMO` (used at b `accession` = CHMO:0000470)"), "{err}");
        let err = reconcile(&mut Vec::new(), &usage).unwrap_err();
        assert!(err.contains("`CHMO`") && err.contains("not declared") && !err.contains("`BTO`"), "{err}");
    }
}
