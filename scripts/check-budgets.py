# Checks repository size and surface budgets against budgets.toml.
#
# Every crate in the root Cargo workspace (via `cargo metadata`) and
# apps/desktop must appear under [crates] in budgets.toml; an unlisted crate
# fails CI. Per-crate `max_loc` is enforced when set; otherwise per-crate
# shipped code lines are printed against `baseline_loc`. Test code (files,
# `#[cfg(test)]` modules and items) is excluded from code-line and exemption
# counts so size budgets never reward deleting tests, and blank and comment
# lines are never counted. Shipped code lines are held to `max_shipped_loc`,
# or with `--cutover` to `cutover_max_shipped_loc`. Dependency caps count
# third-party packages only: a package is first-party only when its path is a
# member of the root or apps/desktop workspace.

import argparse
import dataclasses
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib
from collections.abc import Iterator

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent
TS_TYPE_RE = re.compile(r"^export\s+(?:type|interface)\s+(\w+)", re.MULTILINE)
# A trailing `(*)` or `(proc-macro)` marker, which cargo may colour.
TREE_MARKER_RE = re.compile(r"\s*(?:\x1b\[[0-9;]*m)*\((?:\*|proc-macro)\)(?:\x1b\[[0-9;]*m)*\s*$")
TREE_PACKAGE_RE = re.compile(r"^([A-Za-z0-9_-]+) v(\S+)(?: \((.*)\))?$")

# Work on the shared scan's code_text, where delimiters in literals, comments
# and test-only items have already been removed. Bind the receiver at the
# query callback, cursor loop or typed parameter: even a slice can be "row".
TURBOFISH = r"(?:\s*::\s*<[\w\s:<>,&'\[\];()]+?>)?"
# Include the project's row-mapping wrappers. Ordered::visit also passes a row number.
QUERY_CALL = re.compile(
    r"\b(?:query_(?:map|row|and_then|row_and_then|vec|listener_map)|for_each_in|rows|list|visit)"
    + TURBOFISH + r"\s*\("
)
ROW_PARAM = re.compile(r"\b(\w+)\s*:\s*&\s*(?:'\w+\s+)?(?:rusqlite\s*::\s*)?Row\b")
SQL_CURSOR = re.compile(r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*\w+\s*\.\s*(?:raw_query|query)\s*\(")
CURSOR_ROW = re.compile(r"\bSome\s*\(\s*(\w+)\s*\)\s*=\s*(\w+)\s*\.\s*next\s*\(\s*\)\s*\?\s*\{")
INDEXED_CALLBACK = re.compile(r"\s*(?:move\s+)?\|\s*\w+\s*,\s*(\w+)\s*\|")
CALLBACK = re.compile(r"\s*(?:move\s+)?\|\s*(\w+)\s*\|")
ROW_GET = re.compile(r"\b(?:(\w+)\s*\.|(Row)\s*::)\s*get" + TURBOFISH + r"\s*\(")
POISON_PATH = re.compile(r"\bPoisonError" + TURBOFISH + r"\s*::\s*into_inner\b")
LOCK_CALL = r"\.\s*(?:lock|read|write)\s*\(\s*\)"
LOCK_FALLBACK = re.compile(LOCK_CALL + r"\s*\.\s*unwrap_or_else\s*\(\s*(?:move\s+)?\|\s*(\w+)\s*\|")
LOCK_MATCH = re.compile(r"\bmatch\s+[\w.\s]+" + LOCK_CALL + r"\s*\{")
ERR_ARM = re.compile(r"\bErr\s*\(\s*(\w+)\s*\)\s*=>")


def poison_recoveries(code: str) -> int:
    count = len(POISON_PATH.findall(code))
    if not re.search(r"\.\s*into_inner\b", code):
        return count

    def error_calls(binding: re.Match) -> int:
        start = binding.end()
        while start < len(code) and code[start].isspace():
            start += 1
        call = re.compile(r"\b" + binding[1] + r"\s*\.\s*into_inner\s*\(\s*\)")
        if code.startswith("{", start):
            return len(call.findall(code, start + 1, gl.matching_brace(code, start)))
        return int(call.match(code, start) is not None)

    count += sum(error_calls(binding) for binding in LOCK_FALLBACK.finditer(code))
    for lock in LOCK_MATCH.finditer(code):
        for arm in ERR_ARM.finditer(code, lock.end(), gl.matching_brace(code, lock.end() - 1)):
            count += error_calls(arm)
    return count


def row_bindings(code: str, closing: dict[int, int]) -> Iterator[tuple[str, int, int]]:
    """Yield (name, start, end) for each SQLite row in its binding's body."""
    for query in QUERY_CALL.finditer(code):
        start = query.end()
        end = closing[start - 1]
        # Skip each argument as a unit, including calls and params![...].
        callback = INDEXED_CALLBACK if query[0].startswith("visit") else CALLBACK
        i = start
        while i < end:
            if code[i] == "," and (param := callback.match(code, i + 1)):
                yield param[1], param.end(), end
                break
            i = closing.get(i, i) + 1
    for param in ROW_PARAM.finditer(code):
        # Typed function/closure body, or an expression closure up to its ';'.
        stop = param.end()
        while stop < len(code) and code[stop] not in "{;":
            stop = closing.get(stop, stop) + 1
        yield param[1], param.end(), closing.get(stop, stop)
    cursors = set(SQL_CURSOR.findall(code))
    for cursor in CURSOR_ROW.finditer(code):
        if cursor[2] in cursors:
            yield cursor[1], cursor.end(), closing[cursor.end() - 1]


def row_is_visible(code: str, closing: dict[int, int], name: str, start: int, use: int) -> bool:
    """A same-named local or closure parameter shadows the row in its scope."""
    shadow = re.compile(r"\blet\s+(?:mut\s+)?" + name + r"\s*[:=]|\|\s*" + name + r"\s*[,|:]")
    if not shadow.search(code, start, use):
        return True
    i = start
    while i < use:
        if (end := closing.get(i)) is not None and end < use:
            i = end + 1
        elif shadow.match(code, i):
            return False
        else:
            i += 1
    return True


def positional_row_gets(code: str) -> int:
    calls = list(ROW_GET.finditer(code))
    if not calls:
        return 0
    closing = {}
    stack = []
    for token in re.finditer(r"[(){}\[\]]", code):
        if token[0] in "([{":
            stack.append(token.start())
        else:
            closing[stack.pop()] = token.start()
    bindings = list(row_bindings(code, closing))
    # Rust's RowIndex is either a column name or a usize. Include computed
    # offsets as well as literals, including the common iterator over 0..n.
    indices = set(re.findall(r"\b(\w+)\s*:\s*usize\b", code))
    indices.update(re.findall(r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*\d", code))
    indices.update(re.findall(r"\bfor\s+(\w+)\s+in\s+\d[\d_]*\s*\.\.", code))
    indices.update(re.findall(r"\(\s*\d+\s*\.\.[^()]+\)\s*\.\s*map\s*\(\s*\|\s*(\w+)\s*\|", code))
    count = 0
    for call in calls:
        arg = call.end()
        if call[2]:  # Row::get(&row, column)
            while arg < closing[call.end() - 1] and code[arg] != ",":
                arg = closing.get(arg, arg) + 1
            arg += 1
        elif code[:call.start()].rstrip().endswith(".") or not any(
            name == call[1] and start <= call.start() < end
            and row_is_visible(code, closing, name, start, call.start())
            for name, start, end in bindings
        ):
            continue
        column = code[arg:closing[call.end() - 1]].strip().rstrip(",").strip()
        if re.match(r"\d", column) or column in indices or re.search(r"[+*-]|\bas\s+usize\b", column):
            count += 1
    return count


@dataclasses.dataclass
class CrateCounts:
    loc: int = 0
    exemptions: int = 0
    row_gets: int = 0
    poison: int = 0


def measure_crate(
    crate_dir: pathlib.Path,
    target_roots: set[str] | None = None,
    exclude_dirs: set[str] | None = None,
    *,
    count_rows: bool = True,
    shipped: bool = True,
) -> CrateCounts:
    counts = CrateCounts(exemptions=gl.count_cargo_toml_allows(crate_dir / "Cargo.toml"))
    for scan in gl.shipped_rust_files(crate_dir, target_roots, exclude_dirs).values():
        counts.loc += scan.loc
        counts.exemptions += gl.count_lint_exemptions(scan.code_text)
        if shipped:
            counts.poison += poison_recoveries(scan.code_text)
            if count_rows:
                counts.row_gets += positional_row_gets(scan.code_text)
    return counts


def parse_tree_line(line: str) -> tuple[str, str, str] | None:
    """Parse one `cargo tree --prefix none --format {p}` line into `(name, version, source)`.

    `source` is what follows the version in parentheses (a path, a git URL, or
    empty for crates.io). Trailing `(*)` and `(proc-macro)` markers are
    removed with any colour around them; nothing else is unescaped, so a path
    holding an escape sequence stays a different path. Returns None for a
    blank line and raises ValueError for anything else unexpected.
    """
    text = line.strip()
    if not text:
        return None
    while (m := TREE_MARKER_RE.search(text)) is not None:
        text = text[: m.start()]
    m = TREE_PACKAGE_RE.match(text)
    if not m:
        raise ValueError(f"unexpected cargo tree line: {line!r}")
    return m.group(1), m.group(2), m.group(3) or ""


def count_external_packages(tree_output: str, first_party: set[tuple[str, str, str]]) -> int:
    """Count unique packages in `cargo tree` output that are not first-party.

    `first_party` holds `(name, version, real directory)` of each workspace
    member; a package is first-party only when all three match exactly.
    """
    pkgs: set[tuple[str, str, str]] = set()
    for line in tree_output.splitlines():
        pkg = parse_tree_line(line)
        if pkg is None:
            continue
        name, version, source = pkg
        if source and os.path.isabs(source) and (name, version, os.path.realpath(source)) in first_party:
            continue
        pkgs.add(pkg)
    return len(pkgs)


def count_tree_packages(root: pathlib.Path, args: list[str], first_party: set[tuple[str, str, str]]) -> int:
    done = subprocess.run(
        ["cargo", "tree", *args, "--color", "never", "--prefix", "none", "--format", "{p}"],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        encoding="utf-8",
    )
    if done.returncode != 0:
        print(f"error: cargo tree failed ({' '.join(args)}):\n{done.stderr}", file=sys.stderr)
        sys.exit(done.returncode)
    try:
        return count_external_packages(done.stdout, first_party)
    except ValueError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(1)


def loc_line(shipped_loc: int, cap: int) -> str:
    return f"{shipped_loc:,}/{cap:,} ({shipped_loc - cap:+,})"


def format_markdown(
    shipped_loc: int,
    max_shipped_loc: int,
    cutover_max_shipped_loc: int,
    total_exemptions: int,
    max_exemptions: int,
    lib_counts: tuple[int, int, int],
    srv_tables: int,
    rep_counts: tuple[int, int, int] | None,
    schema_budget: dict[str, object],
    rpcs: int,
    wire_types: int,
    contract_budget: dict[str, object],
    debt_counts: dict[str, tuple[int, int]],
    dep_counts: dict[str, tuple[int, int]],
    rows: list[tuple[str, int, int, int | None, bool]],
) -> str:
    lib_t, lib_v, lib_views = lib_counts
    lines = [
        "### Budgets\n",
        "| Metric | Actual | Cap |",
        "|---|---:|---:|",
        f"| Shipped code lines (buildout cap) | {shipped_loc:,} | {max_shipped_loc:,} ({shipped_loc - max_shipped_loc:+,}) |",
        f"| Shipped code lines (cutover target) | {shipped_loc:,} | {cutover_max_shipped_loc:,} ({shipped_loc - cutover_max_shipped_loc:+,}) |",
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
    for name, (val, limit) in debt_counts.items():
        lines.append(f"| `{name}` | {val} | {limit} |")
    for name, (val, limit) in dep_counts.items():
        lines.append(f"| Deps ({name}) | {val} | {limit} |")

    lines.extend([
        "",
        "<details><summary>Per-crate shipped code lines vs. v0.1 baseline</summary>",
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
    parser.add_argument(
        "--cutover",
        action="store_true",
        help="Hold shipped code lines to cutover_max_shipped_loc instead of max_shipped_loc",
    )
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

    members: list[gl.Member] = []
    if not args.skip_cargo:
        members = gl.workspace_members(root) + gl.workspace_members(root, "apps/desktop/Cargo.toml")
    target_roots = {m.dir: m.target_roots for m in members}
    actual_crates = gl.discover_crates(root, use_cargo=not args.skip_cargo)
    budget_crates = sorted(crate_budgets.keys())
    for c in actual_crates:
        if c not in crate_budgets:
            errors.append(f"unlisted crate {c!r}: register it in budgets.toml")
    for c in budget_crates:
        if c not in actual_crates:
            errors.append(f"stale crate {c!r} in budgets.toml: no longer in Cargo workspace")

    rows: list[tuple[str, int, int, int | None, bool]] = []
    row_gets = 0
    poison = 0
    shipped_loc = 0
    total_exemptions = gl.count_cargo_toml_allows(root / "Cargo.toml")

    crate_dirs = {os.path.realpath(root / c) for c in actual_crates}
    for c in actual_crates:
        crate_real = os.path.realpath(root / c)
        entry = crate_budgets.get(c, {})
        baseline = int(entry.get("baseline_loc", 0))
        shipped = bool(entry.get("shipped", True))
        counts = measure_crate(
            root / c, target_roots.get(crate_real), crate_dirs,
            count_rows=c != "crates/ritornel-store", shipped=shipped,
        )
        loc = counts.loc
        total_exemptions += counts.exemptions
        row_gets += counts.row_gets
        poison += counts.poison
        max_loc = int(entry["max_loc"]) if "max_loc" in entry else None
        if shipped:
            shipped_loc += loc
        if max_loc is not None and loc > max_loc:
            errors.append(f"{c}: shipped code lines {loc} exceed locked max_loc {max_loc}")
        rows.append((c, loc, baseline, max_loc, shipped))

    max_shipped_loc = int(ws_budget["max_shipped_loc"])
    cutover_max_shipped_loc = int(ws_budget["cutover_max_shipped_loc"])
    loc_key, loc_cap = (
        ("cutover_max_shipped_loc", cutover_max_shipped_loc)
        if args.cutover
        else ("max_shipped_loc", max_shipped_loc)
    )
    if shipped_loc > loc_cap:
        errors.append(f"shipped code lines {shipped_loc} exceed {loc_key} {loc_cap}")

    max_exemptions = int(ws_budget["max_lint_exemptions"])
    if total_exemptions > max_exemptions:
        errors.append(
            f"non-test lint exemptions ({total_exemptions}) exceed max_lint_exemptions ({max_exemptions})"
        )

    debt_counts = {}
    for name, count in (
        ("max_unmigrated_clippy_crates", len(gl.LEGACY_UNMIGRATED_CRATES)),
        ("max_positional_row_gets", row_gets),
        ("max_poison_into_inner", poison),
    ):
        cap = ws_budget[name]
        debt_counts[name] = (count, cap)
        print(f"{name}: {count}/{cap}")
        if count > cap:
            errors.append(f"{name}: {count} exceeds cap {cap}")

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
        first_party = {(m.name, m.version, m.dir) for m in members}
        ws_deps = count_tree_packages(
            root,
            ["--locked", "--workspace", "--edges", "normal", "--target", "all", "--all-features"],
            first_party,
        )
        hub_deps = count_tree_packages(
            root,
            [
                "--locked", "--package", "ritornel-server", "--no-default-features",
                "--features", "musicbrainz,portable-sync,extra-image-formats",
                "--edges", "normal", "--target", "all",
            ],
            first_party,
        )
        desktop_deps = count_tree_packages(
            root,
            [
                "--locked", "--manifest-path", "apps/desktop/Cargo.toml",
                "--workspace", "--edges", "normal", "--target", "all",
            ],
            first_party,
        )
        dep_counts = {
            "workspace": (ws_deps, int(ws_budget["max_workspace_deps"])),
            "headless_hub": (hub_deps, int(ws_budget["max_headless_hub_deps"])),
            "desktop": (desktop_deps, int(ws_budget["max_desktop_deps"])),
        }
        for name, (val, limit) in dep_counts.items():
            if val > limit:
                errors.append(f"{name} external normal dependencies ({val}) exceed budget ({limit})")

    print(f"{'Crate':34s} {'Actual':>8s} {'Baseline':>8s} {'Delta':>8s} {'Cap':>10s}")
    for c, loc, baseline, max_loc, _ in rows:
        delta = loc - baseline
        cap_str = str(max_loc) if max_loc is not None else "tracking"
        print(f"{c:34s} {loc:8d} {baseline:8d} {delta:+8d} {cap_str:>10s}")
    print(
        f"Shipped code lines: {loc_line(shipped_loc, max_shipped_loc)} against max_shipped_loc, "
        f"{loc_line(shipped_loc, cutover_max_shipped_loc)} against cutover_max_shipped_loc"
        + (" (enforced: --cutover)" if args.cutover else "")
    )
    print(
        f"Budgets: shipped_loc={shipped_loc}/{loc_cap}, "
        f"exemptions={total_exemptions}/{max_exemptions}, "
        f"tables={lib_counts[0]}+{srv_tables}, rpcs={rpcs}/{contract_budget['max_rpcs']}, "
        f"wire_types={wire_types}/{contract_budget['max_wire_types']}"
    )
    if dep_counts:
        summary = ", ".join(f"{k}={v}/{lim}" for k, (v, lim) in dep_counts.items())
        print(f"External dependencies: {summary}")

    if args.summary_out is not None:
        md = format_markdown(
            shipped_loc, max_shipped_loc, cutover_max_shipped_loc, total_exemptions, max_exemptions,
            lib_counts, srv_tables, rep_counts, schema_budget,
            rpcs, wire_types, contract_budget, debt_counts, dep_counts, rows,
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
