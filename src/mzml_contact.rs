//! The `<contact>` of an mzML or imzML `<fileDescription>` (`MS:1000586` name, `MS:1000590`
//! affiliation, `MS:1000587` address, `MS:1000588` URL, `MS:1000589` e-mail). mzdata's model has no
//! contact, so the reader drops it; through 0.17.0-rc.2 nothing of it reached the archive or an
//! export. Owner decision D11 (2026-10-01): dropped by default — a published archive would spread a
//! name, an e-mail and a street address with every copy — and carried under `--keep-contact`
//! ([`crate::keep_contact`]): into the archive's `file_description.contacts` (the spec's own slot,
//! `docs/archive/file_description.md`), into the direct mzML export, and from the index into the
//! export of an archive, each contact as the header states it, in order, every param kept.
//!
//! The spec revision of 2026-11-29 gives a contact `parameters` only (descendants of `MS:1000585`
//! contact attribute, user params beside them); Draft 6 had dedicated `contact_name` and
//! `contact_affiliation` fields, which the converter wrote from 0.19.0 through 0.19.4. An archive's
//! contact is now the header's params as stated; an older archive's dedicated fields are read back
//! as the params they came from ([`normalize`]), so its export and a filter rewrite of it carry
//! the contact in the current form.
//!
//! [`read`] takes the contacts from the header's text, as [`crate::imaging::read_file_content`]
//! takes the file content.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;
use anyhow::{bail, Context, Result};
use mzpeak_prototyping::reader::ProductParameter;
use quick_xml::events::Event;
use serde_json::{json, Value};

pub const NAME: &str = "MS:1000586";
pub const AFFILIATION: &str = "MS:1000590";
const CARRIER: &str = "mzPeak contact parameter";
const LEGACY_PARAMETERS: &str = "x-mzpeakconverter-legacy-contact-parameters";
const DEDICATED: [(&str, &str, &str); 2] = [
    ("contact_name", NAME, "contact name"),
    ("contact_affiliation", AFFILIATION, "contact affiliation"),
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Contact {
    pub params: Vec<ProductParameter>,
}

impl Contact {
    fn value_of(&self, accession: &str) -> Option<&str> {
        self.params.iter().find(|p| p.accession.as_deref() == Some(accession)).and_then(|p| p.value.as_str())
    }

    pub fn summary(&self) -> String {
        self.value_of(NAME).or_else(|| self.params.first().and_then(|p| p.value.as_str())).unwrap_or("(no value)").into()
    }

    /// The archive form: the params as stated, in order (the spec's parameters-only contact).
    pub fn index_json(&self) -> Value {
        json!({"parameters": self.params})
    }

    pub fn xml(&self, cvs: &[crate::mzml_header::Cv]) -> String {
        // mzML's ParamGroup sequence places controlled terms before user parameters.
        let (cv, users): (Vec<_>, Vec<_>) = self.params.iter()
            .map(|p| crate::mzml_run_params::parameter_xml(p, cvs, CARRIER))
            .partition(|p| p.starts_with("<cvParam "));
        let mut xml = String::from("      <contact>\n");
        for item in cv.into_iter().chain(users) {
            xml.push_str(&format!("        {item}\n"));
        }
        xml.push_str("      </contact>\n");
        xml
    }
}

/// Bring a stored contact to the spec's parameters-only form (2026-11-29 revision). An archive
/// written by 0.19.0 through 0.19.4 holds a contact's `MS:1000586` name and `MS:1000590`
/// affiliation in the Draft 6 fields `contact_name` / `contact_affiliation`, the param's other
/// attributes (a source's own label for the term) under `x-mzpeakconverter-legacy-contact-parameters`:
/// each field becomes its param again, first in the list as those archives read back, with the
/// attributes it came with, unless the list already holds that term with that value. A contact
/// already in the current form is left as it is; keys the converter does not own stay.
pub(crate) fn normalize(contact: &mut Value, i: usize) -> Result<()> {
    let Some(contact) = contact.as_object_mut() else { bail!("file_description.contacts[{i}] must be an object") };
    let mut legacy = match contact.remove(LEGACY_PARAMETERS) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items,
        Some(_) => bail!("file_description.contacts[{i}].{LEGACY_PARAMETERS} must be an array"),
    };
    let mut restored = Vec::new();
    for (field, accession, canonical_name) in DEDICATED {
        let text = match contact.remove(field) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => text,
            Some(_) => bail!("file_description.contacts[{i}].{field} must be a string"),
        };
        let mut param = json!({"name": canonical_name, "accession": accession, "unit": null, "value": text});
        if let Some(at) = legacy.iter().position(|p| p.get("field").and_then(Value::as_str) == Some(field)) {
            if let Some(attributes) = legacy.remove(at).get("attributes").and_then(Value::as_object) {
                for (key, value) in attributes {
                    param[key] = value.clone();
                }
            }
        }
        restored.push(param);
    }
    if !legacy.is_empty() {
        contact.insert(LEGACY_PARAMETERS.into(), Value::Array(legacy));
    }
    let parameters = contact.entry("parameters").or_insert_with(|| Value::Array(Vec::new()));
    let Some(parameters) = parameters.as_array_mut() else {
        bail!("file_description.contacts[{i}].parameters must be an array");
    };
    restored.retain(|r| !parameters.iter().any(|p| p.get("accession") == r.get("accession") && p.get("value") == r.get("value")));
    parameters.splice(0..0, restored);
    Ok(())
}

pub fn read(path: &Path) -> Result<Vec<Contact>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    read_from(std::io::BufReader::new(file))
}

fn read_param(e: &quick_xml::events::BytesStart<'_>, controlled: bool) -> ProductParameter {
    let p = crate::mzml_products::read_parameter(e, controlled);
    if p.accession.is_none() && p.unit.is_none() && p.name == CARRIER {
        if let Some(original) = p.value.as_str().and_then(|s| serde_json::from_str(s).ok()) {
            return original;
        }
    }
    p
}

pub fn read_from(input: impl BufRead) -> Result<Vec<Contact>> {
    enum Entry { Param(ProductParameter), Group(String) }
    let mut reader = quick_xml::Reader::from_reader(input);
    let mut buf = Vec::new();
    let mut contacts: Vec<Vec<Entry>> = Vec::new();
    let mut active_contact = false;
    let mut group = None;
    let mut groups: HashMap<String, Vec<ProductParameter>> = HashMap::new();
    let mut has_refs = false;
    loop {
        let event = reader.read_event_into(&mut buf).context("parsing contacts in the mzML header")?;
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let empty = matches!(event, Event::Empty(_));
                match e.local_name().as_ref() {
                    b"sampleList" | b"softwareList" | b"run" => break,
                    b"contact" => {
                        contacts.push(Vec::new());
                        active_contact = !empty;
                    }
                    b"referenceableParamGroupRef" if active_contact => {
                        let id = crate::mzml_refs::value(e, b"ref").context("a contact parameter group has no ref")?;
                        contacts.last_mut().unwrap().push(Entry::Group(id));
                        has_refs = true;
                    }
                    b"referenceableParamGroup" => {
                        if let Some(id) = crate::mzml_refs::value(e, b"id") {
                            groups.entry(id.clone()).or_default();
                            group = (!empty).then_some(id);
                        }
                    }
                    b"cvParam" | b"userParam" if active_contact || group.is_some() => {
                        let param = read_param(e, e.local_name().as_ref() == b"cvParam");
                        if active_contact {
                            contacts.last_mut().unwrap().push(Entry::Param(param));
                        } else if let Some(id) = &group {
                            groups.get_mut(id).unwrap().push(param);
                        }
                    }
                    _ => {}
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                b"contact" => active_contact = false,
                b"fileDescription" if !has_refs => break,
                b"referenceableParamGroup" => group = None,
                b"referenceableParamGroupList" => break,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    contacts.into_iter().map(|entries| {
        let mut params = Vec::new();
        for entry in entries {
            match entry {
                Entry::Param(p) => params.push(p),
                Entry::Group(id) => params.extend(groups.get(&id).with_context(|| format!("contact references absent parameter group {id:?}"))?.iter().cloned()),
            }
        }
        Ok(Contact { params })
    }).collect()
}

/// The contacts an archive's index states, in either stored form ([`normalize`]).
pub fn from_index(file_description: Option<&Value>) -> Result<Vec<Contact>> {
    let Some(list) = file_description.and_then(|fd| fd.get("contacts")) else { return Ok(Vec::new()) };
    list.as_array().context("file_description.contacts must be an array")?.iter().enumerate().map(|(i, c)| {
        let mut c = c.clone();
        normalize(&mut c, i)?;
        let mut params = Vec::new();
        if let Some(items) = c.get("parameters") {
            for p in items.as_array().context("contact parameters must be an array")? {
                params.push(serde_json::from_value::<ProductParameter>(p.clone()).context("invalid contact parameter")?);
            }
        }
        Ok(Contact { params })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mzML xmlns="http://psi.hupo.org/ms/mzml" version="1.1">
  <cvList count="1"><cv id="MS" fullName="x" URI="y"/></cvList>
  <fileDescription>
    <fileContent><cvParam cvRef="MS" accession="MS:1000579" name="MS1 spectrum" value=""/></fileContent>
    <sourceFileList count="1"><sourceFile id="sf1" name="a.raw" location="file://"><cvParam cvRef="MS" accession="MS:1000563" name="Thermo RAW file" value=""/></sourceFile></sourceFileList>
    <contact>
      <cvParam cvRef="MS" accession="MS:1000586" name="contact name" value="Thorsten Schramm"/>
      <cvParam cvRef="MS" accession="MS:1000590" name="contact organization" value="Institut f&#252;r Anorganische &amp; Analytische Chemie"/>
      <cvParam cvRef="MS" accession="MS:1000587" name="contact address" value="Schubertstra&#223;e 60"/>
      <cvParam cvRef="MS" accession="MS:1000589" name="contact email" value="a@b.de"/>
      <userParam name="role" value="PI"/>
    </contact>
    <contact><cvParam cvRef="MS" accession="MS:1000586" name="contact name" value="Second One"/><cvParam cvRef="MS" accession="MS:1000590" name="contact affiliation" value="JLU"/></contact>
  </fileDescription>
  <referenceableParamGroupList count="0"/>
  <run id="r"><spectrumList count="0"/></run>
</mzML>"#;

    /// Both contacts, params in order and decoded, the user param included; the archive form names
    /// the two the spec singles out and keeps every param; the XML form escapes again.
    #[test]
    fn contacts_are_read_as_stated_and_carried_in_both_forms() {
        let contacts = read_from(HEADER.as_bytes()).unwrap();
        assert_eq!(contacts.len(), 2, "{contacts:#?}");
        let first = &contacts[0];
        assert_eq!(first.params.len(), 5);
        assert_eq!(first.value_of(NAME), Some("Thorsten Schramm"));
        assert_eq!(first.value_of(AFFILIATION), Some("Institut für Anorganische & Analytische Chemie"));
        assert_eq!(first.params[4], ProductParameter { unit: None, accession: None, name: "role".into(), value: "PI".into() });
        assert_eq!(first.summary(), "Thorsten Schramm");

        // The archive form: the params as stated, in order (parameters only, spec revision 2026-11-29).
        let json = first.index_json();
        assert!(json.get("contact_name").is_none() && json.get("contact_affiliation").is_none(), "{json:#}");
        let params = json["parameters"].as_array().unwrap();
        assert_eq!(params.len(), 5, "{json:#}");
        assert_eq!((params[0]["accession"].as_str(), params[0]["value"].as_str()), (Some("MS:1000586"), Some("Thorsten Schramm")));
        assert_eq!((params[1]["accession"].as_str(), params[1]["name"].as_str()), (Some("MS:1000590"), Some("contact organization")));
        assert_eq!((params[2]["accession"].as_str(), params[2]["value"].as_str()), (Some("MS:1000587"), Some("Schubertstraße 60")));
        assert_eq!((params[4].get("accession").and_then(|a| a.as_str()), params[4]["name"].as_str()), (None, Some("role")), "{:#}", params[4]);

        // Back from the index as it was, and the XML as the header states it.
        let fd = serde_json::json!({"contents": [], "source_files": [], "contacts": contacts.iter().map(Contact::index_json).collect::<Vec<_>>()});
        let back = from_index(Some(&fd)).unwrap();
        for (i, restored) in back.iter().enumerate() { assert_eq!(restored.index_json(), fd["contacts"][i]); }
        assert!(from_index(Some(&serde_json::json!({"contents": []}))).unwrap().is_empty() && from_index(None).unwrap().is_empty());
        let xml = first.xml(&[]);
        assert!(xml.starts_with("      <contact>\n        <cvParam cvRef=\"MS\" accession=\"MS:1000586\" name=\"contact name\" value=\"Thorsten Schramm\"/>\n"), "{xml}");
        assert!(xml.contains("value=\"Institut für Anorganische &amp; Analytische Chemie\"") && xml.contains("<userParam name=\"role\" value=\"PI\"/>") && xml.ends_with("      </contact>\n"), "{xml}");
    }

    #[test]
    fn grouped_contact_resolves_and_preserves_unit_and_typed_parameters() {
        let xml = r#"<mzML><fileDescription><contact><referenceableParamGroupRef ref="contact"/></contact></fileDescription>
        <referenceableParamGroupList><referenceableParamGroup id="contact">
        <cvParam cvRef="MS" accession="MS:1000586" name="contact name" value="42"/>
        <userParam name="duration" value="4" type="xsd:int" unitAccession="UO:0000010"/>
        </referenceableParamGroup></referenceableParamGroupList></mzML>"#;
        let contact = read_from(xml.as_bytes()).unwrap().remove(0);
        let stored = contact.index_json();
        assert!(stored.get("contact_name").is_none());
        assert_eq!((stored["parameters"][0]["accession"].as_str(), stored["parameters"][0]["value"].as_str()), (Some(NAME), Some("42")));
        assert_eq!(stored["parameters"][1]["value"], 4);
        assert_eq!(stored["parameters"][1]["unit"], "UO:0000010");
        let export = contact.xml(&[]);
        assert!(export.contains(r#"accession="MS:1000586" name="contact name" value="42""#));
        let reread = read_from(export.as_bytes()).unwrap().remove(0);
        assert_eq!(reread.index_json(), stored);
        assert!(read_from(xml.replace(r#"ref="contact""#, r#"ref="absent""#).as_bytes()).is_err());
    }

    /// An archive of 0.19.0-0.19.4 holds the name and affiliation in Draft 6's dedicated fields:
    /// read back as their params, first, with the source's own label, once; a value the list
    /// already holds is not repeated, and a conflicting one is kept beside it.
    #[test]
    fn legacy_dedicated_fields_read_back_as_their_params() {
        let item = json!({"contact_name":"Name", "contact_affiliation":"Lab",
            "parameters":[{"accession":NAME,"name":"contact name","value":"Name"},
                {"accession":"LAB:alpha","name":"laboratory role","unit":"LAB:hours","value":[1,2]}],
            LEGACY_PARAMETERS: [{"field":"contact_affiliation","attributes":{"name":"Institut"}}]});
        let as_contact = |item: &Value| from_index(Some(&json!({"contacts":[item]}))).unwrap().remove(0);
        let c = as_contact(&item);
        assert_eq!(c.params.len(), 3, "{c:#?}");
        let stored = c.index_json();
        assert_eq!(stored, json!({"parameters":[
            {"accession":AFFILIATION,"name":"Institut","unit":null,"value":"Lab"},
            {"accession":NAME,"name":"contact name","unit":null,"value":"Name"},
            {"accession":"LAB:alpha","name":"laboratory role","unit":"LAB:hours","value":[1,2]}]}));
        let xml = c.xml(&[]);
        assert_eq!(read_from(xml.as_bytes()).unwrap()[0].index_json(), stored);
        let mut conflicting = item.clone();
        conflicting["parameters"][0]["value"] = "Different".into();
        let c = as_contact(&conflicting);
        assert_eq!(c.params.iter().filter(|p| p.accession.as_deref() == Some(NAME)).count(), 2, "{c:#?}");
        let mut malformed = item.clone();
        malformed["contact_name"] = json!(17);
        assert!(from_index(Some(&json!({"contacts":[malformed]}))).unwrap_err().to_string().contains("must be a string"));
    }

    #[test]
    fn localized_source_cv_label_round_trips_with_its_scalar_qualifier() {
        let source = r#"<mzML><fileDescription><contact>
            <cvParam cvRef="MS" accession="MS:1000586" name="Nom du contact" value="E. Auteur"/>
            <userParam name="Rôle" value="Correspondant"/>
            </contact></fileDescription></mzML>"#;
        let contact = read_from(source.as_bytes()).unwrap().remove(0);
        let stored = contact.index_json();
        assert_eq!(stored["parameters"].as_array().unwrap().len(), 2);
        assert_eq!((stored["parameters"][0]["name"].as_str(), stored["parameters"][0]["value"].as_str()), (Some("Nom du contact"), Some("E. Auteur")));
        assert!(stored.get(LEGACY_PARAMETERS).is_none());
        assert_eq!(stored.to_string().matches("E. Auteur").count(), 1);
        let out = from_index(Some(&json!({"contacts":[stored]}))).unwrap()[0].xml(&[]);
        assert!(out.contains(r#"accession="MS:1000586" name="Nom du contact" value="E. Auteur""#), "{out}");
        assert!(out.contains(r#"<userParam name="Rôle" value="Correspondant"/>"#), "{out}");
        assert_eq!(read_from(out.as_bytes()).unwrap()[0].index_json(), stored);
    }

    /// A header without a contact, and one whose text ends before the file description does.
    #[test]
    fn a_header_without_a_contact_gives_none() {
        let none = HEADER.replace(&HEADER[HEADER.find("    <contact>").unwrap()..HEADER.find("  </fileDescription>").unwrap()], "");
        assert!(read_from(none.as_bytes()).unwrap().is_empty());
        assert!(read_from(&HEADER.as_bytes()[..HEADER.find("<fileDescription>").unwrap()]).unwrap().is_empty());
    }
}
