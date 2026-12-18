#!/usr/bin/env python3
"""Unit tests for scripts/macos-icon.py."""

from __future__ import annotations

import os
import plistlib
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "macos-icon.py"
FAKE_ICNS = b"icns\x00\x00\x00\x10FAKEICON"
FAKE_CAR = b"CARHEADER-FAKE"


def write_fake_xcrun(bin_dir: Path, *, mode: str) -> None:
    """Create a fake `xcrun` executable in `bin_dir` for deterministic tests."""
    actool = bin_dir / "fake-actool"
    actool.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    actool.chmod(0o755)

    xcrun = bin_dir / "xcrun"
    xcrun.write_text(
        f"""#!{sys.executable}
import plistlib
import sys
from pathlib import Path

mode = {mode!r}
args = sys.argv[1:]
if args == ["--find", "actool"]:
    if mode == "missing":
        sys.stderr.write('xcrun: error: unable to find utility "actool"\\n')
        sys.exit(72)
    print({str(actool)!r})
    sys.exit(0)

if not args or args[0] != "actool":
    sys.stderr.write(f"unexpected xcrun invocation: {{args!r}}\\n")
    sys.exit(2)

out_dir = Path(args[args.index("--compile") + 1])
partial = Path(args[args.index("--output-partial-info-plist") + 1])
app_icon = args[args.index("--app-icon") + 1]

if mode == "error":
    report = {{"com.apple.actool.errors": [{{"description": "synthetic compile failure"}}]}}
    sys.stdout.buffer.write(plistlib.dumps(report, fmt=plistlib.FMT_XML))
    sys.exit(1)

if mode == "unsupported":
    # Simulates an older Xcode (e.g. Xcode 16) whose actool ignores or cannot compile .icon.
    report = {{"com.apple.actool.compilation-results": {{"output-files": []}}}}
    sys.stdout.buffer.write(plistlib.dumps(report, fmt=plistlib.FMT_XML))
    sys.exit(0)

(out_dir / "Assets.car").write_bytes({FAKE_CAR!r})
icns_bytes = {FAKE_ICNS!r} if mode != "stale" else b"icns\\x00\\x00\\x00\\x10DIFFERENT"
(out_dir / f"{{app_icon}}.icns").write_bytes(icns_bytes)
with partial.open("wb") as fh:
    plistlib.dump({{"CFBundleIconFile": app_icon, "CFBundleIconName": app_icon}}, fh)

report = {{
    "com.apple.actool.compilation-results": {{
        "output-files": [str(out_dir / "Assets.car"), str(out_dir / f"{{app_icon}}.icns"), str(partial)],
    }}
}}
if mode == "warning":
    report["com.apple.actool.document.warnings"] = [{{"message": "synthetic icon warning"}}]
sys.stdout.buffer.write(plistlib.dumps(report, fmt=plistlib.FMT_XML))
sys.exit(0)
""",
        encoding="utf-8",
    )
    xcrun.chmod(0o755)


class MacOSIconTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "repo"
        self.bundle_src = self.root / "apps" / "desktop" / "bundle"
        (self.bundle_src / "AppIcon.icon" / "Assets").mkdir(parents=True)
        (self.bundle_src / "AppIcon.icns").write_bytes(FAKE_ICNS)
        with (self.bundle_src / "Info.plist").open("wb") as fh:
            plistlib.dump(
                {
                    "CFBundleIconFile": "AppIcon",
                    "LSMinimumSystemVersion": "14.0",
                },
                fh,
            )

        self.app_bundle = Path(tmp.name) / "Ritornel.app"
        (self.app_bundle / "Contents" / "Resources").mkdir(parents=True)
        with (self.app_bundle / "Contents" / "Info.plist").open("wb") as fh:
            plistlib.dump(
                {
                    "CFBundleIconFile": "AppIcon",
                    "CFBundleIdentifier": "dev.ritornel.desktop",
                    "LSMinimumSystemVersion": "14.0",
                },
                fh,
            )

    def run_icon(self, *args: str, mode: str, ci: bool = False) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as bin_tmp:
            bin_dir = Path(bin_tmp)
            write_fake_xcrun(bin_dir, mode=mode)
            env = os.environ.copy()
            env["PATH"] = f"{bin_dir}{os.pathsep}{env.get('PATH', '')}"
            if ci:
                env["CI"] = "true"
            else:
                env.pop("CI", None)
            return subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(self.root), *args],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )

    def assert_fallback_bundle(self) -> None:
        self.assertFalse((self.app_bundle / "Contents/Resources/Assets.car").exists())
        self.assertEqual((self.app_bundle / "Contents/Resources/AppIcon.icns").read_bytes(), FAKE_ICNS)
        with (self.app_bundle / "Contents/Info.plist").open("rb") as fh:
            info = plistlib.load(fh)
        self.assertNotIn("CFBundleIconName", info)
        self.assertEqual(info.get("CFBundleIconFile"), "AppIcon")

    def test_bundle_with_actool_copies_assets_and_sets_icon_keys(self) -> None:
        res = self.run_icon("bundle", "--bundle", str(self.app_bundle), mode="ok")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((self.app_bundle / "Contents/Resources/Assets.car").read_bytes(), FAKE_CAR)
        self.assertEqual((self.app_bundle / "Contents/Resources/AppIcon.icns").read_bytes(), FAKE_ICNS)
        with (self.app_bundle / "Contents/Info.plist").open("rb") as fh:
            info = plistlib.load(fh)
        self.assertEqual(info.get("CFBundleIconName"), "AppIcon")
        self.assertEqual(info.get("CFBundleIconFile"), "AppIcon")

    def test_bundle_tolerates_warnings_from_actool(self) -> None:
        res = self.run_icon("bundle", "--bundle", str(self.app_bundle), mode="warning")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("synthetic icon warning", res.stderr)
        self.assertEqual((self.app_bundle / "Contents/Resources/Assets.car").read_bytes(), FAKE_CAR)

    def test_bundle_falls_back_when_actool_missing_or_cannot_compile(self) -> None:
        for mode in ("missing", "error", "unsupported"):
            with self.subTest(mode=mode):
                (self.app_bundle / "Contents/Resources/Assets.car").write_bytes(b"stale")
                with (self.app_bundle / "Contents/Info.plist").open("rb") as fh:
                    info = plistlib.load(fh)
                info["CFBundleIconName"] = "AppIcon"
                with (self.app_bundle / "Contents/Info.plist").open("wb") as fh:
                    plistlib.dump(info, fh)

                res = self.run_icon("bundle", "--bundle", str(self.app_bundle), mode=mode)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("flat fallback", res.stderr)
                self.assert_fallback_bundle()

    def test_check_passes_when_fresh_and_rejects_warnings_errors_and_drift(self) -> None:
        ok = self.run_icon("check", mode="ok")
        self.assertEqual(ok.returncode, 0, ok.stderr)

        warn = self.run_icon("check", mode="warning")
        self.assertNotEqual(warn.returncode, 0)
        self.assertIn("synthetic icon warning", warn.stderr)

        err = self.run_icon("check", mode="error")
        self.assertNotEqual(err.returncode, 0)
        self.assertIn("synthetic compile failure", err.stderr)

        unsupported = self.run_icon("check", mode="unsupported")
        self.assertNotEqual(unsupported.returncode, 0)
        self.assertIn("Assets.car", unsupported.stderr)

        stale = self.run_icon("check", mode="stale")
        self.assertNotEqual(stale.returncode, 0)
        self.assertIn("out of date", stale.stderr)

    def test_check_missing_actool_skips_locally_but_fails_in_ci(self) -> None:
        local = self.run_icon("check", mode="missing", ci=False)
        self.assertEqual(local.returncode, 0, local.stderr)
        self.assertIn("skipping", local.stderr)

        ci = self.run_icon("check", mode="missing", ci=True)
        self.assertNotEqual(ci.returncode, 0)
        self.assertIn("CI", ci.stderr)

    def test_check_rejects_hardcoded_icon_name(self) -> None:
        with (self.bundle_src / "Info.plist").open("rb") as fh:
            info = plistlib.load(fh)
        info["CFBundleIconName"] = "AppIcon"
        with (self.bundle_src / "Info.plist").open("wb") as fh:
            plistlib.dump(info, fh)
        res = self.run_icon("check", mode="missing")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("CFBundleIconName", res.stderr)


if __name__ == "__main__":
    unittest.main()
