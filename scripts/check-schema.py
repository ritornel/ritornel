# Bans production SQL JSON extraction across SQL snapshots and non-test Rust
# source outside the legacy ritornel-engine crate being replaced in v0.2:
#   - json_extract(...) / jsonb_extract(...) (including quoted identifiers)
#   - json_tree(...) / jsonb_tree(...)
#   - json_each(<column>) / jsonb_each(<column>) while allowing bound parameters
#     such as json_each(?1) and json_each(?1, '$.ids')
#   - SQL JSON arrow operators (-> / ->>) against quotes, parameters, or integer
#     indices (e.g. `doc ->> '$.a'`, `doc ->> 0`)

import argparse
import pathlib
import re
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Legacy v0.1 monolith retired during the v0.2 storage rewrite.
LEGACY_SQL_JSON_DIRS = ("crates/ritornel-engine/",)

# Require uppercase SQL keywords (or paired SELECT...FROM / UPDATE...SET) so
# ordinary UI/log copy like "Select a folder -> Library" never false-positives.
SQL_CLAUSE_HINT_RE = re.compile(
    r"(?:\bSELECT\b|\bINSERT\s+(?:OR\s+\w+\s+)?INTO\b|\bUPDATE\s+\w+\s+SET\b|\bDELETE\s+FROM\b|\bCREATE\s+(?:VIRTUAL\s+)?(?:TABLE|INDEX|TRIGGER|VIEW)\b|\bWITH\s+(?:RECURSIVE\s+)?\w+\s+AS\s*\(|\bWHERE\b|\bAS\s+[A-Za-z_])",
    re.DOTALL,
)

JSON_EXTRACT_RE = re.compile(
    r'(?:(?<!\w)|["`\[]\s*)jsonb?_extract(?:["`\]]\s*|\b)\s*\(',
    re.IGNORECASE,
)
JSON_TREE_RE = re.compile(
    r'(?:(?<!\w)|["`\[]\s*)jsonb?_tree(?:["`\]]\s*|\b)\s*\(',
    re.IGNORECASE,
)
JSON_EACH_RE = re.compile(
    r'(?:(?<!\w)|["`\[]\s*)jsonb?_each(?:["`\]]\s*|\b)\s*\(\s*([^,)]+?)(?:\s*,\s*[^)]+)?\s*\)',
    re.IGNORECASE,
)
JSON_DOUBLE_ARROW_RE = re.compile(r"->>")
JSON_SINGLE_ARROW_RE = re.compile(r"(?<!-)->(?!>)")
# Unambiguous JSON path arrow even in bare column fragments without SQL keywords.
JSON_PATH_SINGLE_ARROW_RE = re.compile(r"(?<!-)->(?!>)\s*''")
BOUND_PARAM_RE = re.compile(r"^(?:\?\d*|[:@$][A-Za-z_][A-Za-z0-9_]*)$")


def check_sql_fragment(raw_sql: str, location: str, errors: list[str], check_single_arrow: bool) -> None:
    cleaned = gl.mask_sql_string_literals(gl.strip_sql_comments(raw_sql))
    if JSON_EXTRACT_RE.search(cleaned):
        errors.append(f"{location}: forbidden SQL json_extract()/jsonb_extract() in production query")
    if JSON_TREE_RE.search(cleaned):
        errors.append(f"{location}: forbidden SQL json_tree()/jsonb_tree() in production query")
    if JSON_DOUBLE_ARROW_RE.search(cleaned):
        errors.append(f"{location}: forbidden SQL JSON arrow operator (->>) in production query")
    elif JSON_PATH_SINGLE_ARROW_RE.search(cleaned) or (check_single_arrow and JSON_SINGLE_ARROW_RE.search(cleaned)):
        errors.append(f"{location}: forbidden SQL JSON arrow operator (->) in production query")
    for m in JSON_EACH_RE.finditer(cleaned):
        first_arg = m.group(1).strip()
        if not BOUND_PARAM_RE.match(first_arg):
            errors.append(
                f"{location}: forbidden json_each({first_arg}) on table column/expression "
                f"(only bound parameters like json_each(?1) are allowed)"
            )


def main() -> None:
    parser = argparse.ArgumentParser(description="Enforce production SQL JSON extraction ban")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    args = parser.parse_args()

    root = args.root.resolve()
    errors: list[str] = []

    for p in sorted(root.rglob("*.sql")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root).as_posix()
        if any(rel.startswith(prefix) for prefix in LEGACY_SQL_JSON_DIRS):
            continue
        check_sql_fragment(p.read_text(encoding="utf-8"), rel, errors, check_single_arrow=True)

    for p in sorted(root.rglob("*.rs")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root)
        posix = rel.as_posix()
        if any(posix.startswith(prefix) for prefix in LEGACY_SQL_JSON_DIRS):
            continue
        if gl.is_excluded_test_file(rel):
            continue
        _, _, literals = gl.scan_non_test_rust(p.read_text(encoding="utf-8").splitlines())
        for start_line, lit in literals:
            # Always check explicit SQLite JSON functions and `->>` (including column fragments);
            # gate single `->` on SQL clause hints to avoid matching log arrows.
            check_single_arrow = SQL_CLAUSE_HINT_RE.search(lit) is not None
            check_sql_fragment(lit, f"{posix}:{start_line}", errors, check_single_arrow=check_single_arrow)

    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        sys.exit(1)

    print("Schema checks: ok (SQL JSON ban clean).")


if __name__ == "__main__":
    main()
