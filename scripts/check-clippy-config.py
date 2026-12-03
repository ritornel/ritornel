# Enforces the Clippy no-merge guard across all crates.
#
# Clippy stops searching at the first clippy.toml it finds in a crate directory
# and does not merge it with a workspace-root file. Every strict crate must
# therefore keep a clippy.toml containing every ban from clippy.template.toml
# plus any layer-specific bans for that crate.

import argparse
import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Legacy v0.1 crates scheduled for v0.2 rewrite lanes; remove each crate from
# this list as its lane lands and adopts clippy.template.toml.
LEGACY_UNMIGRATED_CRATES = {
    "apps/desktop",
    "apps/ritornelctl",
    "apps/server",
    "crates/ritornel-client",
    "crates/ritornel-device-zune",
    "crates/ritornel-engine",
    "crates/ritornel-lastfm",
    "crates/ritornel-musicbrainz",
    "crates/ritornel-windows",
}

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


def extract_paths(entries: list[object]) -> set[str]:
    paths: set[str] = set()
    for item in entries:
        if isinstance(item, str):
            paths.add(item)
        elif isinstance(item, dict) and isinstance(item.get("path"), str):
            paths.add(item["path"])
    return paths


def discover_crates(root: pathlib.Path) -> list[str]:
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    members = list(manifest.get("workspace", {}).get("members", []))
    if (root / "apps" / "desktop" / "Cargo.toml").exists() and "apps/desktop" not in members:
        members.append("apps/desktop")
    return sorted(members)


def main() -> None:
    parser = argparse.ArgumentParser(description="Check per-crate clippy.toml files against clippy.template.toml")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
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
    checked = 0

    for crate in discover_crates(root):
        cfg_path = root / crate / "clippy.toml"
        if not cfg_path.exists():
            if crate not in LEGACY_UNMIGRATED_CRATES:
                errors.append(
                    f"{crate}: missing clippy.toml (every strict or new v0.2 crate must copy clippy.template.toml)"
                )
            continue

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
