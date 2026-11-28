"""Bind a cached public reference to both ends of the independent OpenMS conversion."""
from pathlib import Path
from unittest.mock import patch
from subprocess import CompletedProcess
import tempfile
import unittest

from public_reader_e2e import file_hash, openms_reference


class ReferenceProvenance(unittest.TestCase):
    def test_stale_or_modified_export_is_recreated_without_overwriting_shared_input(self):
        def convert(command, **_):
            Path(command[4]).write_bytes(Path(command[2]).read_bytes().upper())
            return CompletedProcess(command, 0)

        with tempfile.TemporaryDirectory() as directory, patch("public_reader_e2e.subprocess.run", side_effect=convert) as run:
            base = Path(directory)
            source = base / "source.mzpeak"
            source.write_bytes(b"signal")
            shared = base / "previous.mzML"
            shared.write_bytes(b"stale")
            export = base / "independent.mzML"
            export.symlink_to(shared)
            (base / "openms.ok").touch()
            tool = {"path": "FileConverter"}
            for tool_sha, n in [("A", 1), ("A", 1), ("B", 2)]:
                self.assertEqual(openms_reference(source, base, tool, file_hash(source), tool_sha),
                                 (0, file_hash(export)))
                self.assertEqual(run.call_count, n)
            self.assertEqual(shared.read_bytes(), b"stale")
            export.write_bytes(b"damage")
            openms_reference(source, base, tool, file_hash(source), "B")
            source.write_bytes(b"new signal")
            openms_reference(source, base, tool, file_hash(source), "B")
            self.assertEqual(run.call_count, 4)
            self.assertEqual(export.read_bytes(), b"NEW SIGNAL")
