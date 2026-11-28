"""Byte identity checks for paths reused by the frozen PXD runner."""
import hashlib
from pathlib import Path
import tempfile
import unittest
import zipfile

from pxd_e2e import staged_identity


class PxdStage(unittest.TestCase):
    def test_preexisting_regular_file(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "mirror.mzML"
            staged = root / "staged.mzML"
            source.write_bytes(b"mirror")
            staged.write_bytes(b"mirror")
            row = {"format": "mzml", "bytes": source.stat().st_size}
            expected = hashlib.sha256(b"mirror").hexdigest()
            self.assertEqual(staged_identity(source, staged, row),
                             (expected, {staged.name: expected}))
            staged.write_bytes(b"morror")  # Same size.
            with self.assertRaisesRegex(ValueError, "SHA-256 differs from mirror"):
                staged_identity(source, staged, row)

    def test_preexisting_tdf_members(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "mirror.zip"
            staged = root / "staged.d"
            staged.mkdir()
            members = {"analysis.tdf": b"metadata", "analysis.tdf_bin": b"signal"}
            with zipfile.ZipFile(source, "w", zipfile.ZIP_DEFLATED) as archive:
                for name, payload in members.items():
                    archive.writestr(f"dataset.d/{name}", payload)
                    (staged / name).write_bytes(payload)
            row = {"format": "tdf", "bytes": source.stat().st_size}
            expected = {name: hashlib.sha256(data).hexdigest() for name, data in members.items()}
            self.assertEqual(staged_identity(source, staged, row)[1], expected)
            (staged / "analysis.tdf_bin").write_bytes(b"signol")
            with self.assertRaisesRegex(ValueError, "SHA-256 differs from mirror ZIP member"):
                staged_identity(source, staged, row)
