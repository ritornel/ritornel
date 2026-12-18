"""Exercise scripts/build-icons.py generation, geometry, determinism, and --check drift."""

from __future__ import annotations

import importlib.util
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parent
BUNDLE_SRC = SCRIPTS.parent / "apps" / "desktop" / "bundle"
BUILD_ICONS = SCRIPTS / "build-icons.py"
PNG_SIG = b"\x89PNG\r\n\x1a\n"
WINDOWS_SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
LINUX_PNG_SIZES = (16, 24, 32, 48, 64, 128, 256, 512)


def _load_build_icons():
    spec = importlib.util.spec_from_file_location("build_icons", BUILD_ICONS)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


BUILD_MOD = _load_build_icons()


def _opaque_bbox(size: int, rgba: bytes) -> tuple[int, int, int, int]:
    min_x, min_y, max_x, max_y = size, size, -1, -1
    for y in range(size):
        row = y * size * 4
        for x in range(size):
            if rgba[row + x * 4 + 3] >= 128:
                min_x = min(min_x, x)
                max_x = max(max_x, x)
                min_y = min(min_y, y)
                max_y = max(max_y, y)
    return min_x, min_y, max_x - min_x + 1, max_y - min_y + 1


class BuildIconsTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="ritornel-icons-test-")
        self.addCleanup(tmp.cleanup)
        self.bundle = pathlib.Path(tmp.name) / "bundle"
        self.bundle.mkdir()
        shutil.copy2(BUNDLE_SRC / "icon.svg", self.bundle / "icon.svg")
        shutil.copy2(BUNDLE_SRC / "icon-symbolic.svg", self.bundle / "icon-symbolic.svg")

    def run_builder(self, *extra: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(BUILD_ICONS), "--bundle-dir", str(self.bundle), *extra],
            capture_output=True,
            text=True,
            timeout=60,
        )

    def snapshot_files(self) -> dict[str, bytes]:
        return {
            path.relative_to(self.bundle).as_posix(): path.read_bytes()
            for path in sorted(self.bundle.rglob("*"))
            if path.is_file()
        }

    def test_regenerate_is_byte_identical(self) -> None:
        first = self.run_builder()
        self.assertEqual(first.returncode, 0, first.stderr)
        snap1 = self.snapshot_files()

        second = self.run_builder()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(snap1, self.snapshot_files())

        ok = self.run_builder("--check")
        self.assertEqual(ok.returncode, 0, ok.stderr)

    def test_ico_contains_full_bleed_sizes_and_encodings(self) -> None:
        res = self.run_builder()
        self.assertEqual(res.returncode, 0, res.stderr)
        ico = (self.bundle / "icon.ico").read_bytes()

        reserved, kind, count = struct.unpack_from("<HHH", ico, 0)
        self.assertEqual((reserved, kind, count), (0, 1, len(WINDOWS_SIZES)))

        found_sizes = []
        for i in range(count):
            w, h, _, _, planes, bpp, size, offset = struct.unpack_from("<BBBBHHII", ico, 6 + i * 16)
            dim = w or 256
            self.assertEqual((dim, h or 256, planes, bpp), (dim, dim, 1, 32))
            payload = ico[offset : offset + size]
            if dim >= 256:
                self.assertTrue(payload.startswith(PNG_SIG))
                pw, ph, rgba = BUILD_MOD.decode_rgba_png(payload, f"ico@{dim}")
                self.assertEqual((pw, ph), (dim, dim))
            else:
                self.assertEqual(struct.unpack_from("<I", payload, 0)[0], 40)
                xor = payload[40 : 40 + dim * dim * 4]
                rgba_buf = bytearray(dim * dim * 4)
                for y in range(dim):
                    sy = dim - 1 - y
                    for x in range(dim):
                        so = (sy * dim + x) * 4
                        do = (y * dim + x) * 4
                        rgba_buf[do : do + 4] = bytes(
                            (xor[so + 2], xor[so + 1], xor[so], xor[so + 3])
                        )
                rgba = bytes(rgba_buf)
            # Full-bleed Windows tile reaches every edge of the canvas.
            self.assertEqual(_opaque_bbox(dim, rgba), (0, 0, dim, dim))
            found_sizes.append(dim)
        self.assertEqual(tuple(found_sizes), WINDOWS_SIZES)

    def test_linux_hicolor_layout_and_margin(self) -> None:
        res = self.run_builder()
        self.assertEqual(res.returncode, 0, res.stderr)
        snap = self.snapshot_files()

        self.assertIn("hicolor/scalable/apps/dev.ritornel.desktop.svg", snap)
        self.assertIn("hicolor/symbolic/apps/dev.ritornel.desktop-symbolic.svg", snap)
        for size in LINUX_PNG_SIZES:
            key = f"hicolor/{size}x{size}/apps/dev.ritornel.desktop.png"
            self.assertIn(key, snap)
            BUILD_MOD.check_rgba_png_header(snap[key], size, key)

        # 8 px margin on a 128 px canvas gives a 112x112 tile at (+8, +8).
        png128 = snap["hicolor/128x128/apps/dev.ritornel.desktop.png"]
        w, h, rgba = BUILD_MOD.decode_rgba_png(png128, "linux@128")
        self.assertEqual((w, h), (128, 128))
        self.assertEqual(_opaque_bbox(128, rgba), (8, 8, 112, 112))

    def test_check_detects_modified_generated_file(self) -> None:
        self.assertEqual(self.run_builder().returncode, 0)
        ico_path = self.bundle / "icon.ico"
        ico = ico_path.read_bytes()
        ico_path.write_bytes(ico[:-1] + bytes([ico[-1] ^ 0xFF]))

        stale = self.run_builder("--check")
        self.assertNotEqual(stale.returncode, 0)
        self.assertIn("stale icon.ico", stale.stderr)

    def test_check_detects_modified_source_svg(self) -> None:
        self.assertEqual(self.run_builder().returncode, 0)
        src_path = self.bundle / "icon.svg"
        src = src_path.read_text(encoding="utf-8")
        src_path.write_text(src.replace("#8187f5", "#8187f4"), encoding="utf-8")

        stale = self.run_builder("--check")
        self.assertNotEqual(stale.returncode, 0)
        self.assertIn("stale icon.ico", stale.stderr)

    def test_check_detects_and_regenerate_prunes_unexpected_hicolor_file(self) -> None:
        self.assertEqual(self.run_builder().returncode, 0)
        extra = self.bundle / "hicolor/96x96/apps/dev.ritornel.desktop.png"
        extra.parent.mkdir(parents=True)
        extra.write_bytes(b"stale")

        stale = self.run_builder("--check")
        self.assertNotEqual(stale.returncode, 0)
        self.assertIn("unexpected hicolor/96x96/apps/dev.ritornel.desktop.png", stale.stderr)

        regen = self.run_builder()
        self.assertEqual(regen.returncode, 0, regen.stderr)
        self.assertFalse(extra.exists())
        self.assertFalse((self.bundle / "hicolor/96x96").exists())
        self.assertEqual(self.run_builder("--check").returncode, 0)


if __name__ == "__main__":
    unittest.main()
