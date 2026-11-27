"""Exercise failure publishing the ZIP central directory through the real CLI (Unix)."""
from pathlib import Path
import resource
import signal
import subprocess
import sys
import tempfile
import zipfile

binary = Path(sys.argv[1]).resolve()
fixture = Path(__file__).parent / "fixtures/tiny.pwiz.1.1.mzML"
with tempfile.TemporaryDirectory() as temp:
    target = Path(temp) / "output.mzpeak"
    cmd = [binary, fixture, "-o", target, "--force"]
    subprocess.run(cmd, check=True, capture_output=True)
    with zipfile.ZipFile(target) as archive:
        central_directory = archive.start_dir
    original = target.read_bytes()
    for size_limit in (16, central_directory // 2, central_directory + 100):
        assert size_limit < len(original)

        def limit_output():
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
            resource.setrlimit(resource.RLIMIT_FSIZE, (size_limit, size_limit))

        proc = subprocess.run(cmd, capture_output=True, preexec_fn=limit_output)
        assert proc.returncode == 1, (proc.returncode, proc.stderr[-2000:])
        assert b"panicked at" not in proc.stderr, proc.stderr[-2000:]
        assert target.read_bytes() == original, "failed write replaced the previous output"
        assert list(target.parent.iterdir()) == [target], "partial archive remained"
        print(f"PASS: write limit {size_limit} returned {proc.returncode} and preserved {len(original)} bytes")
