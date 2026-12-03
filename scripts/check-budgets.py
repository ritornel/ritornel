# Checks repository size and surface budgets against budgets.toml.
#
# Every crate in the root Cargo workspace and apps/desktop must appear under
# [crates] in budgets.toml (unlisted crates fail CI). Per-crate `max_loc` is
# enforced when set; otherwise per-crate non-test LOC is printed against
# `baseline_loc`. Test code is intentionally excluded from LOC and exemption
# counts so size budgets never reward deleting tests.

import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent

CFG_TEST_RE = re.compile(r"^#\[cfg\((?:test|all\(test\s*,.*\))\)\]$")
MOD_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\b")
EXEMPTION_RE = re.compile(r"#!?\[(?:allow|expect)\(")
TABLE_RE = re.compile(r"\bCREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(\w+)", re.IGNORECASE)
VTABLE_RE = re.compile(r"\bCREATE\s+VIRTUAL\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(\w+)", re.IGNORECASE)
VIEW_RE = re.compile(r"\bCREATE\s+VIEW\s+(?:IF\s+NOT\s+EXISTS\s+)?(\w+)", re.IGNORECASE)
TS_TYPE_RE = re.compile(r"^export\s+(?:type|interface)\s+(\w+)", re.MULTILINE)


def skip_attr(lines: list[str], idx: int) -> int:
    """Given a line starting with `#[`, return the line index after its matching `]`."""
    depth = 0
    for i in range(idx, len(lines)):
        for ch in lines[i]:
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
                if depth <= 0:
                    return i + 1
    return len(lines)


def skip_block(lines: list[str], start: int) -> int:
    """Given the start of a Rust `mod ... { ... }` item, return the line after its closing `}`."""
    depth = 0
    found = False
    in_block_comment = 0
    in_string = False
    raw_hashes: int | None = None

    for i in range(start, len(lines)):
        s = lines[i]
        j = 0
        n = len(s)
        while j < n:
            if in_block_comment > 0:
                if s[j : j + 2] == "/*":
                    in_block_comment += 1
                    j += 2
                elif s[j : j + 2] == "*/":
                    in_block_comment -= 1
                    j += 2
                else:
                    j += 1
                continue
            if raw_hashes is not None:
                if s[j] == '"' and s[j + 1 : j + 1 + raw_hashes] == "#" * raw_hashes:
                    j += 1 + raw_hashes
                    raw_hashes = None
                else:
                    j += 1
                continue
            if in_string:
                if s[j] == "\\":
                    j += 2
                elif s[j] == '"':
                    in_string = False
                    j += 1
                else:
                    j += 1
                continue

            ch = s[j]
            if s[j : j + 2] == "//":
                break
            if s[j : j + 2] == "/*":
                in_block_comment = 1
                j += 2
                continue
            m_raw = re.match(r'b?r(#*)"', s[j:])
            if m_raw and (j == 0 or not (s[j - 1].isalnum() or s[j - 1] == "_")):
                raw_hashes = len(m_raw.group(1))
                j += m_raw.end()
                continue
            if ch == '"':
                in_string = True
                j += 1
                continue
            if ch == "'":
                if j + 2 < n and s[j + 1] == "\\" and "'" in s[j + 2 : j + 10]:
                    j = s.find("'", j + 2) + 1
                    continue
                if j + 2 < n and s[j + 2] == "'":
                    j += 3
                    continue
            if ch == "{":
                depth += 1
                found = True
            elif ch == "}":
                depth -= 1
                if found and depth <= 0:
                    return i + 1
            elif ch == ";" and not found:
                return i + 1
            j += 1
    return len(lines)


def strip_line_comments_and_strings(line: str, state: dict[str, object]) -> str:
    """Return code characters on `line` (outside comments/strings) for attribute matching."""
    out: list[str] = []
    j = 0
    n = len(line)
    in_block = int(state["block"])
    in_str = bool(state["str"])
    raw_hashes = state["raw"]

    while j < n:
        if in_block > 0:
            if line[j : j + 2] == "/*":
                in_block += 1
                j += 2
            elif line[j : j + 2] == "*/":
                in_block -= 1
                j += 2
            else:
                j += 1
            continue
        if raw_hashes is not None:
            rh = int(raw_hashes)
            if line[j] == '"' and line[j + 1 : j + 1 + rh] == "#" * rh:
                j += 1 + rh
                raw_hashes = None
            else:
                j += 1
            continue
        if in_str:
            if line[j] == "\\":
                j += 2
            elif line[j] == '"':
                in_str = False
                j += 1
            else:
                j += 1
            continue
        if line[j : j + 2] == "//":
            break
        if line[j : j + 2] == "/*":
            in_block = 1
            j += 2
            continue
        m_raw = re.match(r'b?r(#*)"', line[j:])
        if m_raw and (j == 0 or not (line[j - 1].isalnum() or line[j - 1] == "_")):
            raw_hashes = len(m_raw.group(1))
            j += m_raw.end()
            continue
        if line[j] == '"':
            in_str = True
            j += 1
            continue
        out.append(line[j])
        j += 1

    state["block"] = in_block
    state["str"] = in_str
    state["raw"] = raw_hashes
    return "".join(out)


def is_excluded_test_file(rel: pathlib.Path) -> bool:
    if any(d in rel.parts[:-1] for d in ("target", "tests", "benches", "examples")):
        return True
    name = rel.name
    return (
        name in ("tests.rs", "test.rs", "fake.rs")
        or name.endswith(("_tests.rs", "_test.rs"))
        or name.startswith("test_")
    )


def measure_crate(crate_dir: pathlib.Path) -> tuple[int, int]:
    """Return (non_test_loc, non_test_lint_exemptions) for one crate directory."""
    loc = 0
    exemptions = 0
    for p in sorted(crate_dir.rglob("*.rs")):
        rel = p.relative_to(crate_dir)
        if is_excluded_test_file(rel):
            continue
        lines = p.read_text(encoding="utf-8").splitlines()
        state: dict[str, object] = {"block": 0, "str": False, "raw": None}
        i = 0
        n = len(lines)
        while i < n:
            if CFG_TEST_RE.match(lines[i].strip()):
                j = i + 1
                while j < n:
                    st = lines[j].strip()
                    if st == "" or st.startswith("//"):
                        j += 1
                    elif st.startswith("#["):
                        j = skip_attr(lines, j)
                    else:
                        break
                if j < n and MOD_RE.match(lines[j].strip()) and ("{" in lines[j] or ";" not in lines[j]):
                    i = skip_block(lines, j)
                    continue
            code = strip_line_comments_and_strings(lines[i], state)
            if EXEMPTION_RE.search(code):
                exemptions += 1
            loc += 1
            i += 1
    return loc, exemptions


def discover_crates(root: pathlib.Path) -> list[str]:
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    members = list(manifest.get("workspace", {}).get("members", []))
    if (root / "apps" / "desktop" / "Cargo.toml").exists() and "apps/desktop" not in members:
        members.append("apps/desktop")
    return sorted(members)


def count_sql_objects(sql_path: pathlib.Path) -> tuple[int, int, int]:
    if not sql_path.exists():
        return 0, 0, 0
    text = sql_path.read_text(encoding="utf-8")
    return (
        len(TABLE_RE.findall(text)),
        len(VTABLE_RE.findall(text)),
        len(VIEW_RE.findall(text)),
    )


def count_tree_packages(root: pathlib.Path, args: list[str]) -> int:
    done = subprocess.run(
        ["cargo", "tree", *args, "--prefix", "none", "--format", "{p}"],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        encoding="utf-8",
    )
    if done.returncode != 0:
        print(f"error: cargo tree failed ({' '.join(args)}):\n{done.stderr}", file=sys.stderr)
        sys.exit(done.returncode)
    pkgs: set[tuple[str, str]] = set()
    for line in done.stdout.splitlines():
        parts = line.split()
        if parts:
            pkgs.add((parts[0], parts[1] if len(parts) > 1 else ""))
    return len(pkgs)


def main() -> None:
    parser = argparse.ArgumentParser(description="Check Ritornel budgets against budgets.toml")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    parser.add_argument("--skip-deps", action="store_true", help="Skip cargo tree dependency counts")
    parser.add_argument("--markdown", action="store_true", help="Emit Markdown summary table to stdout")
    args = parser.parse_args()

    root = args.root.resolve()
    budgets_path = root / "budgets.toml"
    if not budgets_path.exists():
        print(f"error: missing {budgets_path}", file=sys.stderr)
        sys.exit(1)

    budgets = tomllib.loads(budgets_path.read_text(encoding="utf-8"))
    ws_budget = budgets["workspace"]
    schema_budget = budgets["schema"]
    contract_budget = budgets["contract"]
    crate_budgets: dict[str, dict[str, object]] = budgets["crates"]

    errors: list[str] = []

    actual_crates = discover_crates(root)
    budget_crates = sorted(crate_budgets.keys())
    for c in actual_crates:
        if c not in crate_budgets:
            errors.append(f"unlisted crate {c!r}: register it in budgets.toml")
    for c in budget_crates:
        if c not in actual_crates:
            errors.append(f"stale crate {c!r} in budgets.toml: no longer in Cargo workspace")

    rows: list[tuple[str, int, int, int | None, bool]] = []
    shipped_loc = 0
    total_exemptions = 0

    for c in actual_crates:
        loc, exemptions = measure_crate(root / c)
        total_exemptions += exemptions
        entry = crate_budgets.get(c, {})
        baseline = int(entry.get("baseline_loc", 0))
        shipped = bool(entry.get("shipped", True))
        max_loc = int(entry["max_loc"]) if "max_loc" in entry else None
        if shipped:
            shipped_loc += loc
        if max_loc is not None and loc > max_loc:
            errors.append(f"{c}: non-test LOC {loc} exceeds locked max_loc {max_loc}")
        rows.append((c, loc, baseline, max_loc, shipped))

    max_shipped_loc = int(ws_budget["max_shipped_loc"])
    if shipped_loc > max_shipped_loc:
        errors.append(f"shipped non-test LOC {shipped_loc} exceeds max_shipped_loc {max_shipped_loc}")

    max_exemptions = int(ws_budget["max_lint_exemptions"])
    if total_exemptions > max_exemptions:
        errors.append(
            f"non-test lint exemptions ({total_exemptions}) exceed max_lint_exemptions ({max_exemptions})"
        )

    lib_tables, lib_vtables, lib_views = count_sql_objects(root / "schema" / "library.sql")
    srv_tables, _, _ = count_sql_objects(root / "schema" / "server.sql")
    rep_tables, _, _ = count_sql_objects(root / "schema" / "replica.sql")

    for label, val, limit in (
        ("library.sql tables", lib_tables, int(schema_budget["max_library_tables"])),
        ("library.sql virtual tables", lib_vtables, int(schema_budget["max_library_virtual_tables"])),
        ("library.sql views", lib_views, int(schema_budget["max_library_views"])),
        ("server.sql tables", srv_tables, int(schema_budget["max_server_tables"])),
        ("replica.sql tables", rep_tables, int(schema_budget["max_replica_tables"])),
    ):
        if val > limit:
            errors.append(f"{label}: {val} exceeds budget {limit}")

    contract_json = root / "contract" / "contract.json"
    rpcs = len(json.loads(contract_json.read_text(encoding="utf-8")).get("methods", {})) if contract_json.exists() else 0
    contract_ts = root / "contract" / "contract.ts"
    wire_types = len(TS_TYPE_RE.findall(contract_ts.read_text(encoding="utf-8"))) if contract_ts.exists() else 0

    if rpcs > int(contract_budget["max_rpcs"]):
        errors.append(f"contract RPCs ({rpcs}) exceed max_rpcs ({contract_budget['max_rpcs']})")
    if wire_types > int(contract_budget["max_wire_types"]):
        errors.append(f"contract wire types ({wire_types}) exceed max_wire_types ({contract_budget['max_wire_types']})")

    dep_counts: dict[str, tuple[int, int]] = {}
    if not args.skip_deps:
        ws_deps = count_tree_packages(root, ["--locked", "--workspace", "--edges", "normal", "--target", "all", "--all-features"])
        hub_deps = count_tree_packages(
            root,
            [
                "--locked", "--package", "ritornel-server", "--no-default-features",
                "--features", "musicbrainz,portable-sync,extra-image-formats",
                "--edges", "normal", "--target", "all",
            ],
        )
        desktop_deps = count_tree_packages(
            root,
            ["--locked", "--manifest-path", "apps/desktop/Cargo.toml", "--edges", "normal", "--target", "all"],
        )
        dep_counts = {
            "workspace": (ws_deps, int(ws_budget["max_workspace_deps"])),
            "headless_hub": (hub_deps, int(ws_budget["max_headless_hub_deps"])),
            "desktop": (desktop_deps, int(ws_budget["max_desktop_deps"])),
        }
        for name, (val, limit) in dep_counts.items():
            if val > limit:
                errors.append(f"{name} normal dependencies ({val}) exceed budget ({limit})")

    if args.markdown:
        print("### Budgets\n")
        print("| Metric | Actual | Cap |")
        print("|---|---:|---:|")
        print(f"| Shipped non-test LOC | {shipped_loc:,} | {max_shipped_loc:,} |")
        print(f"| Non-test lint exemptions | {total_exemptions} | {max_exemptions} |")
        print(f"| `library.sql` tables / vtables / views | {lib_tables} / {lib_vtables} / {lib_views} | {schema_budget['max_library_tables']} / {schema_budget['max_library_virtual_tables']} / {schema_budget['max_library_views']} |")
        print(f"| `server.sql` tables | {srv_tables} | {schema_budget['max_server_tables']} |")
        print(f"| Contract RPCs / wire types | {rpcs} / {wire_types} | {contract_budget['max_rpcs']} / {contract_budget['max_wire_types']} |")
        for name, (val, limit) in dep_counts.items():
            print(f"| Deps ({name}) | {val} | {limit} |")
        print("\n<details><summary>Per-crate non-test LOC vs. v0.1 baseline</summary>\n")
        print("| Crate | Actual | Baseline | Delta | Cap |")
        print("|---|---:|---:|---:|---:|")
        for c, loc, baseline, max_loc, shipped in rows:
            delta = loc - baseline
            sign = "+" if delta > 0 else ""
            cap_str = f"{max_loc:,}" if max_loc is not None else "tracking"
            tag = "" if shipped else " *(tool)*"
            print(f"| `{c}`{tag} | {loc:,} | {baseline:,} | {sign}{delta:,} | {cap_str} |")
        print("\n</details>")
    else:
        print(f"{'Crate':34s} {'Actual':>8s} {'Baseline':>8s} {'Delta':>8s} {'Cap':>10s}")
        for c, loc, baseline, max_loc, _ in rows:
            delta = loc - baseline
            cap_str = str(max_loc) if max_loc is not None else "tracking"
            print(f"{c:34s} {loc:8d} {baseline:8d} {delta:+8d} {cap_str:>10s}")
        print(
            f"Budgets: shipped_loc={shipped_loc}/{max_shipped_loc}, "
            f"exemptions={total_exemptions}/{max_exemptions}, "
            f"tables={lib_tables}+{srv_tables}, rpcs={rpcs}/{contract_budget['max_rpcs']}, "
            f"wire_types={wire_types}/{contract_budget['max_wire_types']}"
        )
        if dep_counts:
            summary = ", ".join(f"{k}={v}/{lim}" for k, (v, lim) in dep_counts.items())
            print(f"Dependencies: {summary}")

    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        sys.exit(1)
    if not args.markdown:
        print("Budgets: ok.")


if __name__ == "__main__":
    main()
