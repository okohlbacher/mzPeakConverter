# Lossy-option benchmark and the mzpeak-rs assessment (2026-10-23)

Context: Filip Rumenovski's mzpeak-rs proposal (bounded-error integer m/z + log-quantised intensity,
"−70 % storage, 5× speed"). `mzpeak-rs-assessment.md` is the full review: his archive is not mzPeak
(`"mzpeak_conformant": False`), the math is sound, the headline compares a lossy codec with the
reference converter's least compact lossless defaults, and the encoder and RAW reader are private.

Our in-spec answer (0.19.0): `--mz-ppm` (linear chunk grid, MS:1003824, within a ppm budget; skipped
for 32-bit m/z) and `--intensity-rel-error` (float mantissa rounding; type unchanged).

| File | What |
|---|---|
| `results.tsv` | every corpus archive, our default vs `--mz-ppm 0.01 --intensity-rel-error 0.001` (`tools/bench/bench.py`) |
| `results.run1-grid-on-32bit.tsv` | discarded first run: the m/z grid also on 32-bit m/z (126/163 larger) |
| `ref_default.tsv` | the reference implementation's default (examples/convert at 40c6552, his baseline) on the ≥ 20 MB units (`tools/bench/ref_default.py`) |
| `upstream-issue-drafts.md` | mzdata and mzpeak_prototyping bugs found in the re-vendor — NOT posted |

Corpus totals (178 archives converted both ways on macOS; 40.5 GB raw): default 26.15 GB (0.646×),
lossy 23.60 GB (0.583×), −9.8 %. Thermo/Orbitrap −22…−37 %, timsTOF ±0 (exact vendor grid), 32-bit
TOF/imaging −0…−7 %.

Open: `ref_default.tsv` lacks every Thermo `.raw` (the reference build needs
`DOTNET_ROLL_FORWARD=LatestMajor`; rerun those rows with it); the 19–22 Windows-only units (SciEX
`.wiff`, Agilent MHDAC, Shimadzu, Waters `.raw`, BAF) need the flash workstation.
