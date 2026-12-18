#!/usr/bin/env python3
"""Generate the Windows and Linux desktop app icons from the SVG sources.

    python scripts/build-icons.py [--check] [--bundle-dir DIR]

Reads `apps/desktop/bundle/icon.svg` (full-bleed 100x100 tile) and
`apps/desktop/bundle/icon-symbolic.svg` (single-colour Linux symbolic mark) and
generates:

- `apps/desktop/bundle/icon.ico`: full-bleed Windows ICO with 16, 20, 24, 32,
  40, 48 and 64 px 32-bit BGRA DIBs (with 1-bpp AND masks) and a 256 px PNG.
- `apps/desktop/bundle/hicolor/scalable/apps/dev.ritornel.desktop.svg`: Linux
  scalable SVG framed on a 128x128 canvas with an 8 px margin (6.25% per side,
  87.5% tile).
- `apps/desktop/bundle/hicolor/symbolic/apps/dev.ritornel.desktop-symbolic.svg`:
  Linux symbolic SVG copied from `icon-symbolic.svg`.
- `apps/desktop/bundle/hicolor/{16,24,32,48,64,128,256,512}x.../apps/dev.ritornel.desktop.png`:
  standard hicolor PNGs rasterised from the Linux scalable SVG.

Rasterisation uses the pinned `resvg` binary from `mise.toml` so output bytes
are deterministic across repeated runs. Pass `--check` to verify committed
icons match the SVG sources without writing any files.
"""

from __future__ import annotations

import argparse
import pathlib
import shutil
import struct
import subprocess
import sys
import xml.etree.ElementTree as ET
import zlib

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_BUNDLE_DIR = ROOT / "apps" / "desktop" / "bundle"
APP_ID = "dev.ritornel.desktop"
SVG_NS = "http://www.w3.org/2000/svg"
PNG_SIG = b"\x89PNG\r\n\x1a\n"

WINDOWS_SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
LINUX_PNG_SIZES = (16, 24, 32, 48, 64, 128, 256, 512)
# 8 px margin on a 128 px canvas (6.25% per side, 112x112 = 87.5% tile).
# Aligns to exact integer pixels at 16, 32, 48, 64, 128, 256 and 512 px;
# 24 px has a symmetric 1.5 px margin.
LINUX_CANVAS = 128
LINUX_MARGIN = 8


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    return b if pb <= pc else c


def check_rgba_png_header(data: bytes, expected_size: int, label: str) -> None:
    if len(data) < 33 or data[:8] != PNG_SIG:
        raise ValueError(f"{label}: not a PNG file")
    length, kind = struct.unpack_from(">I4s", data, 8)
    if kind != b"IHDR" or length != 13:
        raise ValueError(f"{label}: missing IHDR")
    width, height, depth, color, comp, filt, interlace = struct.unpack_from(">IIBBBBB", data, 16)
    if (depth, color, comp, filt, interlace) != (8, 6, 0, 0, 0):
        raise ValueError(
            f"{label}: expected non-interlaced 8-bit RGBA PNG, "
            f"got depth={depth} color={color} interlace={interlace}"
        )
    if (width, height) != (expected_size, expected_size):
        raise ValueError(
            f"{label}: rendered {width}x{height}, expected {expected_size}x{expected_size}"
        )


def decode_rgba_png(data: bytes, label: str) -> tuple[int, int, bytes]:
    if data[:8] != PNG_SIG:
        raise ValueError(f"{label}: not a PNG file")
    pos = 8
    width = height = 0
    idat = bytearray()
    while pos + 12 <= len(data):
        length, kind = struct.unpack_from(">I4s", data, pos)
        if pos + 12 + length > len(data):
            raise ValueError(f"{label}: truncated PNG chunk {kind!r}")
        chunk = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width, height, depth, color, comp, filt, interlace = struct.unpack(">IIBBBBB", chunk)
            if (depth, color, comp, filt, interlace) != (8, 6, 0, 0, 0):
                raise ValueError(
                    f"{label}: expected non-interlaced 8-bit RGBA PNG, "
                    f"got depth={depth} color={color} interlace={interlace}"
                )
        elif kind == b"IDAT":
            idat.extend(chunk)
        elif kind == b"IEND":
            break
    if width <= 0 or height <= 0:
        raise ValueError(f"{label}: missing IHDR")

    raw = zlib.decompress(bytes(idat))
    stride = width * 4
    expected = height * (1 + stride)
    if len(raw) != expected:
        raise ValueError(f"{label}: decoded {len(raw)} bytes, expected {expected}")

    out = bytearray(height * stride)
    prev = bytes(stride)
    for y in range(height):
        row_start = y * (1 + stride)
        ftype = raw[row_start]
        src_row = raw[row_start + 1 : row_start + 1 + stride]
        cur = bytearray(stride)
        if ftype == 0:
            cur[:] = src_row
        elif ftype == 1:
            for i in range(stride):
                left = cur[i - 4] if i >= 4 else 0
                cur[i] = (src_row[i] + left) & 0xFF
        elif ftype == 2:
            for i in range(stride):
                cur[i] = (src_row[i] + prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(stride):
                left = cur[i - 4] if i >= 4 else 0
                cur[i] = (src_row[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(stride):
                left = cur[i - 4] if i >= 4 else 0
                up = prev[i]
                up_left = prev[i - 4] if i >= 4 else 0
                cur[i] = (src_row[i] + _paeth(left, up, up_left)) & 0xFF
        else:
            raise ValueError(f"{label}: unknown PNG filter {ftype}")
        out[y * stride : (y + 1) * stride] = cur
        prev = bytes(cur)
    return width, height, bytes(out)


def encode_dib_32(size: int, rgba: bytes) -> bytes:
    """Encode a 32-bit BGRA ICO DIB (BITMAPINFOHEADER + XOR bitmap + 1-bpp AND mask)."""
    and_stride = ((size + 31) // 32) * 4
    xor_bytes = bytearray(size * size * 4)
    and_bytes = bytearray(and_stride * size)
    for y in range(size):
        src_y = size - 1 - y
        src_row = src_y * size * 4
        dst_row = y * size * 4
        and_row = y * and_stride
        for x in range(size):
            soff = src_row + x * 4
            doff = dst_row + x * 4
            r, g, b, a = rgba[soff], rgba[soff + 1], rgba[soff + 2], rgba[soff + 3]
            xor_bytes[doff] = b
            xor_bytes[doff + 1] = g
            xor_bytes[doff + 2] = r
            xor_bytes[doff + 3] = a
            if a == 0:
                and_bytes[and_row + (x >> 3)] |= 0x80 >> (x & 7)
    header = struct.pack(
        "<IiiHHIIiiII",
        40,
        size,
        size * 2,
        1,
        32,
        0,
        len(xor_bytes) + len(and_bytes),
        0,
        0,
        0,
        0,
    )
    return header + bytes(xor_bytes) + bytes(and_bytes)


def find_resvg() -> str:
    binary = shutil.which("resvg")
    if binary is None:
        raise RuntimeError(
            "resvg not found on PATH; run `mise install` and invoke via `mise run icons`"
        )
    return binary


def rasterise_svg(resvg: str, svg_bytes: bytes, size: int) -> bytes:
    done = subprocess.run(
        [
            resvg,
            "--skip-system-fonts",
            "--quiet",
            "-w",
            str(size),
            "-h",
            str(size),
            "-",
            "-c",
        ],
        input=svg_bytes,
        capture_output=True,
        check=False,
    )
    if done.returncode != 0:
        detail = done.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"resvg failed at {size}x{size} (exit {done.returncode}): {detail}")
    return done.stdout


def build_linux_scalable_svg(source_svg: bytes) -> bytes:
    ET.register_namespace("", SVG_NS)
    root = ET.fromstring(source_svg)
    if root.tag != f"{{{SVG_NS}}}svg":
        raise ValueError(f"icon.svg: expected SVG root element, got {root.tag!r}")
    raw_vb = root.attrib.get("viewBox", "")
    parts = raw_vb.replace(",", " ").split()
    if len(parts) != 4:
        raise ValueError(f"icon.svg: expected 4-number viewBox, got {raw_vb!r}")
    vx, vy, vw, vh = (float(p) for p in parts)
    if vx != 0.0 or vy != 0.0 or vw <= 0.0 or vw != vh:
        raise ValueError(f"icon.svg: expected square viewBox from origin, got {raw_vb!r}")

    tile = LINUX_CANVAS - 2 * LINUX_MARGIN
    scale = tile / vw
    out = ET.Element(
        f"{{{SVG_NS}}}svg",
        {
            "width": str(LINUX_CANVAS),
            "height": str(LINUX_CANVAS),
            "viewBox": f"0 0 {LINUX_CANVAS} {LINUX_CANVAS}",
        },
    )
    group = ET.Element(
        f"{{{SVG_NS}}}g",
        {"transform": f"translate({LINUX_MARGIN} {LINUX_MARGIN}) scale({scale:g})"},
    )
    for child in list(root):
        if child.tag == f"{{{SVG_NS}}}defs":
            out.append(child)
        else:
            group.append(child)
    out.append(group)
    ET.indent(out, space="  ")
    return (ET.tostring(out, encoding="unicode") + "\n").encode("utf-8")


def validate_symbolic_svg(resvg: str, source_svg: bytes) -> bytes:
    root = ET.fromstring(source_svg)
    if root.tag != f"{{{SVG_NS}}}svg":
        raise ValueError(f"icon-symbolic.svg: expected SVG root element, got {root.tag!r}")
    # Verify resvg rasterises the symbolic mark cleanly as a sanity check.
    png = rasterise_svg(resvg, source_svg, 16)
    check_rgba_png_header(png, 16, "icon-symbolic.svg@16")
    return source_svg


def build_ico(resvg: str, source_svg: bytes) -> bytes:
    images: list[tuple[int, bytes]] = []
    for size in WINDOWS_SIZES:
        png = rasterise_svg(resvg, source_svg, size)
        if size >= 256:
            check_rgba_png_header(png, size, f"icon.svg@{size}")
            payload = png
        else:
            w, h, rgba = decode_rgba_png(png, f"icon.svg@{size}")
            if (w, h) != (size, size):
                raise ValueError(f"icon.svg@{size}: rendered {w}x{h}, expected {size}x{size}")
            payload = encode_dib_32(size, rgba)
        images.append((size, payload))

    header = struct.pack("<HHH", 0, 1, len(images))
    directory = bytearray()
    offset = 6 + 16 * len(images)
    for size, payload in images:
        dim = 0 if size >= 256 else size
        directory.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
        offset += len(payload)
    return header + bytes(directory) + b"".join(payload for _, payload in images)


def render_all(bundle_dir: pathlib.Path, resvg: str) -> dict[pathlib.Path, bytes]:
    icon_src = bundle_dir / "icon.svg"
    symbolic_src = bundle_dir / "icon-symbolic.svg"
    if not icon_src.is_file():
        raise FileNotFoundError(f"missing source SVG: {icon_src}")
    if not symbolic_src.is_file():
        raise FileNotFoundError(f"missing symbolic SVG: {symbolic_src}")

    icon_bytes = icon_src.read_bytes()
    symbolic_bytes = symbolic_src.read_bytes()

    outputs: dict[pathlib.Path, bytes] = {}
    outputs[pathlib.Path("icon.ico")] = build_ico(resvg, icon_bytes)

    scalable = build_linux_scalable_svg(icon_bytes)
    outputs[pathlib.Path("hicolor/scalable/apps") / f"{APP_ID}.svg"] = scalable
    outputs[pathlib.Path("hicolor/symbolic/apps") / f"{APP_ID}-symbolic.svg"] = (
        validate_symbolic_svg(resvg, symbolic_bytes)
    )
    for size in LINUX_PNG_SIZES:
        png = rasterise_svg(resvg, scalable, size)
        check_rgba_png_header(png, size, f"linux@{size}")
        outputs[pathlib.Path(f"hicolor/{size}x{size}/apps/{APP_ID}.png")] = png
    return outputs


def existing_hicolor_files(bundle_dir: pathlib.Path) -> set[pathlib.Path]:
    hicolor = bundle_dir / "hicolor"
    if not hicolor.is_dir():
        return set()
    return {
        path.relative_to(bundle_dir)
        for path in hicolor.rglob("*")
        if path.is_file()
    }


def check_outputs(bundle_dir: pathlib.Path, expected: dict[pathlib.Path, bytes]) -> list[str]:
    problems: list[str] = []
    for rel, content in sorted(expected.items()):
        path = bundle_dir / rel
        if not path.is_file():
            problems.append(f"missing {rel.as_posix()}")
        elif path.read_bytes() != content:
            problems.append(f"stale {rel.as_posix()}")
    expected_hicolor = {rel for rel in expected if rel.parts[0] == "hicolor"}
    for extra in sorted(existing_hicolor_files(bundle_dir) - expected_hicolor):
        problems.append(f"unexpected {extra.as_posix()}")
    return problems


def write_outputs(bundle_dir: pathlib.Path, expected: dict[pathlib.Path, bytes]) -> None:
    expected_hicolor = {rel for rel in expected if rel.parts[0] == "hicolor"}
    for rel, content in sorted(expected.items()):
        path = bundle_dir / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
    for extra in sorted(existing_hicolor_files(bundle_dir) - expected_hicolor):
        (bundle_dir / extra).unlink()
    hicolor = bundle_dir / "hicolor"
    if hicolor.is_dir():
        for directory in sorted(
            (p for p in hicolor.rglob("*") if p.is_dir()),
            key=lambda p: len(p.parts),
            reverse=True,
        ):
            if not any(directory.iterdir()):
                directory.rmdir()


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Generate or check the Windows and Linux desktop app icons from SVG sources"
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify committed icon files match the SVG sources without writing",
    )
    parser.add_argument(
        "--bundle-dir",
        type=pathlib.Path,
        default=DEFAULT_BUNDLE_DIR,
        help="Path to the desktop bundle directory (default: apps/desktop/bundle)",
    )
    args = parser.parse_args()

    try:
        resvg = find_resvg()
        expected = render_all(args.bundle_dir, resvg)
    except (OSError, RuntimeError, ValueError, ET.ParseError) as error:
        print(f"build-icons: {error}", file=sys.stderr)
        sys.exit(1)

    if args.check:
        problems = check_outputs(args.bundle_dir, expected)
        if problems:
            print(
                "build-icons: committed icons do not match SVG sources (run `mise run icons`):",
                file=sys.stderr,
            )
            for problem in problems:
                print(f"  - {problem}", file=sys.stderr)
            sys.exit(1)
        print(f"build-icons: {len(expected)} generated icon files match SVG sources")
        return

    write_outputs(args.bundle_dir, expected)
    ico_bytes = len(expected[pathlib.Path("icon.ico")])
    print(
        f"build-icons: wrote {len(expected)} files under {args.bundle_dir} "
        f"(icon.ico={ico_bytes} bytes, windows={list(WINDOWS_SIZES)}, "
        f"linux_pngs={list(LINUX_PNG_SIZES)})"
    )


if __name__ == "__main__":
    main()
