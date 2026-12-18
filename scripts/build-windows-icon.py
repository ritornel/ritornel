#!/usr/bin/env python3
"""Generate `apps/desktop/bundle/icon.ico` from `apps/desktop/bundle/icon.png`.

    python scripts/build-windows-icon.py [source.png [output.ico]]

Finds the solid tile bounding box in the source PNG (alpha >= 128, expanded by
1 source pixel per side to preserve anti-aliased edge pixels, required to be
square), crops the transparent macOS margin so the tile fills the Windows icon
canvas edge to edge, and downsamples to 16, 20, 24, 32, 40, 48, 64 and 256 px
32-bit RGBA with exact premultiplied-alpha box filtering. Sizes under 256 px
are stored as 32-bit BGRA DIBs with an AND mask; 256 px is stored as a PNG,
keeping the icon compact.
"""

from __future__ import annotations

import argparse
import pathlib
import struct
import zlib

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_SRC = ROOT / "apps" / "desktop" / "bundle" / "icon.png"
DEFAULT_DST = ROOT / "apps" / "desktop" / "bundle" / "icon.ico"
SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
PNG_SIG = b"\x89PNG\r\n\x1a\n"
TILE_ALPHA_THRESHOLD = 128  # Ignore faint outer shadow/haze when finding the solid tile.
TILE_AA_PAD = 1


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    return b if pb <= pc else c


def read_rgba_png(path: pathlib.Path) -> tuple[int, int, bytes]:
    data = path.read_bytes()
    if data[:8] != PNG_SIG:
        raise ValueError(f"{path}: not a PNG file")
    pos = 8
    width = height = 0
    idat = bytearray()
    while pos + 12 <= len(data):
        length, kind = struct.unpack_from(">I4s", data, pos)
        if pos + 12 + length > len(data):
            raise ValueError(f"{path}: truncated PNG chunk {kind!r}")
        chunk = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width, height, depth, color, comp, filt, interlace = struct.unpack(">IIBBBBB", chunk)
            if (depth, color, comp, filt, interlace) != (8, 6, 0, 0, 0):
                raise ValueError(
                    f"{path}: expected non-interlaced 8-bit RGBA PNG, "
                    f"got depth={depth} color={color} interlace={interlace}"
                )
        elif kind == b"IDAT":
            idat.extend(chunk)
        elif kind == b"IEND":
            break
    if width <= 0 or height <= 0:
        raise ValueError(f"{path}: missing IHDR")

    raw = zlib.decompress(bytes(idat))
    stride = width * 4
    expected = height * (1 + stride)
    if len(raw) != expected:
        raise ValueError(f"{path}: decoded {len(raw)} bytes, expected {expected}")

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
            raise ValueError(f"{path}: unknown PNG filter {ftype}")
        out[y * stride : (y + 1) * stride] = cur
        prev = bytes(cur)
    return width, height, bytes(out)


def _axis_weights(src_n: int, dst_n: int) -> list[list[tuple[int, float]]]:
    scale = src_n / dst_n
    rows: list[list[tuple[int, float]]] = []
    for d in range(dst_n):
        x0 = d * scale
        x1 = (d + 1) * scale
        start = int(x0)
        end = min(src_n - 1, int(x1 - 1e-12))
        weights: list[tuple[int, float]] = []
        for s in range(start, end + 1):
            overlap = min(x1, s + 1.0) - max(x0, float(s))
            if overlap > 0.0:
                weights.append((s, overlap / scale))
        rows.append(weights)
    return rows


def downsample_box(width: int, height: int, rgba: bytes, dst: int) -> bytes:
    """Exact area-box downsampling in premultiplied RGBA."""
    x_weights = _axis_weights(width, dst)
    y_weights = _axis_weights(height, dst)

    # Convert source pixels to premultiplied RGBA floats and resample horizontally.
    horiz = [0.0] * (height * dst * 4)
    for y in range(height):
        src_row = y * width * 4
        dst_row = y * dst * 4
        for dx, ws in enumerate(x_weights):
            pr = pg = pb = pa = 0.0
            for sx, w in ws:
                off = src_row + sx * 4
                a = rgba[off + 3] / 255.0
                wa = w * a
                pr += (rgba[off] / 255.0) * wa
                pg += (rgba[off + 1] / 255.0) * wa
                pb += (rgba[off + 2] / 255.0) * wa
                pa += wa
            doff = dst_row + dx * 4
            horiz[doff] = pr
            horiz[doff + 1] = pg
            horiz[doff + 2] = pb
            horiz[doff + 3] = pa

    # Resample vertically and unpremultiply back to straight 8-bit RGBA.
    out = bytearray(dst * dst * 4)
    row_floats = dst * 4
    for dy, ws in enumerate(y_weights):
        out_row = dy * dst * 4
        for dx in range(dst):
            pr = pg = pb = pa = 0.0
            col = dx * 4
            for sy, w in ws:
                off = sy * row_floats + col
                pr += horiz[off] * w
                pg += horiz[off + 1] * w
                pb += horiz[off + 2] * w
                pa += horiz[off + 3] * w
            doff = out_row + col
            if pa > 1e-6:
                r = min(255, max(0, round((pr / pa) * 255.0)))
                g = min(255, max(0, round((pg / pa) * 255.0)))
                b = min(255, max(0, round((pb / pa) * 255.0)))
                a = min(255, max(0, round(pa * 255.0)))
                out[doff] = r
                out[doff + 1] = g
                out[doff + 2] = b
                out[doff + 3] = a
    return bytes(out)


def _png_chunk(kind: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(kind + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", crc)


def encode_rgba_png(size: int, rgba: bytes) -> bytes:
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    stride = size * 4
    raw = bytearray()
    for y in range(size):
        raw.append(0)
        raw.extend(rgba[y * stride : (y + 1) * stride])
    idat = zlib.compress(bytes(raw), level=9)
    return (
        PNG_SIG
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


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


def crop_tile(width: int, height: int, rgba: bytes) -> tuple[int, int, int, bytes]:
    """Crop transparent outer margin to the solid tile's square bounding box."""
    min_x, min_y, max_x, max_y = width, height, -1, -1
    for y in range(height):
        row = y * width * 4
        for x in range(width):
            if rgba[row + x * 4 + 3] >= TILE_ALPHA_THRESHOLD:
                if x < min_x:
                    min_x = x
                if x > max_x:
                    max_x = x
                if y < min_y:
                    min_y = y
                if y > max_y:
                    max_y = y
    if max_x < min_x:
        raise ValueError("source PNG has no opaque tile pixels (alpha >= 128)")

    x0 = max(0, min_x - TILE_AA_PAD)
    y0 = max(0, min_y - TILE_AA_PAD)
    x1 = min(width, max_x + 1 + TILE_AA_PAD)
    y1 = min(height, max_y + 1 + TILE_AA_PAD)
    bw, bh = x1 - x0, y1 - y0
    if bw != bh:
        raise ValueError(f"detected tile box {bw}x{bh}+{x0}+{y0} is not square")

    out = bytearray(bw * bh * 4)
    row_bytes = bw * 4
    for y in range(bh):
        src_off = ((y0 + y) * width + x0) * 4
        dst_off = y * row_bytes
        out[dst_off : dst_off + row_bytes] = rgba[src_off : src_off + row_bytes]
    return x0, y0, bw, bytes(out)


def build_ico(src: pathlib.Path, dst: pathlib.Path) -> tuple[int, int, int]:
    width, height, rgba = read_rgba_png(src)
    x0, y0, side, cropped = crop_tile(width, height, rgba)
    if side < max(SIZES):
        raise ValueError(f"{src}: cropped tile {side}x{side} is smaller than {max(SIZES)}px")

    images: list[tuple[int, bytes]] = []
    for size in SIZES:
        resized = downsample_box(side, side, cropped, size)
        payload = encode_rgba_png(size, resized) if size >= 256 else encode_dib_32(size, resized)
        images.append((size, payload))

    header = struct.pack("<HHH", 0, 1, len(images))
    directory = bytearray()
    offset = 6 + 16 * len(images)
    for size, payload in images:
        dim = 0 if size >= 256 else size
        directory.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
        offset += len(payload)

    dst.write_bytes(header + bytes(directory) + b"".join(payload for _, payload in images))
    return x0, y0, side


def main() -> None:
    parser = argparse.ArgumentParser(description="Build the Windows desktop icon.ico from icon.png")
    parser.add_argument("source", type=pathlib.Path, nargs="?", default=DEFAULT_SRC)
    parser.add_argument("output", type=pathlib.Path, nargs="?", default=DEFAULT_DST)
    args = parser.parse_args()
    x0, y0, side = build_ico(args.source, args.output)
    print(
        f"wrote {args.output} ({args.output.stat().st_size} bytes, "
        f"crop={side}x{side}+{x0}+{y0}, sizes={list(SIZES)})"
    )


if __name__ == "__main__":
    main()
