"""Exercise the shipped-binary scanner and the entry points that publish its payloads."""

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
MARKER = "RITORNEL_TEST_DISPLAY"


class DesktopScan(unittest.TestCase):
    def test_packaged_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            desktop = Path(tmp) / "Ritornel desktop"
            for marker in (b"RITORNEL_DATA_DIR", MARKER.encode(), MARKER.encode("utf-16le")):
                with self.subTest(marker=marker):
                    desktop.write_bytes(b"\xff\0" + marker + b"\0\xfe")
                    result = subprocess.run(
                        [sys.executable, SCRIPTS / "check-shipped-server.py", "--desktop", desktop],
                        capture_output=True,
                        text=True,
                    )
                    if marker == b"RITORNEL_DATA_DIR":
                        self.assertEqual(result.returncode, 0, result.stderr)
                    else:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("contains RITORNEL_TEST_", result.stderr)

    @unittest.skipUnless(os.name == "nt", "Windows icon resource check runs on Windows")
    def test_windows_pe_icon_check(self):
        where = shutil.which("where.exe")
        self.assertIsNotNone(where)
        missing = subprocess.run(
            [sys.executable, SCRIPTS / "check-shipped-server.py", "--desktop", where],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("missing RT_GROUP_ICON resource ID 1", missing.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            bad_pe = Path(tmp) / "broken.exe"
            bad_pe.write_bytes(b"MZ" + b"\0" * 64)
            corrupt = subprocess.run(
                [sys.executable, SCRIPTS / "check-shipped-server.py", "--desktop", bad_pe],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(corrupt.returncode, 0)
            self.assertIn("could not load Windows resources", corrupt.stderr)


class Publication(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in (
            "check-shipped-server.py", "desktop.sh", "desktop.ps1", "install.sh",
            "wait-for-server.sh", "hidden-display.sh",
        ):
            shutil.copy2(SCRIPTS / name, scripts)
        # A subsequent build can evict the first artifact. Check the staged copies.
        (scripts / "build-bin.py").write_text(
            "import sys\nfrom pathlib import Path\n"
            "if sys.argv[2] != 'ritornel-server':\n"
            "    Path('ritornel-server').unlink(missing_ok=True)\n"
            "print(Path.cwd() / sys.argv[2])\n"
        )
        for binary in ("ritornel-server", "ritornel-gpui", "ritornelctl"):
            (self.root / binary).write_bytes(b"release artifact")
        fonts = self.root / "apps/desktop/fonts"
        fonts.mkdir(parents=True)
        shutil.copy2(SCRIPTS.parent / "apps/desktop/fonts/OFL.txt", fonts)
        self.env = os.environ.copy()
        if os.name != "nt":
            # Exercise the Linux entry points even on a Mac or a headless CI runner.
            (self.root / "uname").write_text("#!/bin/sh\necho Linux\n")
            (self.root / "pkg-config").write_text('#!/bin/sh\nexit "${PKG_CONFIG_STATUS:-0}"\n')
            for name in ("uname", "pkg-config"):
                (self.root / name).chmod(0o755)
            (self.root / "python3").symlink_to(sys.executable)
            self.env["PATH"] = str(self.root) + os.pathsep + self.env["PATH"]
            self.env["PKG_CONFIG_STATUS"] = "0"
            self.env.pop("CI", None)
            icon = self.root / "apps/desktop/bundle/hicolor/scalable/apps/dev.ritornel.desktop.svg"
            icon.parent.mkdir(parents=True)
            icon.touch()

    def check_rejection(self, command, staged_name):
        result = subprocess.run(
            command, cwd=self.root, env=self.env, capture_output=True, text=True, timeout=30,
        )
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(f"{staged_name} contains RITORNEL_TEST_", result.stderr)

    def test_bundle_rejects_either_developer_payload(self):
        windows = os.name == "nt"
        bundles = self.root / "apps/desktop/target/release/bundle"
        if windows:
            bundle = bundles / "Ritornel"
            payloads = {"ritornel-gpui": "Ritornel.exe", "ritornel-server": "ritornel-server.exe"}
            command = ["pwsh", "-NoProfile", "-File", "scripts/desktop.ps1", "app"]
        else:
            bundle = bundles / "ritornel"
            payloads = {"ritornel-gpui": "ritornel-desktop", "ritornel-server": "ritornel-server"}
            command = ["bash", "scripts/desktop.sh", "app"]
        bundle.mkdir(parents=True)
        for name in payloads.values():
            (bundle / name).write_bytes(b"old bundle")
        for binary, staged in payloads.items():
            with self.subTest(binary=binary):
                artifact = self.root / binary
                artifact.write_bytes(MARKER.encode())
                self.check_rejection(command, staged)
                for name in payloads.values():
                    self.assertEqual((bundle / name).read_bytes(), b"old bundle")
                artifact.write_bytes(b"release artifact")

    @unittest.skipIf(os.name == "nt", "install.sh installs on Unix")
    def test_install_rejects_developer_server(self):
        installed = self.root / "bin"
        installed.mkdir()
        for name in ("ritornel-server", "ritornelctl"):
            (installed / name).write_bytes(b"old installation")
        self.env.update(
            RITORNEL_BIN_DIR=str(installed), RITORNEL_APP_DIR=str(self.root / "apps-installed"),
            PKG_CONFIG_STATUS="1",  # No desktop bundle on this headless install.
        )
        (self.root / "ritornel-server").write_bytes(MARKER.encode())
        self.check_rejection(["bash", "scripts/install.sh"], "ritornel-server")
        for name in ("ritornel-server", "ritornelctl"):
            self.assertEqual((installed / name).read_bytes(), b"old installation")


if __name__ == "__main__":
    unittest.main()
