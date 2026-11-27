//! One MS2 spectrum with TWO precursors must round-trip with one selected ion on each.
//!
//! The archive's precursor/selected-ion join key `(source_index, secondary_index)` is NOT unique
//! for such a spectrum — both rows carry the same pair — so the reader pairs them positionally, in
//! the order the rows were read. `sort_unstable_by` on that tied key was free to reorder the
//! precursors against the selected ions, and did: round-tripping a DDA-PASEF archive emitted a
//! frame's precursors back to front, with every ion attached to the last one. The sort is stable
//! now, and the reader no longer walks the rows in reverse when it attaches them (which kept the
//! order back to front after the sort was fixed); this pins the observable consequence.

use std::path::PathBuf;
use std::process::Command;

fn run(args: &[&str]) {
    let st = Command::new(env!("CARGO_BIN_EXE_mzpeak-convert"))
        .args(args)
        .status()
        .expect("failed to run mzpeak-convert");
    assert!(st.success(), "mzpeak-convert {args:?} failed: {st}");
}

/// The `value` of the first `<cvParam … accession="{acc}" … value="…"/>` in `xml`.
fn cv_value(xml: &str, acc: &str) -> f64 {
    let at = xml.find(&format!("accession=\"{acc}\"")).unwrap_or_else(|| panic!("no {acc} in:\n{xml}"));
    let tag = &xml[at..at + xml[at..].find('>').unwrap()];
    let v = tag.split("value=\"").nth(1).and_then(|s| s.split('"').next());
    let v = v.unwrap_or_else(|| panic!("{acc} carries no value: {tag}"));
    v.parse().unwrap_or_else(|e| panic!("{acc} value {v:?}: {e}"))
}

#[test]
fn two_precursors_on_one_spectrum_keep_one_selected_ion_each() {
    let tmp = std::env::temp_dir().join(format!("mzpc-2prec-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let archive: PathBuf = tmp.join("two.mzpeak");
    let back: PathBuf = tmp.join("two.roundtrip.mzML");
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/two_precursors.mzML");

    run(&[src, "-o", archive.to_str().unwrap(), "--force"]);
    run(&[archive.to_str().unwrap(), "-o", back.to_str().unwrap(), "--force"]);

    let xml = std::fs::read_to_string(&back).unwrap();
    let precursors = xml.matches("<precursor ").count(); // trailing space: not <precursorList
    let ions = xml.matches("<selectedIon>").count();
    assert_eq!(precursors, 2, "both precursors must survive the round trip:\n{xml:.0}");
    assert_eq!(ions, 2, "each precursor keeps its own selected ion (not 2 on one and 0 on the other)");

    // Each precursor block must contain exactly one selected ion, and the two ions must be the two
    // distinct m/z values of the fixture — the pairing, not just the count, is what broke.
    let blocks: Vec<&str> = xml.split("<precursor ").skip(1).collect();
    assert_eq!(blocks.len(), 2);
    for b in &blocks {
        let upto = b.split("</precursor>").next().unwrap();
        assert_eq!(upto.matches("<selectedIon>").count(), 1, "one ion per precursor, got:\n{upto}");
    }
    for mz in ["445.34", "645.34"] {
        assert!(xml.contains(mz), "selected ion {mz} missing from the round trip");
    }
    // One ion per block with both values somewhere in the document is also what precursors reversed
    // against their ions look like. Each block's ion must be ITS precursor's: the window targeting
    // 445.3 holds 445.34, the one targeting 645.3 holds 645.34, in the fixture's order.
    let pairs: Vec<(f64, f64)> = blocks
        .iter()
        .map(|b| {
            let upto = b.split("</precursor>").next().unwrap();
            (cv_value(upto, "MS:1000827"), cv_value(upto, "MS:1000744"))
        })
        .collect();
    let want = [(445.3, 445.34), (645.3, 645.34)];
    assert!(
        pairs.len() == want.len()
            && pairs.iter().zip(&want).all(|(p, w)| (p.0 - w.0).abs() < 1e-6 && (p.1 - w.1).abs() < 1e-6),
        "(isolation window target, selected ion) per precursor: got {pairs:?}, expected {want:?}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn unequal_ion_counts_survive_repeated_absent_and_filtered_parents() {
    use std::io::Read;

    let tmp = std::env::temp_dir().join(format!("mzpc-unequal-precursors-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let fixture = include_str!("fixtures/two_precursors.mzML");
    // Drop the outer indexed envelope because the injected spectrum changes offsets.
    let fixture = &fixture[fixture.find("<mzML ").unwrap()..fixture.find("</mzML>").unwrap() + 7];
    let intensity = |mz: f64| match mz {
        445.34 => Some(0.0),
        645.34 => Some(5.0),
        _ => None,
    };
    let ion = |mz: &str| {
        let intensity = intensity(mz.parse().unwrap()).map_or_else(String::new, |value| {
            format!(r#"<cvParam cvRef="MS" accession="MS:1000042" name="peak intensity" value="{value}"/>"#)
        });
        format!(r#"<selectedIon>
          <cvParam cvRef="MS" accession="MS:1000744" name="selected ion m/z" value="{mz}" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>
          {intensity}
          <userParam name="mzPeakConverter precursor selection ordinal" value="source metadata"/>
        </selectedIon>"#)
    };
    for (case, parents, expected) in [
        ("single-lists", [None, None], [vec![445.34], vec![645.35]]),
        ("repeated", [Some("scan=19"), Some("scan=19")], [vec![445.34, 445.35], vec![]]),
        ("parentless", [None, None], [vec![445.34], vec![645.34, 645.35]]),
        ("distinct", [Some("scan=19"), Some("scan=18")], [vec![445.34], vec![645.34, 645.35]]),
    ] {
        let start = fixture.find("<spectrum index=\"0\"").unwrap();
        let end = start + fixture[start..].find("</spectrum>").unwrap() + "</spectrum>".len();
        let mut xml = fixture.to_owned();
        xml.insert_str(end, &fixture[start..end].replace("scan=19", "scan=18").replace("index=\"0\"", "index=\"1\""));
        xml = xml.replace("<spectrumList count=\"4\"", "<spectrumList count=\"5\"");
        for index in (1..=3).rev() {
            xml = xml.replacen(
                &format!("<spectrum index=\"{index}\"{}", if index == 1 { " id=\"scan=20" } else { "" }),
                &format!("<spectrum index=\"{}\"{}", index + 1, if index == 1 { " id=\"scan=20" } else { "" }),
                1,
            );
        }
        let mut from = 0;
        for (ordinal, parent) in parents.iter().enumerate() {
            let start = from + xml[from..].find("<precursor spectrumRef=\"scan=19\">").unwrap();
            let end = start + xml[start..].find("</precursor>").unwrap() + "</precursor>".len();
            let block = &xml[start..end];
            let ion_start = block.find("<selectedIonList").unwrap();
            let ion_end = block.find("</selectedIonList>").unwrap() + "</selectedIonList>".len();
            let ions = &expected[ordinal];
            let ion_list = if ions.is_empty() {
                String::new()
            } else {
                format!("<selectedIonList count=\"{}\">{}</selectedIonList>", ions.len(),
                    ions.iter().map(|mz| ion(&mz.to_string())).collect::<String>())
            };
            let replacement = format!("{}{}{}", &block[..ion_start], ion_list, &block[ion_end..])
                .replacen("<precursor spectrumRef=\"scan=19\">",
                    &parent.map_or_else(|| "<precursor>".to_string(),
                        |parent| format!("<precursor spectrumRef=\"{parent}\">")), 1);
            xml.replace_range(start..end, &replacement);
            from = start + replacement.len();
        }
        let src = tmp.join(format!("{case}.mzML"));
        let archive = tmp.join(format!("{case}.mzpeak"));
        let filtered = tmp.join(format!("{case}.filtered.mzpeak"));
        std::fs::write(&src, xml).unwrap();
        run(&[src.to_str().unwrap(), "-o", archive.to_str().unwrap()]);
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
        let mut index_json = String::new();
        zip.by_name("mzpeak_index.json").unwrap().read_to_string(&mut index_json).unwrap();
        let index: serde_json::Value = serde_json::from_str(&index_json).unwrap();
        let facet = "spectra_metadata_selected_ions.parquet";
        let entry = index["files"].as_array().unwrap().iter().find(|f| f["name"] == facet).unwrap();
        let needs_ordinals = expected.iter().any(|ions| ions.len() != 1);
        let has_mapping = entry["column_mapping"].as_array().unwrap().iter().any(|m|
            m["name"] == "mzPeakConverter precursor selection ordinal"
            && m["path"] == "opt_mzpeakconverter_precursor_ordinal");
        assert_eq!(has_mapping, needs_ordinals, "{case}");
        let mut parquet = Vec::new();
        zip.by_name(facet).unwrap().read_to_end(&mut parquet).unwrap();
        let mut next_id = 0;
        let expected_intensities = expected.iter().flatten().copied().map(intensity).collect::<Vec<_>>();
        for batch in parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(parquet))
            .unwrap().with_batch_size(1).build().unwrap()
        {
            let batch = batch.unwrap();
            assert_eq!(batch.column_by_name("opt_mzpeakconverter_precursor_ordinal").is_some(), needs_ordinals,
                "{case}");
            let ids = batch.column_by_name("selected_ion_index").unwrap()
                .as_any().downcast_ref::<arrow::array::UInt64Array>().unwrap();
            assert_eq!(ids.values().as_ref(), &[next_id]);
            let values = batch.column_by_name("peak_intensity").unwrap()
                .as_any().downcast_ref::<arrow::array::Float32Array>().unwrap();
            assert_eq!(values.iter().next().unwrap().map(f64::from), expected_intensities[next_id as usize]);
            next_id += 1;
        }
        assert_eq!(next_id, expected.iter().map(Vec::len).sum::<usize>() as u64);
        run(&[archive.to_str().unwrap(), "-o", filtered.to_str().unwrap(), "--ms-level", "2"]);

        for (input, parent_removed) in [(&src, false), (&archive, false), (&filtered, true)] {
            let tag = input.extension().unwrap().to_string_lossy();
            let back = input.with_extension(format!("{tag}.roundtrip.mzML"));
            run(&[input.to_str().unwrap(), "-o", back.to_str().unwrap()]);
            // The upstream mzML parser merges multiple selectedIon siblings, so
            // inspect the actual XML emitted by the CLI.
            let xml = std::fs::read_to_string(&back).unwrap();
            let start = xml.find("id=\"scan=20\"").unwrap();
            let daughter = xml[start..].split("</spectrum>").next().unwrap();
            let precursors = daughter.split("<precursor").skip(2).collect::<Vec<_>>();
            assert_eq!(precursors.len(), 2);
            for (ordinal, precursor) in precursors.iter().enumerate() {
                let attributes = precursor.split('>').next().unwrap();
                let parent = attributes.split("spectrumRef=\"").nth(1).and_then(|s| s.split('"').next());
                assert_eq!(parent, if parent_removed { None } else { parents[ordinal] }, "{case}");
                let ions = precursor.split("<selectedIon>").skip(1)
                    .map(|ion| {
                        let ion = ion.split("</selectedIon>").next().unwrap();
                        let mz = cv_value(ion, "MS:1000744");
                        let measured = ion.contains("MS:1000042").then(|| cv_value(ion, "MS:1000042"));
                        assert_eq!(measured, intensity(mz), "{case} {input:?} ion {mz}");
                        mz
                    }).collect::<Vec<_>>();
                assert_eq!(ions, expected[ordinal], "{case} precursor {ordinal}");
            }
            assert_eq!(xml.matches("mzPeakConverter precursor selection ordinal").count(), expected.iter().map(Vec::len).sum::<usize>());
            assert!(!xml.contains("opt_mzpeakconverter_precursor_ordinal"));
            assert!(!xml.contains("selected_ion_index"));
        }
    }
    std::fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn chromatogram_keeps_multiple_selected_ions_and_explicit_zero() {
    use std::io::Read;
    let tmp = std::env::temp_dir().join(format!("mzpc-chrom-selected-ions-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let fixture = include_str!("fixtures/two_precursors.mzML");
    let fixture = &fixture[fixture.find("<mzML ").unwrap()..fixture.find("</mzML>").unwrap() + 7];
    let (before, chromatograms) = fixture.split_once("<chromatogramList").unwrap();
    let ions = r#"<selectedIonList count="2">
          <selectedIon>
            <cvParam cvRef="MS" accession="MS:1000744" name="selected ion m/z" value="445.34" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>
            <cvParam cvRef="MS" accession="MS:1000042" name="peak intensity" value="0"/>
          </selectedIon>
          <selectedIon>
            <cvParam cvRef="MS" accession="MS:1000744" name="selected ion m/z" value="645.34" unitCvRef="MS" unitAccession="MS:1000040" unitName="m/z"/>
          </selectedIon>
        </selectedIonList>"#;
    let chromatograms = chromatograms.replacen("<activation>", &format!("{ions}<activation>"), 1);
    let source = tmp.join("chrom.mzML");
    let archive = tmp.join("chrom.mzpeak");
    let filtered = tmp.join("chrom.filtered.mzpeak");
    std::fs::write(&source, format!("{before}<chromatogramList{chromatograms}")).unwrap();
    run(&[source.to_str().unwrap(), "-o", archive.to_str().unwrap()]);
    run(&[archive.to_str().unwrap(), "-o", filtered.to_str().unwrap(), "--ms-level", "2"]);
    for (ordinal, input) in [&source, &archive, &filtered].into_iter().enumerate() {
        if ordinal > 0 {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(input).unwrap()).unwrap();
            let mut parquet = Vec::new();
            zip.by_name("chromatograms_metadata_selected_ions.parquet").unwrap().read_to_end(&mut parquet).unwrap();
            let mut reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(parquet))
                .unwrap().build().unwrap();
            let batch = reader.next().unwrap().unwrap();
            let ids = batch.column_by_name("selected_ion_index").unwrap()
                .as_any().downcast_ref::<arrow::array::UInt64Array>().unwrap();
            assert_eq!(ids.values().as_ref(), &[0, 1]);
            assert!(batch.column_by_name("opt_mzpeakconverter_precursor_ordinal").is_none());
        }
        let back = tmp.join(format!("chrom.{ordinal}.roundtrip.mzML"));
        run(&[input.to_str().unwrap(), "-o", back.to_str().unwrap()]);
        let xml = std::fs::read_to_string(&back).unwrap();
        let (_, sic) = xml.split_once("id=\"sic\"").unwrap();
        let sic = sic.split("</chromatogram>").next().unwrap();
        let ions = sic.split("<selectedIon>").skip(1).map(|ion| {
            let ion = ion.split("</selectedIon>").next().unwrap();
            (cv_value(ion, "MS:1000744"), ion.contains("MS:1000042").then(|| cv_value(ion, "MS:1000042")))
        }).collect::<Vec<_>>();
        assert_eq!(ions, [(445.34, Some(0.0)), (645.34, None)], "{input:?}");
        assert!(!sic.contains("selected_ion_index"));
    }
    std::fs::remove_dir_all(tmp).unwrap();
}
