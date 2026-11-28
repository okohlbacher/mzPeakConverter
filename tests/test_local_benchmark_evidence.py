"""Audit the preserved October tables and the grid-policy edge cases behind the benchmark."""

import csv
from pathlib import Path
import unittest


NOTES = Path(__file__).resolve().parents[1] / "docs/notes/lossy-bench-2026-10-23"


def read_table(name):
    with (NOTES / name).open(encoding="utf-8") as fh:
        return list(csv.DictReader(fh, delimiter="\t"))


class HistoricalBenchmark(unittest.TestCase):
    def test_paired_october_results(self):
        rows = read_table("results.tsv")
        paired = [r for r in rows if r["default_rc"] == r["lossy_rc"] == "0"]
        self.assertEqual((len(rows), len(paired)), (200, 178))
        self.assertEqual(sum(int(row["raw_bytes"]) for row in paired), 40_494_587_407)
        self.assertEqual(sum(int(row["default_bytes"]) for row in paired), 26_154_545_014)
        self.assertEqual(sum(int(row["lossy_bytes"]) for row in paired), 23_600_174_275)

    def test_discarded_run_and_reference_attempts(self):
        paired = [r for r in read_table("results.run1-grid-on-32bit.tsv") if r["default_rc"] == r["lossy_rc"] == "0"]
        self.assertEqual(len(paired), 166)
        self.assertEqual(sum(int(row["lossy_bytes"]) > int(row["default_bytes"]) for row in paired), 126)
        self.assertEqual(len(read_table("ref_default.tsv")), 33)

    def test_relative_fit_requires_an_absolute_check_and_a_fallback_contract(self):
        # A grid point above the input has negative residual and beats a signed max-error gate.
        original = (100.0, 101.1)
        recovered = (100.0, 102.0)
        errors_ppm = [(source - actual) / source * 1e6 for source, actual in zip(original, recovered)]
        self.assertLessEqual(max(errors_ppm), 0.01)
        self.assertGreater(max(map(abs, errors_ppm)), 0.01)
        # The October prototype's min-anchored grid can also exceed the 32-bit index range.
        low, high, ppm = 100.0, 2000.0, 1e-6
        step = 2 * low * ppm * 1e-6
        self.assertGreater((high - low) / step, 2**32 - 1)


if __name__ == "__main__":
    unittest.main()
