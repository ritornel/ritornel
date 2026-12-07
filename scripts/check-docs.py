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

import os
import pathlib
import re
import subprocess
import sys
import tomllib

os.chdir(pathlib.Path(__file__).resolve().parent.parent)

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


TEST_ATTR_RE = re.compile(r"^\s*#\[(?:[A-Za-z0-9_]+::)*test(?:\b|\s*\()")
FN_DECL_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe)\s+)*fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"
)
MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\b")
IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
BARE_TEST_RE = re.compile(r"^[a-z_][a-z0-9_]*$")
INVARIANTS_HEADING_RE = re.compile(r"^##\s+Invariants\s+(?:and|&)\s+[Cc]hecks\s*$")


def strip_line_comment(line: str) -> str:
    """Strip a `//` line comment outside double-quoted string literals."""
    in_string = False
    escaped = False
    for i, ch in enumerate(line):
        if in_string:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_string = False
        elif ch == '"':
            in_string = True
        elif ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
            return line[:i]
    return line


def extract_rust_tests(rs_path: pathlib.Path) -> tuple[set[str], set[str]]:
    """Return `(test_fn_names, mod_names)` declared in a Rust source file."""
    test_fns: set[str] = set()
    mods: set[str] = set()
    pending_test = False
    attr_depth = 0

    for line in rs_path.read_text(encoding="utf-8", errors="replace").splitlines():
        code = strip_line_comment(line)
        stripped = code.strip()

        m_mod = MOD_DECL_RE.match(stripped)
        if m_mod:
            mods.add(m_mod.group(1))

        if attr_depth > 0:
            attr_depth += stripped.count("[") - stripped.count("]")
            if attr_depth < 0:
                attr_depth = 0
            continue

        if not stripped:
            continue

        if stripped.startswith("#["):
            if TEST_ATTR_RE.match(stripped):
                pending_test = True
            depth = stripped.count("[") - stripped.count("]")
            if depth > 0:
                attr_depth = depth
            continue

        if pending_test:
            m_fn = FN_DECL_RE.match(stripped)
            if m_fn:
                test_fns.add(m_fn.group(1))
            pending_test = False

    return test_fns, mods


def split_markdown_row(line: str) -> list[str]:
    """Split a Markdown table row into stripped cells, respecting escaped pipes."""
    s = line.strip()
    if s.startswith("|"):
        s = s[1:]
    if s.endswith("|") and not s.endswith(r"\|"):
        s = s[:-1]
    cells: list[str] = []
    buf: list[str] = []
    escaped = False
    for ch in s:
        if escaped:
            buf.append(ch)
            escaped = False
        elif ch == "\\":
            escaped = True
        elif ch == "|":
            cells.append("".join(buf).strip())
            buf = []
        else:
            buf.append(ch)
    if escaped:
        buf.append("\\")
    cells.append("".join(buf).strip())
    return cells


def extract_invariants_table(arch_path: pathlib.Path) -> list[tuple[int, list[str]]] | None:
    """Extract `(line_no, cells)` rows from ARCHITECTURE.md's Invariants and checks table."""
    lines = arch_path.read_text(encoding="utf-8").splitlines()
    fence_char = None
    in_section = False
    rows: list[tuple[int, list[str]]] = []

    for lineno, line in enumerate(lines, start=1):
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

        if not in_section:
            if INVARIANTS_HEADING_RE.match(stripped):
                in_section = True
            continue

        if re.match(r"^#{1,2}\s+", stripped):
            break

        if stripped.startswith("|"):
            rows.append((lineno, split_markdown_row(stripped)))
        elif rows:
            break

    return rows if in_section else None


def check_architecture_invariants(all_files: list[pathlib.Path]) -> None:
    arch_path = ROOT / "ARCHITECTURE.md"
    if not arch_path.is_file():
        errors.append("ARCHITECTURE.md: file is missing")
        return

    rows = extract_invariants_table(arch_path)
    if rows is None:
        errors.append("ARCHITECTURE.md: missing '## Invariants and checks' section")
        return
    if len(rows) < 3:
        errors.append("ARCHITECTURE.md: 'Invariants and checks' table has no data rows")
        return

    header_lineno, header = rows[0]
    enforced_idx = next((i for i, col in enumerate(header) if col.lower() == "enforced by"), None)
    if enforced_idx is None:
        errors.append(
            f"ARCHITECTURE.md:{header_lineno}: 'Invariants and checks' table missing 'Enforced by' column"
        )
        return

    mise_path = ROOT / "mise.toml"
    mise_tasks: set[str] = set()
    if mise_path.is_file():
        mise_data = tomllib.loads(mise_path.read_text(encoding="utf-8"))
        tasks = mise_data.get("tasks", {})
        if isinstance(tasks, dict):
            mise_tasks = set(tasks)

    file_test_cache: dict[pathlib.Path, tuple[set[str], set[str]]] = {}
    all_rust_tests: set[str] | None = None

    def tests_in_file(path: pathlib.Path) -> tuple[set[str], set[str]]:
        if path not in file_test_cache:
            file_test_cache[path] = extract_rust_tests(path)
        return file_test_cache[path]

    def repo_rust_tests() -> set[str]:
        nonlocal all_rust_tests
        if all_rust_tests is None:
            names: set[str] = set()
            for p in all_files:
                if p.suffix == ".rs":
                    names.update(tests_in_file(p)[0])
            all_rust_tests = names
        return all_rust_tests

    # Skip header (row 0) and Markdown separator (row 1).
    for lineno, cells in rows[2:]:
        if enforced_idx >= len(cells):
            errors.append(f"ARCHITECTURE.md:{lineno}: table row missing 'Enforced by' cell")
            continue
        cell = cells[enforced_idx]
        refs = re.findall(r"`([^`]+)`", cell)
        if not refs:
            if not re.search(r"\b(?:prose|manual)\b", cell, re.IGNORECASE):
                errors.append(
                    f"ARCHITECTURE.md:{lineno}: 'Enforced by' cell must cite a backticked check "
                    f"or explicitly mark itself as prose/manual (got {cell!r})"
                )
            continue

        for ref in refs:
            if ref.startswith("mise run "):
                task = ref.removeprefix("mise run ").strip()
                if task not in mise_tasks:
                    errors.append(
                        f"ARCHITECTURE.md:{lineno}: cites missing mise task {task!r} ({ref!r})"
                    )
            elif "::" in ref:
                file_part, symbol_part = ref.split("::", 1)
                if not file_part.endswith(".rs") or ".." in pathlib.Path(file_part).parts:
                    errors.append(
                        f"ARCHITECTURE.md:{lineno}: invalid Rust test citation {ref!r}"
                    )
                    continue
                target = ROOT / file_part
                if not target.is_file():
                    errors.append(
                        f"ARCHITECTURE.md:{lineno}: cites missing Rust test file {file_part!r}"
                    )
                    continue
                parts = symbol_part.split("::")
                if not all(IDENT_RE.fullmatch(part) for part in parts):
                    errors.append(
                        f"ARCHITECTURE.md:{lineno}: invalid Rust test symbol in {ref!r}"
                    )
                    continue
                fn_name = parts[-1]
                mod_names = parts[:-1]
                file_fns, file_mods = tests_in_file(target)
                for mod_name in mod_names:
                    if mod_name not in file_mods:
                        errors.append(
                            f"ARCHITECTURE.md:{lineno}: cites missing module {mod_name!r} in {file_part}"
                        )
                if fn_name not in file_fns:
                    errors.append(
                        f"ARCHITECTURE.md:{lineno}: cites missing Rust test {fn_name!r} in {file_part}"
                    )
            elif "/" in ref:
                if ".." in pathlib.Path(ref).parts or not (ROOT / ref).is_file():
                    errors.append(f"ARCHITECTURE.md:{lineno}: cites missing check file {ref!r}")
            elif BARE_TEST_RE.fullmatch(ref):
                if ref not in repo_rust_tests():
                    errors.append(
                        f"ARCHITECTURE.md:{lineno}: cites missing Rust test {ref!r}"
                    )
            else:
                errors.append(
                    f"ARCHITECTURE.md:{lineno}: unrecognized check citation {ref!r} in 'Invariants and checks' table"
                )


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
check_architecture_invariants(all_repo_files)

if errors:
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    sys.exit(1)

print("Documentation checks: ok.")
