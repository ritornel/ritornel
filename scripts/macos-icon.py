#!/usr/bin/env python3
"""Compile, bundle, and verify Ritornel's macOS Icon Composer app icon.

Subcommands:
  bundle --bundle <Ritornel.app>  Compile AppIcon.icon with actool when
                                  available (writing Assets.car, AppIcon.icns,
                                  and CFBundleIconName/CFBundleIconFile), or
                                  bundle the committed AppIcon.icns fallback
                                  without CFBundleIconName when actool is
                                  unavailable or cannot compile .icon files.
  check                           Verify Info.plist icon keys, compile
                                  AppIcon.icon without warnings or errors when
                                  actool is available, and confirm committed
                                  AppIcon.icns matches actool's output. Fails
                                  if actool is missing under CI.
  update                          Recompile AppIcon.icon with actool and update
                                  the committed apps/desktop/bundle/AppIcon.icns.
"""

from __future__ import annotations

import argparse
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

ICON_NAME = "AppIcon"
ICON_DOC = Path("apps/desktop/bundle/AppIcon.icon")
FALLBACK_ICNS = Path("apps/desktop/bundle/AppIcon.icns")
INFO_PLIST = Path("apps/desktop/bundle/Info.plist")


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
        if fallback.read_bytes()[:4] != b"icns":
            raise IconError(f"{fallback} is not a valid ICNS file")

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
    if find_actool() is None:
        if os.environ.get("CI"):
            raise IconError("actool is unavailable on macOS CI; cannot verify AppIcon.icon")
        print(
            "actool unavailable; skipping AppIcon.icon compile and AppIcon.icns freshness check.",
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
        expected = compiled_icns.read_bytes()

    committed = (root / FALLBACK_ICNS).read_bytes()
    if committed != expected:
        raise IconError(
            f"{FALLBACK_ICNS} is out of date with {ICON_DOC}; "
            "run 'python3 scripts/macos-icon.py update' to refresh it"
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
        shutil.copy2(compiled_icns, root / FALLBACK_ICNS)
    print(f"Updated {FALLBACK_ICNS}", file=sys.stderr)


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
    sub.add_parser("check", help="Validate AppIcon.icon and committed AppIcon.icns freshness")
    sub.add_parser("update", help="Regenerate committed AppIcon.icns from AppIcon.icon")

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
