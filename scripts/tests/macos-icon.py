#!/usr/bin/env python3
"""Unit tests for scripts/macos-icon.py."""

from __future__ import annotations

import hashlib
import json
import os
import plistlib
import struct
import subprocess
import sys
import tempfile
import unittest
import zlib
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "macos-icon.py"
FAKE_CAR = b"CARHEADER-FAKE"


def _png_chunk(ctype: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(ctype + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + ctype + data + struct.pack(">I", crc)


def make_solid_png(size: int, rgba: tuple[int, int, int, int]) -> bytes:
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    row = b"\x00" + bytes(rgba) * size
    idat = zlib.compress(row * size)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def make_icns_rle_argb(size: int, rgba: tuple[int, int, int, int]) -> bytes:
    """Encode a solid ARGB ic04/ic05 payload using Apple ICNS PackBits RLE."""
    a, r, g, b = rgba[3], rgba[0], rgba[1], rgba[2]
    out = bytearray(b"ARGB")
    for ch in (a, r, g, b):
        remaining = size * size
        while remaining > 0:
            run = min(remaining, 130)
            out.append(run + 125)
            out.append(ch)
            remaining -= run
    return bytes(out)


def make_valid_icns(rgba: tuple[int, int, int, int], *, include_256: bool = True) -> bytes:
    chunks: list[tuple[bytes, bytes]] = [
        (b"ic04", make_icns_rle_argb(16, rgba)),
        (b"ic11", make_solid_png(32, rgba)),
        (b"ic07", make_solid_png(128, rgba)),
    ]
    if include_256:
        chunks.append((b"ic13", make_solid_png(256, rgba)))
    body = b"".join(struct.pack(">4sI", tag, len(payload) + 8) + payload for tag, payload in chunks)
    return struct.pack(">4sI", b"icns", len(body) + 8) + body


VALID_ICNS_A = make_valid_icns((129, 135, 245, 255))
VALID_ICNS_B = make_valid_icns((59, 64, 178, 255))
MISSING_SIZE_ICNS = make_valid_icns((129, 135, 245, 255), include_256=False)


def write_fake_xcrun(bin_dir: Path, *, mode: str) -> None:
    """Create a fake `xcrun` executable in `bin_dir` for deterministic tests."""
    actool = bin_dir / "fake-actool"
    actool.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    actool.chmod(0o755)

    icns_map = {
        "ok": VALID_ICNS_A,
        "warning": VALID_ICNS_A,
        "different-valid": VALID_ICNS_B,
        "missing-size": MISSING_SIZE_ICNS,
        "corrupt-icns": b"icns\x00\x00\x00\x10BADDATA!",
        "corrupt-png": struct.pack(">4sI4sI", b"icns", 24, b"ic13", 16) + b"\x89PNG\r\n\x1a\n",
    }
    icns_file = bin_dir / "fixture.icns"
    if mode in icns_map:
        icns_file.write_bytes(icns_map[mode])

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

if args[:2] == ["actool", "--version"]:
    report = {{"com.apple.actool.version": {{"short-bundle-version": "26.6", "bundle-version": "24765"}}}}
    sys.stdout.buffer.write(plistlib.dumps(report, fmt=plistlib.FMT_XML))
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
    report = {{"com.apple.actool.compilation-results": {{"output-files": []}}}}
    sys.stdout.buffer.write(plistlib.dumps(report, fmt=plistlib.FMT_XML))
    sys.exit(0)

(out_dir / "Assets.car").write_bytes({FAKE_CAR!r})
(out_dir / f"{{app_icon}}.icns").write_bytes(Path({str(icns_file)!r}).read_bytes())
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
        assets = self.bundle_src / "AppIcon.icon" / "Assets"
        assets.mkdir(parents=True)
        (assets / "dots-and-bar.svg").write_text("<svg/>", encoding="utf-8")
        (self.bundle_src / "AppIcon.icon" / "icon.json").write_text(
            json.dumps({"groups": [{"layers": [{"image-name": "dots-and-bar.svg"}]}]}),
            encoding="utf-8",
        )
        (self.bundle_src / "AppIcon.icns").write_bytes(VALID_ICNS_A)
        with (self.bundle_src / "Info.plist").open("wb") as fh:
            plistlib.dump(
                {
                    "CFBundleIconFile": "AppIcon",
                    "LSMinimumSystemVersion": "14.0",
                },
                fh,
            )
        self._write_digest()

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

    def _write_digest(self) -> None:
        entries = []
        for rel in (
            "AppIcon.icns",
            "AppIcon.icon/Assets/dots-and-bar.svg",
            "AppIcon.icon/icon.json",
        ):
            digest = hashlib.sha256((self.bundle_src / rel).read_bytes()).hexdigest()
            entries.append(f"{digest}  {rel}\n")
        (self.bundle_src / "AppIcon.icns.sha256").write_text("".join(entries), encoding="utf-8")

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
        self.assertEqual((self.app_bundle / "Contents/Resources/AppIcon.icns").read_bytes(), VALID_ICNS_A)
        with (self.app_bundle / "Contents/Info.plist").open("rb") as fh:
            info = plistlib.load(fh)
        self.assertNotIn("CFBundleIconName", info)
        self.assertEqual(info.get("CFBundleIconFile"), "AppIcon")

    def test_bundle_with_actool_copies_assets_and_sets_icon_keys(self) -> None:
        res = self.run_icon("bundle", "--bundle", str(self.app_bundle), mode="ok")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((self.app_bundle / "Contents/Resources/Assets.car").read_bytes(), FAKE_CAR)
        self.assertEqual((self.app_bundle / "Contents/Resources/AppIcon.icns").read_bytes(), VALID_ICNS_A)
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

    def test_check_accepts_different_but_valid_compile_and_rejects_bad_compiles(self) -> None:
        ok = self.run_icon("check", mode="ok")
        self.assertEqual(ok.returncode, 0, ok.stderr)

        diff_valid = self.run_icon("check", mode="different-valid")
        self.assertEqual(diff_valid.returncode, 0, diff_valid.stderr)

        warn = self.run_icon("check", mode="warning")
        self.assertNotEqual(warn.returncode, 0)
        self.assertIn("synthetic icon warning", warn.stderr)

        err = self.run_icon("check", mode="error")
        self.assertNotEqual(err.returncode, 0)
        self.assertIn("synthetic compile failure", err.stderr)

        unsupported = self.run_icon("check", mode="unsupported")
        self.assertNotEqual(unsupported.returncode, 0)
        self.assertIn("Assets.car", unsupported.stderr)

        missing_size = self.run_icon("check", mode="missing-size")
        self.assertNotEqual(missing_size.returncode, 0)
        self.assertIn("missing required ICNS sizes [256]", missing_size.stderr)

        corrupt = self.run_icon("check", mode="corrupt-icns")
        self.assertNotEqual(corrupt.returncode, 0)
        self.assertIn("invalid chunk size", corrupt.stderr)

        corrupt_png = self.run_icon("check", mode="corrupt-png")
        self.assertNotEqual(corrupt_png.returncode, 0)
        self.assertIn("incomplete PNG image", corrupt_png.stderr)

    def test_check_detects_unrefreshed_layer_or_fallback_even_without_actool(self) -> None:
        svg = self.bundle_src / "AppIcon.icon" / "Assets" / "dots-and-bar.svg"
        svg.write_text("<svg id='edited'/>", encoding="utf-8")
        stale_layer = self.run_icon("check", mode="missing")
        self.assertNotEqual(stale_layer.returncode, 0)
        self.assertIn("does not match", stale_layer.stderr)

        # Updating refreshes both AppIcon.icns and AppIcon.icns.sha256.
        updated = self.run_icon("update", mode="different-valid")
        self.assertEqual(updated.returncode, 0, updated.stderr)
        self.assertEqual((self.bundle_src / "AppIcon.icns").read_bytes(), VALID_ICNS_B)
        refreshed = self.run_icon("check", mode="ok")
        self.assertEqual(refreshed.returncode, 0, refreshed.stderr)

        # Replacing AppIcon.icns directly without updating the digest also fails.
        (self.bundle_src / "AppIcon.icns").write_bytes(VALID_ICNS_A)
        stale_icns = self.run_icon("check", mode="missing")
        self.assertNotEqual(stale_icns.returncode, 0)
        self.assertIn("does not match", stale_icns.stderr)

    def test_check_missing_actool_skips_locally_and_on_non_darwin_ci_but_fails_darwin_ci(self) -> None:
        local = self.run_icon("check", mode="missing", ci=False)
        self.assertEqual(local.returncode, 0, local.stderr)

        ci = self.run_icon("check", mode="missing", ci=True)
        if sys.platform == "darwin":
            self.assertNotEqual(ci.returncode, 0)
            self.assertIn("CI", ci.stderr)
        else:
            self.assertEqual(ci.returncode, 0, ci.stderr)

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
