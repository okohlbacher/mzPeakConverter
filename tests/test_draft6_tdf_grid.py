from collections import Counter
from pathlib import Path
import importlib.util
import sys
import unittest

import numpy as np
import pyarrow as pa

spec = importlib.util.spec_from_file_location("deep_draft6", Path(__file__).parents[1] / "tools/check_draft6.py")
gate = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = gate
spec.loader.exec_module(gate)


def grid(term, coefficients, indices):
    return pa.StructArray.from_arrays(
        [
            pa.array([term], pa.string()),
            pa.array([coefficients], pa.list_(pa.float64())),
            pa.array([indices], pa.list_(pa.uint32())),
        ],
        names=["grid_type", "parameters", "indices"],
    )


class DeepTdfGrid(unittest.TestCase):
    def primary(self, coefficients, end=49.0, indices=(3, 2, 2)):
        stats, bad, unchecked = Counter(), Counter(), Counter()
        lengths = np.full(1, -1)
        gate._deep_grid(
            grid(gate.TDF_MZ_GRID, coefficients, indices),
            np.array([0]),
            np.array([9.0]),
            np.array([end]),
            lengths,
            1,
            Counter(),
            stats,
            bad,
            lambda reason, count: unchecked.update({reason: count}),
        )
        return lengths, stats, bad, unchecked

    def test_primary_endpoints_follow_delta_indices(self):
        n, stats, bad, unchecked = self.primary([0, 1, 0, 0, 0, 1, 0])
        self.assertEqual(n.tolist(), [3])
        self.assertEqual(stats["tdf_grid_endpoint_chunks:MS:1004031"], 1)
        self.assertFalse(any(bad.values()))
        self.assertFalse(unchecked)

    def test_primary_mutated_bound_and_coefficient_fail(self):
        _, _, bad, _ = self.primary([0, 1, 0, 0, 0, 1, 0], end=50)
        self.assertEqual(bad["deep_end"], 1)
        _, _, bad, _ = self.primary([0, 0, 0, 0, 0, 1, 0])
        self.assertEqual(bad["deep_grid_invalid"], 1)
        _, _, bad, _ = self.primary([0, 1, None, 0, 0, 1, 0])
        self.assertEqual(bad["deep_grid_invalid"], 1)

    def test_secondary_uses_absolute_indices_in_unsorted_order(self):
        stats, bad = Counter(), Counter()
        gate._deep_secondary_tdf_grid(
            grid(gate.TDF_MOBILITY_GRID, [1, 2, 1, 1], [5, 0, 4]), stats, bad
        )
        self.assertEqual(stats["tdf_secondary_mobility_endpoint_chunks"], 1)
        self.assertFalse(any(bad.values()))

    def test_secondary_singular_calibration_and_null_index_fail(self):
        stats, bad = Counter(), Counter()
        gate._deep_secondary_tdf_grid(
            grid(gate.TDF_MOBILITY_GRID, [0, 0, 1, 1], [5, 0, 4]), stats, bad
        )
        gate._deep_secondary_tdf_grid(
            grid(gate.TDF_MOBILITY_GRID, [1, 2, 1, 1], [5, None, 4]), stats, bad
        )
        self.assertEqual(bad["deep_grid_invalid"], 2)


if __name__ == "__main__":
    unittest.main()
