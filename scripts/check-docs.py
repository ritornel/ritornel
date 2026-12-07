# Checks documentation invariants:
#   1. Every `docs/internals/<file>.md` cited in tracked source, config, or docs exists.
#   2. Every quoted `"Heading"` paired with `docs/internals/<file>.md` matches
#      an actual Markdown heading in that file.
#   3. Every `docs/internals/*.md` follows the structural rules (no frontmatter,
#      no `## To do` section, no draft review markers).
#   4. No local user home paths appear in `ARCHITECTURE.md` or `docs/`.
#   5. No legacy `docs/design/` or `docs/plan.md` citations remain outside
#      frozen migration SQL.
#   6. Every script path, `mise` task, and Rust test identifier cited in
#      `ARCHITECTURE.md`'s Invariants and checks table exists in the repository.
#      The table must be well formed (header, separator row, every row starting
#      with `|`), and a cited test must be a live, non-ignored test: tests are
#      found with the Rust lexer in scripts/guardrails_lib.py, so commented-out
#      code never counts, and `#[ignore]` and `#[cfg_attr(..., ignore)]` both
#      reject a citation.

import argparse
import os
import pathlib
import re
import subprocess
import sys
import tomllib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--root", default=str(pathlib.Path(__file__).resolve().parent.parent))
os.chdir(parser.parse_args().root)

ROOT = pathlib.Path(".")
SCAN_EXTS = {".rs", ".sql", ".toml", ".sh", ".ps1", ".py", ".md", ".ts", ".yml", ".yaml"}
SKIP_DIRS = {".git", "target", "node_modules", ".agents"}

errors = []


def is_skipped(path: pathlib.Path) -> bool:
    return any(part in SKIP_DIRS for part in path.parts)


def repo_files() -> list[pathlib.Path]:
    """List tracked files plus untracked non-ignored files under docs/."""
    out = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        encoding="utf-8",
    )
    files = []
    for entry in out.split("\0"):
        if not entry:
            continue
        p = pathlib.Path(entry)
        if p.is_file() and p.suffix in SCAN_EXTS and not is_skipped(p):
            files.append(p)
    return sorted(files)


def extract_headings(md_path: pathlib.Path) -> set[str]:
    headings = set()
    fence_char = None
    for line in md_path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if fence_char is None:
            if stripped.startswith("```"):
                fence_char = "`"
                continue
            if stripped.startswith("~~~"):
                fence_char = "~"
                continue
        else:
            if stripped.startswith(fence_char * 3):
                fence_char = None
            continue
        m = re.match(r"^#{1,6}\s+(.+?)\s*$", stripped)
        if m:
            headings.add(m.group(1).strip())
    return headings


def collapse_comment_lines(text: str, ext: str) -> str:
    """Join wrapped comment lines so citations split across lines match cleanly."""
    if ext == ".md":
        return text
    out = []
    for line in text.splitlines():
        s = line.lstrip()
        for prefix in ("///", "//!", "//", "*", "#", "--"):
            if s.startswith(prefix):
                out.append(s[len(prefix):].strip())
                break
        else:
            out.append("\n")
    return " ".join(out)


# One attribute, allowing one level of nested brackets (literals are already blanked by the lexer).
ATTR = r"#\[(?:[^\[\]]|\[[^\[\]]*\])*\]"
ATTR_RE = re.compile(ATTR)
RUST_FN_RE = re.compile(
    rf"(?P<attrs>(?:{ATTR}\s*)+)"
    r"(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe)\s+)*fn\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\b"
)
TEST_ATTR_RE = re.compile(r"#\[\s*(?:[A-Za-z0-9_]+::)*test\s*(?:\]|\()")


def rust_tests_in(rs_path: pathlib.Path) -> dict[str, bool]:
    """Map Rust test function names in `rs_path` to whether they are ignored."""
    lines = rs_path.read_text(encoding="utf-8", errors="replace").splitlines()
    code = "\n".join(line for line, _ in gl.lex_rust_lines(lines))
    found: dict[str, bool] = {}
    for m in RUST_FN_RE.finditer(code):
        attrs = [" ".join(a.split()) for a in ATTR_RE.findall(m.group("attrs"))]
        if any(TEST_ATTR_RE.match(a) for a in attrs):
            name = m.group("name")
            found[name] = found.get(name, False) or any(gl.is_ignore_attr(a) for a in attrs)
    return found


SEPARATOR_CELL_RE = re.compile(r"^:?-+:?$")


def table_cells(line: str) -> list[str]:
    """Split a Markdown table row on unescaped pipes, dropping its outer pipes."""
    body = line.strip().removeprefix("|")
    if body.endswith("|") and not body.endswith("\\|"):
        body = body[:-1]
    return [c.strip() for c in re.split(r"(?<!\\)\|", body)]


def check_architecture_invariants() -> None:
    arch_path = ROOT / "ARCHITECTURE.md"
    if not arch_path.is_file():
        errors.append("ARCHITECTURE.md: file is missing")
        return

    in_section = False
    table_done = False
    rows: list[tuple[int, list[str]]] = []
    for lineno, line in enumerate(arch_path.read_text(encoding="utf-8").splitlines(), start=1):
        stripped = line.strip()
        if not in_section:
            if stripped.lower() == "## invariants and checks":
                in_section = True
            continue
        if re.match(r"^#{1,2}\s+", stripped):
            break
        if not stripped:
            table_done = table_done or bool(rows)
        elif table_done:
            if stripped.startswith("|"):
                errors.append(f"ARCHITECTURE.md:{lineno}: blank line inside 'Invariants and checks' table")
        elif stripped.startswith("|"):
            rows.append((lineno, table_cells(stripped)))
        elif rows:
            errors.append(f"ARCHITECTURE.md:{lineno}: 'Invariants and checks' table row must start with '|'")

    if not in_section:
        errors.append("ARCHITECTURE.md: missing '## Invariants and checks' section")
        return
    if not rows:
        errors.append("ARCHITECTURE.md: 'Invariants and checks' section has no table")
        return

    header_lineno, header = rows[0]
    if len(rows) < 2 or len(rows[1][1]) != len(header) or not all(
        SEPARATOR_CELL_RE.match(c) for c in rows[1][1]
    ):
        errors.append(
            f"ARCHITECTURE.md:{header_lineno}: 'Invariants and checks' table needs a '| --- |' "
            "separator row under its header"
        )
        return
    if len(rows) < 3:
        errors.append("ARCHITECTURE.md: 'Invariants and checks' table has no data rows")
        return

    enforced_idx = next((i for i, col in enumerate(header) if col.lower() == "enforced by"), None)
    if enforced_idx is None:
        errors.append(f"ARCHITECTURE.md:{header_lineno}: table missing 'Enforced by' column")
        return

    mise_tasks = set(tomllib.loads((ROOT / "mise.toml").read_text(encoding="utf-8")).get("tasks", {}))
    test_cache: dict[pathlib.Path, dict[str, bool]] = {}

    for lineno, cells in rows[2:]:
        if len(cells) != len(header):
            errors.append(f"ARCHITECTURE.md:{lineno}: table row has {len(cells)} cells, header has {len(header)}")
            continue
        cell = cells[enforced_idx]
        refs = re.findall(r"`([^`]+)`", cell)
        if not refs:
            if not re.search(r"\b(?:prose|manual)\b", cell, re.IGNORECASE):
                errors.append(
                    f"ARCHITECTURE.md:{lineno}: 'Enforced by' cell must cite a backticked check or prose/manual"
                )
            continue

        for ref in refs:
            if ref.startswith("mise run "):
                task = ref.removeprefix("mise run ").strip()
                if task not in mise_tasks:
                    errors.append(f"ARCHITECTURE.md:{lineno}: cites missing mise task {task!r}")
            elif "::" in ref:
                file_part, fn_name = ref.split("::", 1)
                target = ROOT / file_part
                if not file_part.endswith(".rs") or not target.is_file():
                    errors.append(f"ARCHITECTURE.md:{lineno}: cites missing Rust test file {file_part!r}")
                    continue
                if target not in test_cache:
                    test_cache[target] = rust_tests_in(target)
                tests = test_cache[target]
                if fn_name not in tests:
                    errors.append(f"ARCHITECTURE.md:{lineno}: cites missing Rust test {fn_name!r} in {file_part}")
                elif tests[fn_name]:
                    errors.append(f"ARCHITECTURE.md:{lineno}: cited Rust test {fn_name!r} in {file_part} is ignored")
            elif "/" in ref:
                if not (ROOT / ref).is_file():
                    errors.append(f"ARCHITECTURE.md:{lineno}: cites missing check file {ref!r}")
            else:
                errors.append(f"ARCHITECTURE.md:{lineno}: unrecognized check citation {ref!r}")


# 1. Validate docs/internals/*.md structure and hygiene
internals_dir = ROOT / "docs" / "internals"
# Each guide's headings, by its file name as it is on disk. A citation must
# spell the name exactly: macOS and Windows find a file by a name in another
# case, and Linux does not.
headings_by_name: dict[str, set[str]] = {}

if internals_dir.exists():
    for md in sorted(internals_dir.glob("*.md")):
        content = md.read_text(encoding="utf-8")
        lines = content.splitlines()
        if lines and lines[0].strip() == "---":
            errors.append(f"{md.as_posix()}: unexpected YAML frontmatter on line 1")
        headings = extract_headings(md)
        headings_by_name[md.name] = headings
        for h in headings:
            if h.lower() == "to do":
                errors.append(f"{md.as_posix()}: contains forbidden '## To do' section (use GitHub Issues)")
        for marker in ("[plan]", "[new]", "[review §", "Flags for review"):
            if marker in content:
                errors.append(f"{md.as_posix()}: contains draft marker {marker!r}")

# Check ARCHITECTURE.md and docs/ for leaked local home paths
for doc_path in [ROOT / "ARCHITECTURE.md", *sorted((ROOT / "docs").rglob("*.md"))]:
    if not doc_path.exists():
        continue
    content = doc_path.read_text(encoding="utf-8")
    for pat in (r"/Users/[A-Za-z0-9._-]+", r"/home/[A-Za-z0-9._-]+", r"C:\\Users\\[A-Za-z0-9._-]+"):
        m = re.search(pat, content)
        if m:
            errors.append(f"{doc_path.as_posix()}: contains local user path {m.group(0)!r}")

# 2. Validate every `docs/internals/<file>.md` citation and paired heading,
#    and reject legacy `docs/design/` or `docs/plan.md` citations.
path_re = re.compile(r"docs/internals/([A-Za-z0-9._-]+\.md)")
legacy_doc_re = re.compile(r"docs/(?:design/[A-Za-z0-9._-]+|plan\.md)")
after_heading_re = re.compile(r'docs/internals/([A-Za-z0-9._-]+\.md),\s*"([^"]+)"')
before_heading_re = re.compile(r'"([^"]+)"\s+in\s+docs/internals/([A-Za-z0-9._-]+\.md)')

all_repo_files = repo_files()

for p in all_repo_files:
    posix = p.as_posix()
    if posix == "scripts/check-docs.py":
        continue
    raw = p.read_text(encoding="utf-8", errors="replace")
    collapsed = collapse_comment_lines(raw, p.suffix)

    for m in legacy_doc_re.finditer(raw):
        errors.append(f"{posix}: cites legacy doc {m.group(0)!r} (use docs/internals/)")

    for m in path_re.finditer(raw):
        if m.group(1) not in headings_by_name:
            errors.append(f"{posix}: cites missing doc docs/internals/{m.group(1)}")

    cited = [(m.group(1), m.group(2)) for m in after_heading_re.finditer(collapsed)]
    cited += [(m.group(2), m.group(1)) for m in before_heading_re.finditer(collapsed)]
    for name, heading in cited:
        if name in headings_by_name and heading not in headings_by_name[name]:
            errors.append(f"{posix}: cites missing heading {heading!r} in docs/internals/{name}")

# 3. Validate ARCHITECTURE.md Invariants and checks table citations.
check_architecture_invariants()

if errors:
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    sys.exit(1)

print("Documentation checks: ok.")
