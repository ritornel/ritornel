#!/usr/bin/env python3
"""Compile, bundle, and verify Ritornel's macOS Icon Composer app icon.

Subcommands:
  bundle --bundle <Ritornel.app>  Compile AppIcon.icon with actool when
                                  available (writing Assets.car, AppIcon.icns,
                                  and CFBundleIconName/CFBundleIconFile), or
                                  bundle the committed AppIcon.icns fallback
                                  without CFBundleIconName when actool is
                                  unavailable or cannot compile .icon files.
  check                           Verify Info.plist icon keys, committed
                                  AppIcon.icns structure, and the input digest
                                  manifest (AppIcon.icns.sha256) on all
                                  platforms. On macOS with actool, also compile
                                  AppIcon.icon with no warnings or errors and
                                  verify the compiled AppIcon.icns structurally.
                                  Fails on macOS CI if actool is unavailable.
  update                          Recompile AppIcon.icon with actool, update
                                  apps/desktop/bundle/AppIcon.icns, and refresh
                                  apps/desktop/bundle/AppIcon.icns.sha256.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path
from typing import Any

ICON_NAME = "AppIcon"
BUNDLE_DIR = Path("apps/desktop/bundle")
ICON_DOC = BUNDLE_DIR / "AppIcon.icon"
FALLBACK_ICNS = BUNDLE_DIR / "AppIcon.icns"
DIGEST_FILE = BUNDLE_DIR / "AppIcon.icns.sha256"
INFO_PLIST = BUNDLE_DIR / "Info.plist"

ICNS_IMAGE_TAGS: dict[bytes, int] = {
    b"ic04": 16,
    b"ic05": 32,
    b"ic07": 128,
    b"ic08": 256,
    b"ic09": 512,
    b"ic10": 1024,
    b"ic11": 32,
    b"ic12": 64,
    b"ic13": 256,
    b"ic14": 512,
}
ICNS_METADATA_TAGS = frozenset({b"TOC ", b"icnV", b"info", b"name"})
REQUIRED_ICNS_SIZES = frozenset({16, 32, 128, 256})
PNG_SIG = b"\x89PNG\r\n\x1a\n"
PNG_CHANNELS = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}


class IconError(RuntimeError):
    """Raised when icon sources, compilation, or freshness checks fail."""


def find_actool() -> str | None:
    """Return the path to `actool` via `xcrun`, or None when unavailable."""
    try:
        res = subprocess.run(
            ["xcrun", "--find", "actool"],
            capture_output=True,
            text=True,
            check=False,
        )
    except FileNotFoundError:
        return None
    if res.returncode != 0:
        return None
    path = res.stdout.strip()
    if not path or not os.access(path, os.X_OK):
        return None
    return path


def read_actool_version() -> str:
    """Return a concise actool version string for diagnostics."""
    try:
        res = subprocess.run(
            ["xcrun", "actool", "--version", "--output-format", "xml1"],
            capture_output=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            data = plistlib.loads(res.stdout)
            ver = data.get("com.apple.actool.version", {}) if isinstance(data, dict) else {}
            short = ver.get("short-bundle-version")
            build = ver.get("bundle-version")
            if short and build:
                return f"{short} ({build})"
            if short:
                return str(short)
    except (OSError, plistlib.InvalidFileException, ValueError):
        pass
    return "unknown"


def load_plist(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise IconError(f"missing plist: {path}")
    try:
        with path.open("rb") as fh:
            data = plistlib.load(fh)
    except (OSError, plistlib.InvalidFileException, ValueError) as exc:
        raise IconError(f"failed to parse plist {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise IconError(f"plist root is not a dictionary: {path}")
    return data


def _decode_icns_rle(buf: bytes) -> bytes:
    """Decode Apple ICNS PackBits RLE payload (used by ic04 ARGB chunks)."""
    out = bytearray()
    i = 0
    n = len(buf)
    while i < n:
        ctrl = buf[i]
        i += 1
        if ctrl & 0x80:
            run_len = ctrl - 125
            if i >= n:
                raise IconError("truncated ICNS ARGB RLE run")
            out.extend(bytes([buf[i]]) * run_len)
            i += 1
        else:
            lit_len = ctrl + 1
            if i + lit_len > n:
                raise IconError("truncated ICNS ARGB RLE literal")
            out.extend(buf[i : i + lit_len])
            i += lit_len
    return bytes(out)


def _verify_png(payload: bytes, label: str) -> tuple[int, int]:
    """Validate PNG signature, CRCs, IHDR, IEND, and IDAT decompression."""
    if not payload.startswith(PNG_SIG):
        raise IconError(f"{label}: invalid PNG signature")
    pos = len(PNG_SIG)
    width = height = bit_depth = color_type = None
    idat = bytearray()
    saw_iend = False
    while pos + 12 <= len(payload):
        length, ctype = struct.unpack(">I4s", payload[pos : pos + 8])
        pos += 8
        if pos + length + 4 > len(payload):
            raise IconError(f"{label}: truncated PNG chunk {ctype!r}")
        chunk_data = payload[pos : pos + length]
        pos += length
        (crc,) = struct.unpack(">I", payload[pos : pos + 4])
        pos += 4
        if (zlib.crc32(ctype + chunk_data) & 0xFFFFFFFF) != crc:
            raise IconError(f"{label}: bad PNG CRC in {ctype!r}")
        if ctype == b"IHDR":
            if length != 13:
                raise IconError(f"{label}: invalid IHDR length {length}")
            width, height, bit_depth, color_type, comp, filt, interlace = struct.unpack(
                ">IIBBBBB", chunk_data
            )
            if comp != 0 or filt != 0 or interlace not in (0, 1):
                raise IconError(f"{label}: unsupported PNG header parameters")
        elif ctype == b"IDAT":
            idat.extend(chunk_data)
        elif ctype == b"IEND":
            saw_iend = True
            break
    if not saw_iend or not width or not height or color_type not in PNG_CHANNELS:
        raise IconError(f"{label}: incomplete PNG image")
    try:
        raw = zlib.decompress(bytes(idat))
    except zlib.error as exc:
        raise IconError(f"{label}: corrupt PNG IDAT stream: {exc}") from exc
    if interlace == 0:
        row_bytes = (width * PNG_CHANNELS[color_type] * bit_depth + 7) // 8
        expected_len = height * (1 + row_bytes)
        if len(raw) != expected_len:
            raise IconError(
                f"{label}: decoded PNG byte length {len(raw)} != expected {expected_len}"
            )
    return width, height


def verify_icns(data: bytes, label: str) -> list[str]:
    """Structurally verify an ICNS file and return per-chunk summaries."""
    if len(data) < 8:
        raise IconError(f"{label}: file too short ({len(data)} bytes)")
    magic, total = struct.unpack(">4sI", data[:8])
    if magic != b"icns" or total != len(data):
        raise IconError(f"{label}: invalid ICNS header (magic={magic!r}, declared={total}, actual={len(data)})")

    pos = 8
    found_sizes: set[int] = set()
    summaries: list[str] = []
    while pos < len(data):
        if pos + 8 > len(data):
            raise IconError(f"{label}: truncated ICNS chunk header at offset {pos}")
        tag, size = struct.unpack(">4sI", data[pos : pos + 8])
        if size < 8 or pos + size > len(data):
            raise IconError(f"{label}: invalid chunk size {size} for {tag!r}")
        payload = data[pos + 8 : pos + size]
        pos += size

        if tag in ICNS_METADATA_TAGS:
            continue
        if tag not in ICNS_IMAGE_TAGS:
            raise IconError(f"{label}: unexpected ICNS chunk tag {tag!r}")

        expected_px = ICNS_IMAGE_TAGS[tag]
        tag_name = tag.decode("latin1")
        if payload.startswith(PNG_SIG):
            w, h = _verify_png(payload, f"{label}:{tag_name}")
            if (w, h) != (expected_px, expected_px):
                raise IconError(
                    f"{label}:{tag_name}: PNG dimensions {w}x{h} != expected {expected_px}x{expected_px}"
                )
        elif payload.startswith(b"ARGB"):
            decoded = _decode_icns_rle(payload[4:])
            expected_bytes = expected_px * expected_px * 4
            if len(decoded) != expected_bytes:
                raise IconError(
                    f"{label}:{tag_name}: ARGB decoded length {len(decoded)} != {expected_bytes}"
                )
        else:
            raise IconError(f"{label}:{tag_name}: unsupported image encoding {payload[:4]!r}")

        found_sizes.add(expected_px)
        digest = hashlib.sha256(payload).hexdigest()[:8]
        summaries.append(f"{tag_name}:{expected_px}={size}/{digest}")

    missing = sorted(REQUIRED_ICNS_SIZES - found_sizes)
    if missing:
        raise IconError(f"{label}: missing required ICNS sizes {missing} (found {sorted(found_sizes)})")
    return summaries


def compute_digest_manifest(root: Path) -> str:
    """Compute deterministic sha256sum manifest for AppIcon.icon inputs and AppIcon.icns."""
    bundle_dir = root / BUNDLE_DIR
    icon_doc = root / ICON_DOC
    if not (icon_doc / "icon.json").is_file():
        raise IconError(f"missing Icon Composer manifest: {icon_doc / 'icon.json'}")
    fallback = root / FALLBACK_ICNS
    if not fallback.is_file():
        raise IconError(f"missing fallback icon: {fallback}")

    files: list[Path] = [fallback]
    for path in sorted(icon_doc.rglob("*")):
        if path.name == ".DS_Store":
            continue
        if path.is_symlink():
            raise IconError(f"unexpected symlink in {icon_doc}: {path}")
        if path.is_file():
            files.append(path)

    assets_dir = icon_doc / "Assets"
    if not any(assets_dir in p.parents for p in files):
        raise IconError(f"no layer assets found under {assets_dir}")

    entries: list[tuple[str, str]] = []
    for path in files:
        rel = path.relative_to(bundle_dir).as_posix()
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        entries.append((rel, digest))
    entries.sort(key=lambda item: item[0])
    return "".join(f"{digest}  {rel}\n" for rel, digest in entries)


def validate_template(root: Path, *, require_fallback: bool = True) -> str:
    """Validate template Info.plist (and fallback ICNS) and return LSMinimumSystemVersion."""
    info_path = root / INFO_PLIST
    info = load_plist(info_path)
    if info.get("CFBundleIconFile") != ICON_NAME:
        raise IconError(
            f"{info_path} must set CFBundleIconFile to {ICON_NAME!r}, "
            f"got {info.get('CFBundleIconFile')!r}"
        )
    if "CFBundleIconName" in info:
        raise IconError(
            f"{info_path} must not hardcode CFBundleIconName; "
            "it is added only when Assets.car is compiled into the bundle"
        )
    target = info.get("LSMinimumSystemVersion")
    if not isinstance(target, str) or not target.strip():
        raise IconError(f"{info_path} does not declare LSMinimumSystemVersion")

    if require_fallback:
        fallback = root / FALLBACK_ICNS
        if not fallback.is_file():
            raise IconError(f"missing fallback icon: {fallback}")
        verify_icns(fallback.read_bytes(), str(FALLBACK_ICNS))

    return target.strip()


def _format_diagnostics(entries: Any) -> list[str]:
    if not isinstance(entries, list):
        return [str(entries)] if entries else []
    messages: list[str] = []
    for item in entries:
        if isinstance(item, dict):
            desc = item.get("description") or item.get("message") or str(item)
            reason = item.get("failure-reason")
            messages.append(f"{desc} ({reason})" if reason else str(desc))
        else:
            messages.append(str(item))
    return messages


def compile_icon(
    icon_doc: Path,
    out_dir: Path,
    min_deploy: str,
    *,
    fail_on_warnings: bool,
) -> tuple[Path, Path, dict[str, Any], list[str]]:
    """Compile AppIcon.icon with actool; return (Assets.car, AppIcon.icns, partial, warnings)."""
    partial_plist = out_dir / "partial-info.plist"
    cmd = [
        "xcrun",
        "actool",
        str(icon_doc),
        "--compile",
        str(out_dir),
        "--app-icon",
        ICON_NAME,
        "--output-partial-info-plist",
        str(partial_plist),
        "--target-device",
        "mac",
        "--minimum-deployment-target",
        min_deploy,
        "--platform",
        "macosx",
        "--warnings",
        "--errors",
        "--output-format",
        "xml1",
    ]
    res = subprocess.run(cmd, capture_output=True, check=False)

    errors: list[str] = []
    warnings: list[str] = []
    if res.stdout.strip():
        try:
            report = plistlib.loads(res.stdout)
        except (plistlib.InvalidFileException, ValueError) as exc:
            stderr = res.stderr.decode("utf-8", errors="replace").strip()
            raise IconError(
                f"actool returned unparseable output (exit {res.returncode}): {exc}"
                + (f"; stderr: {stderr}" if stderr else "")
            ) from exc
        if isinstance(report, dict):
            for key, value in report.items():
                if not value:
                    continue
                if key.endswith(".errors"):
                    errors.extend(f"{key}: {m}" for m in _format_diagnostics(value))
                elif key.endswith(".warnings"):
                    warnings.extend(f"{key}: {m}" for m in _format_diagnostics(value))

    fatal = errors + (warnings if fail_on_warnings else [])
    if res.returncode != 0 or fatal:
        stderr = res.stderr.decode("utf-8", errors="replace").strip()
        detail = "; ".join(fatal) if fatal else stderr or f"exit {res.returncode}"
        raise IconError(f"actool failed for {icon_doc}: {detail}")

    assets_car = out_dir / "Assets.car"
    icns = out_dir / f"{ICON_NAME}.icns"
    if not assets_car.is_file():
        raise IconError(f"actool did not produce {assets_car.name}")
    if not icns.is_file():
        raise IconError(f"actool did not produce {icns.name}")
    if not partial_plist.is_file():
        raise IconError("actool did not produce partial Info.plist")

    partial = load_plist(partial_plist)
    if partial.get("CFBundleIconName") != ICON_NAME or partial.get("CFBundleIconFile") != ICON_NAME:
        raise IconError(
            f"actool partial Info.plist did not declare expected icon keys: {partial!r}"
        )
    return assets_car, icns, partial, warnings


def _install_fallback(
    root: Path,
    resources: Path,
    info_path: Path,
    info: dict[str, Any],
    reason: str,
) -> None:
    print(
        f"{reason}; bundling static flat fallback AppIcon.icns without Assets.car.",
        file=sys.stderr,
    )
    (resources / "Assets.car").unlink(missing_ok=True)
    shutil.copy2(root / FALLBACK_ICNS, resources / f"{ICON_NAME}.icns")
    if "CFBundleIconName" in info or info.get("CFBundleIconFile") != ICON_NAME:
        info.pop("CFBundleIconName", None)
        info["CFBundleIconFile"] = ICON_NAME
        with info_path.open("wb") as fh:
            plistlib.dump(info, fh, fmt=plistlib.FMT_XML, sort_keys=True)


def cmd_bundle(root: Path, bundle_dir: Path) -> None:
    min_deploy = validate_template(root)
    resources = bundle_dir / "Contents" / "Resources"
    resources.mkdir(parents=True, exist_ok=True)
    info_path = bundle_dir / "Contents" / "Info.plist"
    info = load_plist(info_path)

    if find_actool() is None:
        _install_fallback(root, resources, info_path, info, "actool unavailable")
        return

    with tempfile.TemporaryDirectory(prefix="ritornel-icon-") as tmp:
        try:
            assets_car, icns, partial, warnings = compile_icon(
                root / ICON_DOC,
                Path(tmp),
                min_deploy,
                fail_on_warnings=False,
            )
        except IconError as exc:
            _install_fallback(
                root,
                resources,
                info_path,
                info,
                f"actool could not compile {ICON_DOC} ({exc})",
            )
            return
        for warning in warnings:
            print(f"macos-icon: warning: {warning}", file=sys.stderr)
        shutil.copy2(assets_car, resources / "Assets.car")
        shutil.copy2(icns, resources / f"{ICON_NAME}.icns")
        info.update(partial)
    with info_path.open("wb") as fh:
        plistlib.dump(info, fh, fmt=plistlib.FMT_XML, sort_keys=True)
    print("Compiled macOS app icon with actool.", file=sys.stderr)


def cmd_check(root: Path) -> None:
    min_deploy = validate_template(root)

    digest_path = root / DIGEST_FILE
    if not digest_path.is_file():
        raise IconError(
            f"missing icon digest manifest: {DIGEST_FILE}; "
            "run 'python3 scripts/macos-icon.py update' on macOS to generate it"
        )
    expected_manifest = compute_digest_manifest(root)
    recorded_manifest = digest_path.read_text(encoding="utf-8")
    if recorded_manifest != expected_manifest:
        raise IconError(
            f"{DIGEST_FILE} does not match {ICON_DOC} / {FALLBACK_ICNS}; "
            "run 'python3 scripts/macos-icon.py update' on macOS to refresh AppIcon.icns and its digest"
        )

    if find_actool() is None:
        if sys.platform == "darwin" and os.environ.get("CI"):
            raise IconError("actool is unavailable on macOS CI; cannot verify AppIcon.icon")
        if sys.platform == "darwin":
            print(
                "actool unavailable; verified digest and committed AppIcon.icns, skipping actool compile.",
                file=sys.stderr,
            )
        return

    with tempfile.TemporaryDirectory(prefix="ritornel-icon-check-") as tmp:
        _, compiled_icns, _, _ = compile_icon(
            root / ICON_DOC,
            Path(tmp),
            min_deploy,
            fail_on_warnings=True,
        )
        compiled_bytes = compiled_icns.read_bytes()

    chunks = verify_icns(compiled_bytes, "compiled AppIcon.icns")
    sha = hashlib.sha256(compiled_bytes).hexdigest()[:12]
    ver = read_actool_version()
    print(
        f"macos-icon: actool {ver} compiled AppIcon.icns ({len(compiled_bytes)} bytes, "
        f"sha256 {sha}, chunks {', '.join(chunks)}).",
        file=sys.stderr,
    )


def cmd_update(root: Path) -> None:
    min_deploy = validate_template(root, require_fallback=False)
    if find_actool() is None:
        raise IconError("actool is required to update AppIcon.icns")

    with tempfile.TemporaryDirectory(prefix="ritornel-icon-update-") as tmp:
        _, compiled_icns, _, _ = compile_icon(
            root / ICON_DOC,
            Path(tmp),
            min_deploy,
            fail_on_warnings=True,
        )
        verify_icns(compiled_icns.read_bytes(), "compiled AppIcon.icns")
        shutil.copy2(compiled_icns, root / FALLBACK_ICNS)

    manifest = compute_digest_manifest(root)
    (root / DIGEST_FILE).write_text(manifest, encoding="utf-8")
    print(f"Updated {FALLBACK_ICNS} and {DIGEST_FILE}", file=sys.stderr)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root (defaults to parent of scripts/)",
    )
    sub = parser.add_subparsers(dest="command", required=True)
    bundle_p = sub.add_parser("bundle", help="Populate icon resources and Info.plist in an .app bundle")
    bundle_p.add_argument("--bundle", type=Path, required=True, help="Path to Ritornel.app")
    sub.add_parser("check", help="Validate AppIcon.icon, digest manifest, and AppIcon.icns")
    sub.add_parser("update", help="Regenerate committed AppIcon.icns and digest manifest from AppIcon.icon")

    args = parser.parse_args(argv)
    try:
        if args.command == "bundle":
            cmd_bundle(args.root, args.bundle)
        elif args.command == "check":
            cmd_check(args.root)
        elif args.command == "update":
            cmd_update(args.root)
    except IconError as exc:
        print(f"macos-icon: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
