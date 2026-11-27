//! The `<contact>` of an mzML or imzML `<fileDescription>` (`MS:1000586` name, `MS:1000590`
//! affiliation, `MS:1000587` address, `MS:1000588` URL, `MS:1000589` e-mail). mzdata's model has no
//! contact, so the reader drops it; through 0.17.0-rc.2 nothing of it reached the archive or an
//! export. Owner decision D11 (2026-10-01): dropped by default — a published archive would spread a
//! name, an e-mail and a street address with every copy — and carried under `--keep-contact`
//! ([`crate::keep_contact`]): into the archive's `file_description.contacts` (the spec's own slot,
//! `docs/archive/file_description.md`: `contact_name`, `contact_affiliation`, `parameters`), into
//! the direct mzML export, and from the index into the export of an archive, each contact as the
//! header states it, in order, every param kept.
//!
//! [`read`] takes the contacts from the header's text, as [`crate::imaging::read_file_content`]
//! takes the file content. The two dedicated fields and the remaining parameters are restored
//! to one mzML contact on export.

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

    pub fn index_json(&self, i: usize) -> Result<Value> {
        let mut record = json!({"parameters": self.params});
        normalize(&mut record, i)?;
        Ok(record)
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

/// Draft 6 requires dedicated name and affiliation fields. Refuse conflicting data that
/// cannot be represented in one string. Legacy archives and new mzML imports use the same rule.
pub(crate) fn normalize(contact: &mut Value, i: usize) -> Result<()> {
    let Some(contact) = contact.as_object_mut() else { anyhow::bail!("file_description.contacts[{i}] must be an object") };
    let mut preserved = Vec::new();
    for (field, accession, canonical_name) in DEDICATED {
        let mut dedicated = match contact.get(field) {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => bail!("file_description.contacts[{i}].{field} must be a string"),
        };
        let parameters = contact.entry("parameters").or_insert_with(|| Value::Array(Vec::new()));
        let Some(parameters) = parameters.as_array_mut() else {
            bail!("file_description.contacts[{i}].parameters must be an array");
        };
        let is_special = |param: &Value| param.get("accession").and_then(Value::as_str) == Some(accession);
        for param in parameters.iter().filter(|param| is_special(param)) {
            let Some(value) = param.get("value").and_then(Value::as_str) else {
                bail!("file_description.contacts[{i}] {accession} cannot be represented as {field}: expected a string value");
            };
            let attributes = param.as_object().expect("an accession is an object property");
            if param.get("unit").is_some_and(|unit| !unit.is_null()) {
                bail!("file_description.contacts[{i}] {accession} cannot be represented as {field}: has a defined unit");
            }
            let extra: serde_json::Map<String, Value> = attributes.iter().filter(|(key, value)| {
                match key.as_str() {
                    "accession" | "value" | "unit" => false,
                    "name" => !value.is_null() && value.as_str() != Some(canonical_name),
                    _ => true,
                }
            }).map(|(key, value)| (key.clone(), value.clone())).collect();
            if !extra.is_empty() {
                preserved.push(json!({"field": field, "attributes": extra}));
            }
            if let Some(existing) = &dedicated {
                if existing != value {
                    bail!("file_description.contacts[{i}] has conflicting values for {field} ({accession})");
                }
            } else {
                dedicated = Some(value.to_owned());
            }
        }
        parameters.retain(|param| !is_special(param));
        if let Some(value) = dedicated {
            contact.insert(field.into(), Value::String(value));
        } else {
            contact.remove(field);
        }
    }
    if !preserved.is_empty() {
        let extension = contact.entry(LEGACY_PARAMETERS).or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut().with_context(|| format!("file_description.contacts[{i}].{LEGACY_PARAMETERS} must be an array to preserve legacy parameters"))?;
        for param in preserved {
            if !extension.contains(&param) {
                extension.push(param);
            }
        }
    }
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

pub fn from_index(file_description: Option<&Value>) -> Result<Vec<Contact>> {
    let Some(list) = file_description.and_then(|fd| fd.get("contacts")) else { return Ok(Vec::new()) };
    list.as_array().context("file_description.contacts must be an array")?.iter().map(|c| {
        let mut params = Vec::new();
        if let Some(items) = c.get("parameters") {
            for p in items.as_array().context("contact parameters must be an array")? {
                params.push(serde_json::from_value::<ProductParameter>(p.clone()).context("invalid contact parameter")?);
            }
        }
        let mut dedicated = Vec::new();
        for (key, accession, canonical_name) in DEDICATED {
            if let Some(value) = c.get(key).filter(|v| !v.is_null()) {
                let text = value.as_str().with_context(|| format!("contact {key} must be a string"))?;
                if !params.iter().any(|p| p.accession.as_deref() == Some(accession) && p.value.as_str() == Some(text)) {
                    let name = c.get(LEGACY_PARAMETERS).and_then(Value::as_array).into_iter().flatten()
                        .filter(|p| p["field"].as_str() == Some(key))
                        .find_map(|p| p["attributes"]["name"].as_str())
                        .unwrap_or(canonical_name);
                    dedicated.push(ProductParameter { name: name.into(), accession: Some(accession.into()), unit: None, value: value.clone() });
                }
            }
        }
        dedicated.extend(params);
        Ok(Contact { params: dedicated })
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

        let json = first.index_json(0).unwrap();
        assert_eq!(json["contact_name"], "Thorsten Schramm");
        assert_eq!(json["contact_affiliation"], "Institut für Anorganische & Analytische Chemie");
        let params = json["parameters"].as_array().unwrap();
        assert_eq!(params.len(), 3, "{json:#}");
        assert_eq!((params[0]["accession"].as_str(), params[0]["value"].as_str()), (Some("MS:1000587"), Some("Schubertstraße 60")));
        assert_eq!((params[2].get("accession").and_then(|a| a.as_str()), params[2]["name"].as_str()), (None, Some("role")), "{:#}", params[2]);

        // Back from the index as it was, and the XML as the header states it.
        let fd = serde_json::json!({"contents": [], "source_files": [], "contacts": contacts.iter().enumerate().map(|(i,c)| c.index_json(i).unwrap()).collect::<Vec<_>>()});
        let back = from_index(Some(&fd)).unwrap();
        for (i, restored) in back.iter().enumerate() { assert_eq!(restored.index_json(i).unwrap(), fd["contacts"][i]); }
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
        let stored = contact.index_json(0).unwrap();
        assert_eq!(stored["contact_name"], "42");
        assert!(stored.get("contact_affiliation").is_none());
        assert_eq!(stored["parameters"][0]["value"], 4);
        assert_eq!(stored["parameters"][0]["unit"], "UO:0000010");
        let export = contact.xml(&[]);
        assert!(export.contains(r#"accession="MS:1000586" name="contact name" value="42""#));
        let reread = read_from(export.as_bytes()).unwrap().remove(0);
        assert_eq!(reread.index_json(0).unwrap(), stored);
        assert!(read_from(xml.replace(r#"ref="contact""#, r#"ref="absent""#).as_bytes()).is_err());
    }

    #[test]
    fn legacy_dedicated_and_repeated_fields_restore_once_and_conflicts_are_reported() {
        let mut item = json!({"contact_name":"Name","parameters":[{"accession":NAME,"name":"contact name","value":"Name"},
            {"accession":"LAB:alpha","name":"laboratory role","unit":"LAB:hours","value":[1,2]}]});
        let as_contact = |item: &Value| from_index(Some(&json!({"contacts":[item]}))).unwrap().remove(0);
        let c = as_contact(&item);
        assert_eq!(c.params.len(), 2);
        let stored = c.index_json(0).unwrap();
        assert_eq!(stored["parameters"][0]["accession"], "LAB:alpha");
        let xml = c.xml(&[]);
        assert_eq!(read_from(xml.as_bytes()).unwrap()[0].index_json(0).unwrap(), stored);
        item["parameters"][0]["value"] = "Different".into();
        assert!(as_contact(&item).index_json(0).unwrap_err().to_string().contains("conflicting"));
    }

    #[test]
    fn localized_source_cv_label_round_trips_with_its_scalar_qualifier() {
        let source = r#"<mzML><fileDescription><contact>
            <cvParam cvRef="MS" accession="MS:1000586" name="Nom du contact" value="E. Auteur"/>
            <userParam name="Rôle" value="Correspondant"/>
            </contact></fileDescription></mzML>"#;
        let contact = read_from(source.as_bytes()).unwrap().remove(0);
        let stored = contact.index_json(0).unwrap();
        assert_eq!(stored["contact_name"], "E. Auteur");
        assert_eq!(stored["parameters"].as_array().unwrap().len(), 1);
        assert_eq!(stored[LEGACY_PARAMETERS], json!([{"field":"contact_name",
            "attributes":{"name":"Nom du contact"}}]));
        let serialized = stored.to_string();
        assert!(!serialized.contains(NAME));
        assert_eq!(serialized.matches("E. Auteur").count(), 1);
        let out = from_index(Some(&json!({"contacts":[stored]}))).unwrap()[0].xml(&[]);
        assert!(out.contains(r#"accession="MS:1000586" name="Nom du contact" value="E. Auteur""#), "{out}");
        assert!(out.contains(r#"<userParam name="Rôle" value="Correspondant"/>"#), "{out}");
        assert_eq!(read_from(out.as_bytes()).unwrap()[0].index_json(0).unwrap(), stored);
    }

    /// A header without a contact, and one whose text ends before the file description does.
    #[test]
    fn a_header_without_a_contact_gives_none() {
        let none = HEADER.replace(&HEADER[HEADER.find("    <contact>").unwrap()..HEADER.find("  </fileDescription>").unwrap()], "");
        assert!(read_from(none.as_bytes()).unwrap().is_empty());
        assert!(read_from(&HEADER.as_bytes()[..HEADER.find("<fileDescription>").unwrap()]).unwrap().is_empty());
    }
}
