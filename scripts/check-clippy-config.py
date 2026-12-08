# Enforces the Clippy no-merge guard across all crates.
#
# Clippy stops searching at the first clippy.toml (or .clippy.toml) it finds
# and does not merge it with a workspace-root file. This script verifies:
#   1. No `.clippy.toml` dotfile exists anywhere (it silently shadows clippy.toml).
#   2. No Cargo.toml sets `disallowed_methods` or `disallowed_types` to `allow`.
#   3. Every strict or newly added crate carries a clippy.toml containing every
#      ban from clippy.template.toml plus its layer-specific bans.
#   4. Each crate inherits or declares every lint from the root manifest.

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


LINT_LEVELS = ("allow", "warn", "deny", "forbid")
UNSAFE_CODE_MINIMUM = {
    "apps/desktop": "deny",
    "crates/ritornel-playback-alloc-test": "deny",
    "crates/ritornel-windows": "allow",
}


def extract_paths(entries: list[object]) -> set[str]:
    paths: set[str] = set()
    for item in entries:
        if isinstance(item, str):
            paths.add(item)
        elif isinstance(item, dict) and isinstance(item.get("path"), str):
            paths.add(item["path"])
    return paths


def lint_level(value: str | dict | None) -> str | None:
    return value["level"] if isinstance(value, dict) else value


def check_crate_lints(crate: str, effective: dict, baseline: dict, errors: list[str]) -> None:
    for tool, lints in baseline.items():
        for name, required in lints.items():
            minimum = lint_level(required)
            actual = lint_level(effective.get(tool, {}).get(name))
            if (tool, name) == ("rust", "unsafe_code") and crate in UNSAFE_CODE_MINIMUM:
                minimum = UNSAFE_CODE_MINIMUM[crate]
                # The Win32 bindings use rustc's default (allow).
                if actual is None and minimum == "allow":
                    continue
            if actual not in LINT_LEVELS or LINT_LEVELS.index(actual) < LINT_LEVELS.index(minimum):
                errors.append(f"{crate}/Cargo.toml: {tool}.{name} must be at least {minimum} (got {actual or 'missing'})")


def check_disallowed_overrides(lints: dict, location: str, errors: list[str]) -> None:
    for lint in PROTECTED_CLIPPY_LINTS:
        if lint_level(lints.get("clippy", {}).get(lint)) == "allow":
            errors.append(f"{location}: must not allow `{lint}`")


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

    crates = gl.crate_workspaces(root, use_cargo=not args.skip_cargo)
    policies = {}
    for rel in sorted(set(crates.values()) | {"Cargo.toml"}):
        manifest = tomllib.loads((root / rel).read_text(encoding="utf-8"))
        policies[rel] = manifest.get("workspace", {}).get("lints", {})
        check_disallowed_overrides(policies[rel], f"{rel} [workspace.lints.clippy]", errors)

    checked = 0
    for stale in sorted(gl.LEGACY_UNMIGRATED_CRATES.difference(crates)):
        errors.append(f"{stale}: remove missing crate from LEGACY_UNMIGRATED_CRATES")
    for crate, owner in sorted(crates.items()):
        rel = f"{crate}/Cargo.toml"
        manifest = tomllib.loads((root / rel).read_text(encoding="utf-8"))
        effective = manifest.get("lints", {})
        check_disallowed_overrides(effective, f"{rel} [lints.clippy]", errors)
        if effective.get("workspace") is True:
            effective = policies[owner]
        check_crate_lints(crate, effective, policies["Cargo.toml"], errors)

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
