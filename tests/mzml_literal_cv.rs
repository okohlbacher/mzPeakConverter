//! Extension CV bindings survive the mzdata projection and archive rewrites.

use std::{fs, io::Read, path::Path, process::Command};

use mzdata::prelude::*;
use mzpeak_prototyping::{MzPeakReader, param::LiteralCvParam};
use sha1::{Digest, Sha1};

const ACCESSION: &str = "NCBITaxon:9606";
const URI: &str = "https://purl.obolibrary.org/obo/ncbitaxon/2025-12-03/ncbitaxon.owl";

const TRACE: &str = r#"
<chromatogramList count="1" defaultDataProcessingRef="pwiz_conversion">
  <chromatogram id="source-trace" index="0" defaultArrayLength="1">
    <cvParam cvRef="MS" accession="MS:1000627" name="selected ion current chromatogram" value=""/>
    <binaryDataArrayList count="2">
      <binaryDataArray encodedLength="12">
        <cvParam cvRef="MS" accession="MS:1000523" name="64-bit float" value=""/>
        <cvParam cvRef="MS" accession="MS:1000576" name="no compression" value=""/>
        <cvParam cvRef="MS" accession="MS:1000595" name="time array" value="" unitCvRef="UO" unitAccession="UO:0000031" unitName="minute"/>
        <binary>AAAAAAAA8D8=</binary>
      </binaryDataArray>
      <binaryDataArray encodedLength="8">
        <cvParam cvRef="MS" accession="MS:1000521" name="32-bit float" value=""/>
        <cvParam cvRef="MS" accession="MS:1000576" name="no compression" value=""/>
        <cvParam cvRef="MS" accession="MS:1000515" name="intensity array" value=""/>
        <binary>AAAAQA==</binary>
      </binaryDataArray>
    </binaryDataArrayList>
  </chromatogram>
</chromatogramList>
</run>"#;

fn convert(input: &Path, output: &Path, options: &[&str]) -> String {
    let run = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .env("RUST_LOG", "info")
        .arg(input)
        .arg("-o")
        .arg(output)
        .args(options)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&run.stderr).into_owned();
    assert!(run.status.success(), "{log}");
    log
}

fn assert_archive(path: &Path) {
    let mut zip = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut text = String::new();
    zip.by_name("mzpeak_index.json")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    let meta = &doc["metadata"];
    let sample = &meta["sample_list"][0]["parameters"][0];
    assert_eq!(sample["accession"], ACCESSION);
    assert_eq!(sample["name"], "Homo sapiens");
    assert!(
        meta["cv_list"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cv| cv["id"] == "NCBITaxon" && cv["uri"] == URI)
    );

    let mut reader = MzPeakReader::new(path).unwrap();
    let spectrum = reader.get_spectrum_by_index(0).unwrap();
    let literal = spectrum.params().iter().find_map(|param| {
        let literal = LiteralCvParam::decode_name(param.name())?;
        (literal.accession.as_deref() == Some(ACCESSION)).then_some((literal, param))
    });
    let (literal, param) = literal.expect("spectrum row's unknown accession");
    assert_eq!(literal.name, "Homo sapiens");
    assert_eq!(param.value, "A & B");
}

fn indexed_mzml(mzml: &str) -> String {
    let mut doc = String::from("<indexedmzML xmlns=\"http://psi.hupo.org/ms/mzml\">\n");
    doc.push_str(mzml.split_once("?>").map_or(mzml, |(_, body)| body));
    let index_at = doc.len();
    let spectrum_offsets = doc
        .match_indices("<spectrum ")
        .map(|(offset, _)| {
            let id = doc[offset..]
                .split_once(" id=\"")
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap();
            format!("<offset idRef=\"{id}\">{offset}</offset>")
        })
        .collect::<String>();
    let chromatogram_at = doc.find("<chromatogram ").unwrap();
    doc.push_str(&format!(
        "<indexList count=\"2\"><index name=\"spectrum\">{spectrum_offsets}</index>\
         <index name=\"chromatogram\"><offset idRef=\"source-trace\">{chromatogram_at}</offset></index>\
         </indexList><indexListOffset>{index_at}</indexListOffset><fileChecksum>"
    ));
    let checksum = hex::encode(Sha1::digest(doc.as_bytes()));
    doc.push_str(&format!("{checksum}</fileChecksum></indexedmzML>"));
    doc
}

#[test]
fn unknown_accession_survives_mzml_import_archive_rewrite_and_mzml_export() {
    let dir = std::env::temp_dir().join(format!("mzpc-literal-cv-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let input = dir.join("source.mzML");
    let archive = dir.join("archive.mzpeak");
    let filtered = dir.join("filtered.mzpeak");
    let xml = dir.join("filtered.mzML");
    let direct = dir.join("direct.mzML");
    let restored = dir.join("restored.mzpeak");
    let fixture = include_str!("fixtures/dangling_refs.mzML");
    let cv = format!(
        r#"<cv id="NCBITaxon" fullName="NCBI Taxonomy" URI="{URI}" version="2025-12-03"/>"#
    );
    let taxon = format!(
        r#"<cvParam cvRef="NCBITaxon" accession="{ACCESSION}" name="Homo sapiens" value="A &amp; B"/>"#
    );
    let src = fixture.replace(r#"<cvList count="2">"#, r#"<cvList count="3">"#)
        .replace("</cvList>", &format!("{cv}</cvList>"))
        .replace("</fileDescription>", &format!(r#"</fileDescription><sampleList count="1"><sample id="S1">{taxon}</sample></sampleList>"#))
        .replacen("<scanList", &format!("{taxon}<scanList"), 1);
    let source = src.replace("</run>", TRACE);
    let source = indexed_mzml(&source);
    fs::write(&input, &source).unwrap();
    let unused = dir.join("unused.mzML");
    let unused_archive = dir.join("unused.mzpeak");
    fs::write(
        &unused,
        indexed_mzml(&src.replace(&taxon, "").replace("</run>", TRACE)),
    )
    .unwrap();
    let log = convert(&unused, &unused_archive, &["--no-chromatograms"]);
    assert!(!log.contains("literal controlled-vocabulary parameter"));

    let log = convert(&input, &archive, &[]);
    assert!(log.contains("preserved 2 literal controlled-vocabulary parameter"));
    assert_archive(&archive);
    assert!(
        MzPeakReader::new(&archive)
            .unwrap()
            .get_chromatogram_by_id("source-trace")
            .is_some()
    );

    convert(&archive, &filtered, &["--ms-level", "1,2"]);
    assert_archive(&filtered);
    convert(&filtered, &xml, &[]);
    convert(&input, &direct, &["--to", "mzml"]);
    for path in [&xml, &direct] {
        let output = fs::read_to_string(path).unwrap();
        assert!(
            output.matches(ACCESSION).count() >= 2,
            "missing literal CV bindings in {}",
            path.display()
        );
    }
    convert(&xml, &restored, &[]);
    assert_archive(&restored);
    fs::remove_dir_all(&dir).unwrap();
}
