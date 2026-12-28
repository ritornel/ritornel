# Enforces the Clippy no-merge guard across all crates.
#
# Clippy stops searching at the first clippy.toml (or .clippy.toml) it finds
# and does not merge it with a workspace-root file. This script verifies:
#   1. No `.clippy.toml` dotfile exists anywhere (it silently shadows clippy.toml).
#   2. No Cargo.toml allows Clippy groups, disallowed methods/types, or Rust warnings.
#   3. Every strict or newly added crate carries a clippy.toml containing every
#      ban and test allowance from clippy.template.toml plus its layer-specific bans.
#   4. Per-crate lint levels and group priorities preserve the required floors.

import argparse
from dataclasses import dataclass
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
    "crates/ritornel-source",
    "crates/ritornel-discogs",
    "crates/ritornel-itunes",
    "crates/ritornel-fanarttv",
    "crates/ritornel-theaudiodb",
    "crates/ritornel-wikimedia",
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

LINT_GROUPS = {
    "rust": {"warnings"},
    "clippy": {
        "all", "correctness", "suspicious", "style", "complexity", "perf",
        "pedantic", "restriction", "nursery", "cargo",
    },
}

LINT_LEVELS = ("allow", "warn", "deny", "forbid")
UNSAFE_CODE_MINIMUM = {
    "apps/desktop": "deny",
    "crates/ritornel-playback-alloc-test": "deny",
    "crates/ritornel-cdrom": "allow",
    "crates/ritornel-windows": "allow",
}


def check_test_allowances(config: dict[str, object], name: str, errors: list[str]) -> None:
    for key in (
        "allow-unwrap-in-tests",
        "allow-expect-in-tests",
        "allow-panic-in-tests",
        "allow-indexing-slicing-in-tests",
    ):
        if config.get(key) is not True:
            errors.append(f"{name}: expected {key} = true")


def extract_paths(entries: list[object]) -> set[str]:
    paths: set[str] = set()
    for item in entries:
        if isinstance(item, str):
            paths.add(item)
        elif isinstance(item, dict) and isinstance(item.get("path"), str):
            paths.add(item["path"])
    return paths


@dataclass(frozen=True)
class Lint:
    level: str
    priority: int = 0


def parse_lints(raw: object, location: str, errors: list[str]) -> dict[str, dict[str, Lint]]:
    if not isinstance(raw, dict):
        errors.append(f"{location}: lints must be a table")
        return {}
    result = {}
    for tool, tool_tbl in raw.items():
        if not isinstance(tool_tbl, dict):
            errors.append(f"{location}: {tool} must be a table")
            continue
        settings = {}
        for key, value in tool_tbl.items():
            name = key.replace("-", "_")
            level = value.get("level") if isinstance(value, dict) else value
            priority = value.get("priority", 0) if isinstance(value, dict) else 0
            if level not in LINT_LEVELS or type(priority) is not int:
                errors.append(f"{location}: {tool}.{key} needs a lint level and an integer priority")
                continue
            if name in settings:
                errors.append(f"{location}: duplicate lint {tool}.{name}")
            protected = name in LINT_GROUPS.get(tool, ()) or (
                tool == "clippy" and name in ("disallowed_methods", "disallowed_types")
            )
            if protected and level == "allow":
                errors.append(f"{location}: must not allow `{key}` in {tool} lints")
            settings[name] = Lint(level, priority)
        result[tool] = settings
    return result


def check_lint_floors(location: str, effective: dict, baseline: dict, unsafe_minimum: str, errors: list[str]) -> None:
    # Pin unsafe_code independently of the root declaration, including when it is missing.
    required = {**baseline, "rust": {**baseline.get("rust", {}), "unsafe_code": Lint(unsafe_minimum)}}
    for tool, lints in required.items():
        settings = effective.get(tool, {})
        groups = sorted(settings.keys() & LINT_GROUPS.get(tool, set()))
        for name, floor in lints.items():
            actual = settings.get(name, Lint("allow"))
            minimum = LINT_LEVELS.index(floor.level)
            if LINT_LEVELS.index(actual.level) < minimum:
                errors.append(f"{location}: {tool}.{name} must be at least {floor.level} (got {actual.level})")
            # Cargo applies higher priorities last. Require weaker groups to come strictly first.
            for group in groups:
                rule = settings[group]
                if rule.priority >= actual.priority and LINT_LEVELS.index(rule.level) < minimum:
                    errors.append(
                        f"{location}: {tool}.{group} at priority {rule.priority} can weaken "
                        f"{tool}.{name} at priority {actual.priority}"
                    )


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
    check_test_allowances(template, "clippy.template.toml", errors)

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
        raw = manifest.get("workspace", {}).get("lints", {})
        policies[rel] = parse_lints(raw, rel, errors)
    baseline = policies["Cargo.toml"]
    check_lint_floors("Cargo.toml", baseline, baseline, "forbid", errors)

    checked = 0
    for stale in sorted(gl.LEGACY_UNMIGRATED_CRATES.difference(crates)):
        errors.append(f"{stale}: remove missing crate from LEGACY_UNMIGRATED_CRATES")
    for crate, owner in sorted(crates.items()):
        rel = f"{crate}/Cargo.toml"
        manifest = tomllib.loads((root / rel).read_text(encoding="utf-8"))
        raw = manifest.get("lints", {})
        effective = policies[owner] if raw == {"workspace": True} else parse_lints(raw, rel, errors)
        check_lint_floors(rel, effective, baseline, UNSAFE_CODE_MINIMUM.get(crate, "forbid"), errors)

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
        check_test_allowances(cfg, f"{crate}/clippy.toml", errors)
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
