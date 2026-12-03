# Checks repository size and surface budgets against budgets.toml.
#
# Every crate in the root Cargo workspace (via `cargo metadata`) and
# apps/desktop must appear under [crates] in budgets.toml; an unlisted crate
# fails CI. Per-crate `max_loc` is enforced when set; otherwise per-crate
# non-test LOC is printed against `baseline_loc`. Test code is excluded from
# LOC and exemption counts so size budgets never reward deleting tests.

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tomllib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent
TS_TYPE_RE = re.compile(r"^export\s+(?:type|interface)\s+(\w+)", re.MULTILINE)


def measure_crate(crate_dir: pathlib.Path) -> tuple[int, int]:
    """Return (non_test_loc, non_test_lint_exemptions) for one crate directory."""
    loc = 0
    exemptions = gl.count_cargo_toml_allows(crate_dir / "Cargo.toml")
    for p in sorted(crate_dir.rglob("*.rs")):
        rel = p.relative_to(crate_dir)
        if gl.is_excluded_test_file(rel):
            continue
        file_loc, code_text, _ = gl.scan_non_test_rust(p.read_text(encoding="utf-8").splitlines())
        loc += file_loc
        exemptions += gl.count_lint_exemptions(code_text)
    return loc, exemptions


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


def format_markdown(
    shipped_loc: int,
    max_shipped_loc: int,
    total_exemptions: int,
    max_exemptions: int,
    lib_counts: tuple[int, int, int],
    srv_tables: int,
    rep_counts: tuple[int, int, int] | None,
    schema_budget: dict[str, object],
    rpcs: int,
    wire_types: int,
    contract_budget: dict[str, object],
    dep_counts: dict[str, tuple[int, int]],
    rows: list[tuple[str, int, int, int | None, bool]],
) -> str:
    lib_t, lib_v, lib_views = lib_counts
    lines = [
        "### Budgets\n",
        "| Metric | Actual | Cap |",
        "|---|---:|---:|",
        f"| Shipped non-test LOC | {shipped_loc:,} | {max_shipped_loc:,} |",
        f"| Non-test lint exemptions | {total_exemptions} | {max_exemptions} |",
        f"| `library.sql` tables / vtables / views | {lib_t} / {lib_v} / {lib_views} | "
        f"{schema_budget['max_library_tables']} / {schema_budget['max_library_virtual_tables']} / {schema_budget['max_library_views']} |",
        f"| `server.sql` tables | {srv_tables} | {schema_budget['max_server_tables']} |",
    ]
    if rep_counts is not None:
        lines.append(
            f"| `replica.sql` tables / vtables | {rep_counts[0]} / {rep_counts[1]} | "
            f"{schema_budget['max_replica_tables']} / {schema_budget['max_replica_virtual_tables']} |"
        )
    lines.append(
        f"| Contract RPCs / wire types | {rpcs} / {wire_types} | "
        f"{contract_budget['max_rpcs']} / {contract_budget['max_wire_types']} |"
    )
    for name, (val, limit) in dep_counts.items():
        lines.append(f"| Deps ({name}) | {val} | {limit} |")

    lines.extend([
        "",
        "<details><summary>Per-crate non-test LOC vs. v0.1 baseline</summary>",
        "",
        "| Crate | Actual | Baseline | Delta | Cap |",
        "|---|---:|---:|---:|---:|",
    ])
    for c, loc, baseline, max_loc, shipped in rows:
        delta = loc - baseline
        sign = "+" if delta > 0 else ""
        cap_str = f"{max_loc:,}" if max_loc is not None else "tracking"
        tag = "" if shipped else " *(tool)*"
        lines.append(f"| `{c}`{tag} | {loc:,} | {baseline:,} | {sign}{delta:,} | {cap_str} |")
    lines.append("\n</details>\n")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="Check Ritornel budgets against budgets.toml")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    parser.add_argument("--skip-cargo", action="store_true", help="Skip cargo metadata/tree calls (scratch tests)")
    parser.add_argument("--summary-out", type=pathlib.Path, default=None, help="Append Markdown budget table to path")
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

    actual_crates = gl.discover_crates(root, use_cargo=not args.skip_cargo)
    budget_crates = sorted(crate_budgets.keys())
    for c in actual_crates:
        if c not in crate_budgets:
            errors.append(f"unlisted crate {c!r}: register it in budgets.toml")
    for c in budget_crates:
        if c not in actual_crates:
            errors.append(f"stale crate {c!r} in budgets.toml: no longer in Cargo workspace")

    rows: list[tuple[str, int, int, int | None, bool]] = []
    shipped_loc = 0
    total_exemptions = gl.count_cargo_toml_allows(root / "Cargo.toml")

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

    lib_sql = root / "schema" / "library.sql"
    srv_sql = root / "schema" / "server.sql"
    rep_sql = root / "schema" / "replica.sql"

    if not lib_sql.exists():
        errors.append(f"missing required schema snapshot {lib_sql.relative_to(root)}")
        lib_counts = (0, 0, 0)
    else:
        lib_counts = gl.count_sql_objects(lib_sql)

    if not srv_sql.exists():
        errors.append(f"missing required schema snapshot {srv_sql.relative_to(root)}")
        srv_tables = 0
    else:
        srv_tables, _, _ = gl.count_sql_objects(srv_sql)

    rep_required = bool(schema_budget.get("replica_schema_required", True))
    rep_counts: tuple[int, int, int] | None = None
    if rep_sql.exists():
        rep_counts = gl.count_sql_objects(rep_sql)
    elif rep_required:
        errors.append(f"missing required schema snapshot {rep_sql.relative_to(root)}")

    for label, val, limit in (
        ("library.sql tables", lib_counts[0], int(schema_budget["max_library_tables"])),
        ("library.sql virtual tables", lib_counts[1], int(schema_budget["max_library_virtual_tables"])),
        ("library.sql views", lib_counts[2], int(schema_budget["max_library_views"])),
        ("server.sql tables", srv_tables, int(schema_budget["max_server_tables"])),
    ):
        if val > limit:
            errors.append(f"{label}: {val} exceeds budget {limit}")

    if rep_counts is not None:
        if rep_counts[0] > int(schema_budget["max_replica_tables"]):
            errors.append(f"replica.sql tables: {rep_counts[0]} exceeds budget {schema_budget['max_replica_tables']}")
        if rep_counts[1] > int(schema_budget["max_replica_virtual_tables"]):
            errors.append(
                f"replica.sql virtual tables: {rep_counts[1]} exceeds budget {schema_budget['max_replica_virtual_tables']}"
            )

    contract_json = root / "contract" / "contract.json"
    contract_ts = root / "contract" / "contract.ts"
    if not contract_json.exists():
        errors.append(f"missing required contract file {contract_json.relative_to(root)}")
        rpcs = 0
    else:
        rpcs = len(json.loads(contract_json.read_text(encoding="utf-8")).get("methods", {}))

    if not contract_ts.exists():
        errors.append(f"missing required contract file {contract_ts.relative_to(root)}")
        wire_types = 0
    else:
        wire_types = len(TS_TYPE_RE.findall(contract_ts.read_text(encoding="utf-8")))

    if rpcs > int(contract_budget["max_rpcs"]):
        errors.append(f"contract RPCs ({rpcs}) exceed max_rpcs ({contract_budget['max_rpcs']})")
    if wire_types > int(contract_budget["max_wire_types"]):
        errors.append(f"contract wire types ({wire_types}) exceed max_wire_types ({contract_budget['max_wire_types']})")

    dep_counts: dict[str, tuple[int, int]] = {}
    if not args.skip_cargo:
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

    print(f"{'Crate':34s} {'Actual':>8s} {'Baseline':>8s} {'Delta':>8s} {'Cap':>10s}")
    for c, loc, baseline, max_loc, _ in rows:
        delta = loc - baseline
        cap_str = str(max_loc) if max_loc is not None else "tracking"
        print(f"{c:34s} {loc:8d} {baseline:8d} {delta:+8d} {cap_str:>10s}")
    print(
        f"Budgets: shipped_loc={shipped_loc}/{max_shipped_loc}, "
        f"exemptions={total_exemptions}/{max_exemptions}, "
        f"tables={lib_counts[0]}+{srv_tables}, rpcs={rpcs}/{contract_budget['max_rpcs']}, "
        f"wire_types={wire_types}/{contract_budget['max_wire_types']}"
    )
    if dep_counts:
        summary = ", ".join(f"{k}={v}/{lim}" for k, (v, lim) in dep_counts.items())
        print(f"Dependencies: {summary}")

    if args.summary_out is not None:
        md = format_markdown(
            shipped_loc, max_shipped_loc, total_exemptions, max_exemptions,
            lib_counts, srv_tables, rep_counts, schema_budget,
            rpcs, wire_types, contract_budget, dep_counts, rows,
        )
        with args.summary_out.open("a", encoding="utf-8") as fh:
            fh.write(md)

    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        sys.exit(1)
    print("Budgets: ok.")


if __name__ == "__main__":
    main()
