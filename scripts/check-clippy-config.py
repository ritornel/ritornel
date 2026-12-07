# Enforces the Clippy no-merge guard across all crates.
#
# Clippy stops searching at the first clippy.toml (or .clippy.toml) it finds
# and does not merge it with a workspace-root file. This script verifies:
#   1. No `.clippy.toml` dotfile exists anywhere (it silently shadows clippy.toml).
#   2. No Cargo.toml sets `disallowed_methods` or `disallowed_types` to `allow`.
#   3. Every strict or newly added crate carries a clippy.toml containing every
#      ban from clippy.template.toml plus its layer-specific bans.

import argparse
import pathlib
import sys
import tomllib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent

ASYNC_CRATES = {
    "apps/server",
    "crates/ritornel-catalog",
    "crates/ritornel-history",
    "crates/ritornel-playback",
    "crates/ritornel-transcode",
    "crates/ritornel-sync",
    "crates/ritornel-client",
    "crates/ritornel-lastfm",
    "crates/ritornel-musicbrainz",
}

LAYER_METHOD_BANS: dict[str, set[str]] = {
    "crates/ritornel-domain": {
        "std::time::SystemTime::now",
        "std::time::Instant::now",
    },
    "crates/ritornel-store": {
        "rusqlite::Row::get",
        "rusqlite::Row::get_ref",
    },
}

ASYNC_METHOD_BANS = {
    "tokio::runtime::Handle::block_on",
    "tokio::runtime::Runtime::block_on",
    "futures::executor::block_on",
    "std::thread::sleep",
}

LAYER_TYPE_BANS: dict[str, set[str]] = {
    "apps/server": {
        "std::sync::OnceLock",
    },
}

PROTECTED_CLIPPY_LINTS = ("disallowed_methods", "disallowed_types", "style", "all")


def extract_paths(entries: list[object]) -> set[str]:
    paths: set[str] = set()
    for item in entries:
        if isinstance(item, str):
            paths.add(item)
        elif isinstance(item, dict) and isinstance(item.get("path"), str):
            paths.add(item["path"])
    return paths


def check_manifest_disallowed_overrides(manifest_path: pathlib.Path, root: pathlib.Path, errors: list[str]) -> None:
    if not manifest_path.exists():
        return
    data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    for scope_name, clippy_tbl in (
        ("lints.clippy", data.get("lints", {}).get("clippy", {})),
        ("workspace.lints.clippy", data.get("workspace", {}).get("lints", {}).get("clippy", {})),
    ):
        if not isinstance(clippy_tbl, dict):
            continue
        for lint in PROTECTED_CLIPPY_LINTS:
            val = clippy_tbl.get(lint)
            if val == "allow" or (isinstance(val, dict) and val.get("level") == "allow"):
                rel = manifest_path.relative_to(root).as_posix()
                errors.append(f"{rel}: [{scope_name}] must not allow `{lint}`")


def main() -> None:
    parser = argparse.ArgumentParser(description="Check per-crate clippy.toml files against clippy.template.toml")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    parser.add_argument("--skip-cargo", action="store_true", help="Skip cargo metadata call (scratch tests)")
    args = parser.parse_args()

    root = args.root.resolve()
    template_path = root / "clippy.template.toml"
    if not template_path.exists():
        print(f"error: missing {template_path}", file=sys.stderr)
        sys.exit(1)

    template = tomllib.loads(template_path.read_text(encoding="utf-8"))
    required_methods = extract_paths(template.get("disallowed-methods", []))
    required_types = extract_paths(template.get("disallowed-types", []))

    errors: list[str] = []

    # Reject any `.clippy.toml` dotfile because Clippy prefers it over `clippy.toml`.
    for dotfile in sorted(root.rglob(".clippy.toml")):
        if "target" in dotfile.parts:
            continue
        errors.append(
            f"{dotfile.relative_to(root).as_posix()}: forbidden `.clippy.toml` dotfile shadows `clippy.toml`"
        )

    check_manifest_disallowed_overrides(root / "Cargo.toml", root, errors)

    checked = 0
    crates = gl.discover_crates(root, use_cargo=not args.skip_cargo)
    for stale in sorted(gl.LEGACY_UNMIGRATED_CRATES.difference(crates)):
        errors.append(f"{stale}: remove missing crate from LEGACY_UNMIGRATED_CRATES")
    for crate in crates:
        check_manifest_disallowed_overrides(root / crate / "Cargo.toml", root, errors)

        cfg_path = root / crate / "clippy.toml"
        if not cfg_path.exists():
            if crate not in gl.LEGACY_UNMIGRATED_CRATES:
                errors.append(
                    f"{crate}: missing clippy.toml (every strict or newly added crate must copy clippy.template.toml)"
                )
            continue

        if crate in gl.LEGACY_UNMIGRATED_CRATES:
            errors.append(f"{crate}: clippy.toml exists; remove crate from LEGACY_UNMIGRATED_CRATES")
        checked += 1
        cfg = tomllib.loads(cfg_path.read_text(encoding="utf-8"))
        methods = extract_paths(cfg.get("disallowed-methods", []))
        types = extract_paths(cfg.get("disallowed-types", []))

        missing_root_m = sorted(required_methods - methods)
        if missing_root_m:
            errors.append(
                f"{crate}/clippy.toml drops root disallowed-methods from clippy.template.toml: {', '.join(missing_root_m)}"
            )
        missing_root_t = sorted(required_types - types)
        if missing_root_t:
            errors.append(
                f"{crate}/clippy.toml drops root disallowed-types from clippy.template.toml: {', '.join(missing_root_t)}"
            )

        extra_m = set(LAYER_METHOD_BANS.get(crate, set()))
        if crate in ASYNC_CRATES:
            extra_m |= ASYNC_METHOD_BANS
        missing_layer_m = sorted(extra_m - methods)
        if missing_layer_m:
            errors.append(
                f"{crate}/clippy.toml is missing required layer disallowed-methods: {', '.join(missing_layer_m)}"
            )

        extra_t = LAYER_TYPE_BANS.get(crate, set())
        missing_layer_t = sorted(extra_t - types)
        if missing_layer_t:
            errors.append(
                f"{crate}/clippy.toml is missing required layer disallowed-types: {', '.join(missing_layer_t)}"
            )

    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        sys.exit(1)

    print(f"Clippy config: ok ({checked} strict crates verified against clippy.template.toml).")


if __name__ == "__main__":
    main()
