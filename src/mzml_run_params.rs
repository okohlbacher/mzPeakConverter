//! Run-scoped parameters have no mzdata slot. Capture only the run's leading parameter group
//! and splice it into the output header before the spectrum/chromatogram lists.

use mzdata::params::Unit;
use mzpeak_prototyping::reader::ProductParameter;
use quick_xml::events::BytesStart;
use serde_json::Value;

use crate::mzml_header::Cv;

const CARRIER: &str = "mzPeak run parameter";

pub fn read_param(element: &BytesStart<'_>, controlled: bool) -> ProductParameter {
    let mut p = crate::mzml_products::read_parameter(element, controlled);
    if p.accession.is_none() && p.unit.is_none() && p.name == CARRIER {
        if let Some(p) = p.value.as_str().and_then(|s| serde_json::from_str(s).ok()) {
            return p;
        }
    }
    if p.accession.is_some() {
        if let Some(s) = p.value.as_str() {
            if s.is_empty() {
                p.value = Value::Null;
            } else if let Some(v) = numeric_or_bool(s) {
                p.value = v;
            }
        }
    }
    p
}

fn numeric_or_bool(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text.trim())
        .ok()
        .filter(|v| v.is_number() || v.is_boolean())
}

pub fn push_unique(params: &mut Vec<ProductParameter>, item: ProductParameter) {
    if !params.contains(&item) {
        params.push(item);
    }
}

pub fn from_index(run: Option<&Value>) -> Vec<ProductParameter> {
    let mut params = Vec::new();
    if let Some(items) = run
        .and_then(|r| r.get("parameters"))
        .and_then(Value::as_array)
    {
        for item in items {
            match serde_json::from_value(item.clone()) {
                Ok(p) => push_unique(&mut params, p),
                Err(e) => log::warn!("invalid run parameter omitted from mzML: {e}"),
            }
        }
    }
    params
}

pub fn index_block(params: &[ProductParameter]) -> Option<(String, Value)> {
    (!params.is_empty()).then(|| ("run".into(), serde_json::json!({ "parameters": params })))
}

fn escaped(value: &str) -> String {
    quick_xml::escape::escape(value)
        .replace('\n', "&#10;")
        .replace('\r', "&#13;")
        .replace('\t', "&#9;")
}

fn xml_term<'a>(accession: &'a str, cvs: &[Cv]) -> Option<&'a str> {
    let (cv, suffix) = accession.split_once(':')?;
    (!suffix.is_empty() && (matches!(cv, "MS" | "UO") || cvs.iter().any(|e| e.id == cv)))
        .then_some(cv)
}

fn native_xml(p: &ProductParameter, cvs: &[Cv], carrier: &str) -> Option<String> {
    let (text, data_type) = match &p.value {
        Value::Null => (None, None),
        Value::String(v) => (Some(v.clone()), None),
        Value::Number(v) => (
            Some(v.to_string()),
            Some(if v.is_f64() { "xsd:double" } else { "xsd:long" }),
        ),
        Value::Bool(v) => (Some(v.to_string()), Some("xsd:boolean")),
        _ => return None,
    };
    let name = escaped(&p.name);
    let mut element = if let Some(accession) = p.accession.as_deref() {
        // A lexical numeric string in a third-party archive must stay a string on reimport.
        if (carrier == CARRIER && p.value.as_str().is_some_and(|s| s.is_empty() || numeric_or_bool(s).is_some()))
            || (carrier != CARRIER && !p.value.is_string())
        {
            return None;
        }
        let cv = xml_term(accession, cvs)?;
        format!(
            r#"<cvParam cvRef="{}" accession="{}" name="{name}" value="{}""#,
            escaped(cv),
            escaped(accession),
            escaped(text.as_deref().unwrap_or_default())
        )
    } else {
        if p.name == carrier {
            return None;
        }
        let mut element = format!(r#"<userParam name="{name}""#);
        if let Some(text) = &text {
            element.push_str(&format!(r#" value="{}""#, escaped(text)));
        }
        if let Some(data_type) = data_type {
            element.push_str(&format!(r#" type="{data_type}""#));
        }
        element
    };
    if p.accession.is_none() && p.value.as_u64().is_some_and(|v| v > i64::MAX as u64) {
        return None;
    }
    if let Some(unit) = p.unit.as_deref() {
        let cv = xml_term(unit, cvs)?;
        let (_, label) = Unit::from_accession(unit).for_param();
        if label.is_empty() {
            return None;
        }
        element.push_str(&format!(
            r#" unitCvRef="{}" unitAccession="{}" unitName="{}""#,
            escaped(cv),
            escaped(unit),
            escaped(label)
        ));
    }
    element.push_str("/>");
    Some(element)
}

pub(crate) fn parameter_xml(p: &ProductParameter, cvs: &[Cv], carrier: &str) -> String {
    native_xml(p, cvs, carrier).unwrap_or_else(|| {
        let json = serde_json::to_string(p).expect("serializing metadata parameter");
        format!(r#"<userParam name="{carrier}" value="{}"/>"#, escaped(&json))
    })
}

pub fn xml(params: &[ProductParameter], cvs: &[Cv]) -> String {
    let (cv, users): (Vec<_>, Vec<_>) = params
        .iter()
        .map(|p| parameter_xml(p, cvs, CARRIER))
        .partition(|p| p.starts_with("<cvParam "));
    cv.into_iter()
        .chain(users)
        .map(|p| format!("\n    {p}"))
        .collect()
}
