"""Scan desktop payloads as binary data, without launching them."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

CHECK = Path(__file__).with_name("check-shipped-server.py")


class DesktopScan(unittest.TestCase):
    def test_packaged_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            desktop = Path(tmp) / "Ritornel desktop"
            for marker, allowed in [(b"RITORNEL_DATA_DIR", True), (b"RITORNEL_TEST_OUTPUT", False)]:
                with self.subTest(marker=marker):
                    desktop.write_bytes(b"\xff\0" + marker + b"\0\xfe")
                    result = subprocess.run(
                        [sys.executable, CHECK, "--desktop", desktop],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(result.returncode == 0, allowed, result.stderr)
                    if not allowed:
                        self.assertIn("RITORNEL_TEST_", result.stderr)


if __name__ == "__main__":
    unittest.main()
