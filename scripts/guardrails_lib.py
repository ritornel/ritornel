# Shared Rust lexical scanner, Cargo workspace discovery, and SQL schema helpers
# used by scripts/check-budgets.py, scripts/check-clippy-config.py, and
# scripts/check-schema.py so every guardrail uses identical parsing rules.

import json
import pathlib
import re
import subprocess
import sys
import tomllib

CFG_TEST_RE = re.compile(r"^#\[cfg\((?:test|all\(test\s*,.*\))\)\]$")
MOD_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\b")

SQL_TABLE_RE = re.compile(
    r'\bCREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:"(?:""|[^"])+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][A-Za-z0-9_]*)',
    re.IGNORECASE,
)
SQL_VTABLE_RE = re.compile(
    r'\bCREATE\s+VIRTUAL\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:"(?:""|[^"])+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][A-Za-z0-9_]*)',
    re.IGNORECASE,
)
SQL_VIEW_RE = re.compile(
    r'\bCREATE\s+VIEW\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:"(?:""|[^"])+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][A-Za-z0-9_]*)',
    re.IGNORECASE,
)


def is_excluded_test_file(rel: pathlib.Path) -> bool:
    """Whether a crate-relative Rust file path is test/bench/example/fake code."""
    if any(d in rel.parts[:-1] for d in ("target", "tests", "benches", "examples")):
        return True
    name = rel.name
    return (
        name in ("tests.rs", "test.rs", "fake.rs")
        or name.endswith(("_tests.rs", "_test.rs"))
        or name.startswith("test_")
    )


def discover_crates(root: pathlib.Path, use_cargo: bool = True) -> list[str]:
    """Return sorted repo-relative crate paths across root workspace and apps/desktop."""
    root = root.resolve()
    crates: set[str] = set()
    if use_cargo:
        done = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=root,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            encoding="utf-8",
        )
        if done.returncode != 0:
            print(f"error: cargo metadata failed:\n{done.stderr}", file=sys.stderr)
            sys.exit(done.returncode)
        meta = json.loads(done.stdout)
        ws_ids = set(meta.get("workspace_members", []))
        for pkg in meta.get("packages", []):
            if pkg.get("id") in ws_ids:
                crate_dir = pathlib.Path(pkg["manifest_path"]).resolve().parent
                crates.add(crate_dir.relative_to(root).as_posix())
    else:
        manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
        for pattern in manifest.get("workspace", {}).get("members", []):
            matches = sorted(root.glob(pattern))
            if matches:
                for m in matches:
                    if m.is_dir():
                        crates.add(m.resolve().relative_to(root).as_posix())
            else:
                crates.add(pattern)

    desktop_manifest = root / "apps" / "desktop" / "Cargo.toml"
    if desktop_manifest.exists():
        crates.add("apps/desktop")
    return sorted(crates)


def _match_char_literal(s: str, j: int) -> int | None:
    """If s[j:] begins a Rust char/byte-char literal ('x', '\\n', '\\'', '\"', '\\u{...}'), return end index."""
    n = len(s)
    if j >= n or s[j] != "'":
        return None
    if j + 1 >= n:
        return None
    if s[j + 1] == "\\":
        # Escaped char literal: \', \", \\, \n, \xHH, \u{...}
        k = j + 2
        if k >= n:
            return None
        if s[k] == "u" and k + 1 < n and s[k + 1] == "{":
            close_brace = s.find("}", k + 2)
            if close_brace != -1 and close_brace + 1 < n and s[close_brace + 1] == "'":
                return close_brace + 2
            return None
        if s[k] == "x" and k + 3 < n and s[k + 3] == "'":
            return k + 4
        if k + 1 < n and s[k + 1] == "'":
            return k + 2
        return None
    # Unescaped single character literal (avoid lifetimes like 'a or 'static).
    if j + 2 < n and s[j + 2] == "'" and s[j + 1] != "'":
        return j + 3
    return None


def lex_rust_lines(lines: list[str]) -> list[tuple[str, bool, list[tuple[int, str]]]]:
    """Lex Rust lines once, returning per line: (code_only, starts_in_non_code, finished_string_literals).

    `finished_string_literals` holds `(1-based start_line, content)` for string literals
    whose opening quote occurred on this or an earlier line and closed on this line.
    """
    result: list[tuple[str, bool, list[tuple[int, str]]]] = []
    block_comment = 0
    in_string = False
    raw_hashes: int | None = None
    str_start_line = 1
    str_buf: list[str] = []

    for idx, line in enumerate(lines):
        lineno = idx + 1
        starts_non_code = block_comment > 0 or in_string or raw_hashes is not None
        code_chars: list[str] = []
        finished_lits: list[tuple[int, str]] = []
        j = 0
        n = len(line)

        if in_string or raw_hashes is not None:
            str_buf.append("\n")

        while j < n:
            if block_comment > 0:
                if line[j : j + 2] == "/*":
                    block_comment += 1
                    j += 2
                elif line[j : j + 2] == "*/":
                    block_comment -= 1
                    j += 2
                else:
                    j += 1
                continue

            if raw_hashes is not None:
                close_seq = '"' + "#" * raw_hashes
                if line[j : j + len(close_seq)] == close_seq:
                    finished_lits.append((str_start_line, "".join(str_buf)))
                    str_buf = []
                    j += len(close_seq)
                    raw_hashes = None
                else:
                    str_buf.append(line[j])
                    j += 1
                continue

            if in_string:
                ch = line[j]
                if ch == "\\" and j + 1 < n:
                    nxt = line[j + 1]
                    str_buf.append(
                        {"n": "\n", "r": "\r", "t": "\t", '"': '"', "'": "'", "\\": "\\"}.get(
                            nxt, "\\" + nxt
                        )
                    )
                    j += 2
                elif ch == "\\":
                    # Line continuation backslash at end of line
                    j += 1
                elif ch == '"':
                    finished_lits.append((str_start_line, "".join(str_buf)))
                    str_buf = []
                    in_string = False
                    j += 1
                else:
                    str_buf.append(ch)
                    j += 1
                continue

            # Normal code state
            if line[j : j + 2] == "//":
                break
            if line[j : j + 2] == "/*":
                block_comment = 1
                j += 2
                continue

            # Byte/C/raw string prefix: r#"...", br#"...", cr#"..."
            if line[j] in ("r", "b", "c") and (j == 0 or not (line[j - 1].isalnum() or line[j - 1] == "_")):
                m_raw = re.match(r'(?:b|c)?r(#*)"', line[j:])
                if m_raw:
                    raw_hashes = len(m_raw.group(1))
                    str_start_line = lineno
                    str_buf = []
                    j += m_raw.end()
                    continue
                if line[j] == "b" and j + 1 < n and line[j + 1] == "'":
                    end_c = _match_char_literal(line, j + 1)
                    if end_c is not None:
                        j = end_c
                        continue
                if line[j] in ("b", "c") and j + 1 < n and line[j + 1] == '"':
                    in_string = True
                    str_start_line = lineno
                    str_buf = []
                    j += 2
                    continue

            if line[j] == "'":
                end_c = _match_char_literal(line, j)
                if end_c is not None:
                    j = end_c
                    continue

            if line[j] == '"':
                in_string = True
                str_start_line = lineno
                str_buf = []
                j += 1
                continue

            code_chars.append(line[j])
            j += 1

        result.append(("".join(code_chars), starts_non_code, finished_lits))

    return result


def scan_non_test_rust(lines: list[str]) -> tuple[int, str, list[tuple[int, str]]]:
    """Scan a Rust source file, skipping inline `#[cfg(test)] mod ... { ... }` blocks.

    Returns `(non_test_loc, non_test_code_only, non_test_string_literals)`.
    """
    lexed = lex_rust_lines(lines)
    n = len(lexed)
    loc = 0
    code_lines: list[str] = []
    literals: list[tuple[int, str]] = []

    i = 0
    while i < n:
        code, starts_non_code, lits = lexed[i]
        if not starts_non_code and CFG_TEST_RE.match(code.strip()):
            # Advance past blank/comment lines and stacked attributes (including multi-line).
            j = i + 1
            while j < n:
                j_code, j_non_code, _ = lexed[j]
                st = j_code.strip()
                if st == "":
                    j += 1
                    continue
                if not j_non_code and st.startswith("#["):
                    depth = 0
                    while j < n:
                        for ch in lexed[j][0]:
                            if ch == "[":
                                depth += 1
                            elif ch == "]":
                                depth -= 1
                        j += 1
                        if depth <= 0:
                            break
                    continue
                break
            if j < n and not lexed[j][1] and MOD_RE.match(lexed[j][0].strip()):
                mod_code = lexed[j][0]
                if "{" in mod_code or ";" not in mod_code:
                    depth = 0
                    found_brace = False
                    k = j
                    while k < n:
                        for ch in lexed[k][0]:
                            if ch == "{":
                                depth += 1
                                found_brace = True
                            elif ch == "}":
                                depth -= 1
                            elif ch == ";" and not found_brace:
                                # External `mod tests;` declaration after multi-line attributes; do not skip.
                                found_brace = False
                                k = -1
                                break
                        if k == -1:
                            break
                        k += 1
                        if found_brace and depth <= 0:
                            break
                    if k != -1:
                        i = k
                        continue

        loc += 1
        code_lines.append(code)
        literals.extend(lits)
        i += 1

    return loc, "\n".join(code_lines), literals


def split_top_level_commas(text: str) -> list[str]:
    parts: list[str] = []
    depth = 0
    start = 0
    for idx, ch in enumerate(text):
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        elif ch == "," and depth == 0:
            item = text[start:idx].strip()
            if item:
                parts.append(item)
            start = idx + 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def _count_lint_items_in_args(args_str: str) -> int:
    """Count lint names inside `allow(...)` / `expect(...)`, ignoring `reason = ...`."""
    count = 0
    for item in split_top_level_commas(args_str):
        if re.match(r"^reason\s*=", item):
            continue
        count += 1
    return count


def _is_test_only_cfg(cond: str) -> bool:
    c = cond.strip()
    if c == "test":
        return True
    m = re.match(r"^all\s*\((.*)\)\s*$", c, re.DOTALL)
    if m:
        return any(arg.strip() == "test" for arg in split_top_level_commas(m.group(1)))
    return False


def count_lint_exemptions(code_text: str) -> int:
    """Count non-test lint exemptions in comment/string-stripped Rust code.

    Counts each lint in `#!?[allow(...)]`, `#!?[expect(...)]`, and
    `#!?[cfg_attr(<non-test-cond>, ...allow(...)|expect(...))]`.
    """
    total = 0
    i = 0
    n = len(code_text)
    while i < n:
        if code_text[i] == "#":
            j = i + 1
            if j < n and code_text[j] == "!":
                j += 1
            while j < n and code_text[j].isspace():
                j += 1
            if j < n and code_text[j] == "[":
                depth = 1
                k = j + 1
                while k < n and depth > 0:
                    if code_text[k] == "[":
                        depth += 1
                    elif code_text[k] == "]":
                        depth -= 1
                    k += 1
                inner = code_text[j + 1 : k - 1].strip()
                total += _count_exemptions_in_attr(inner)
                i = k
                continue
        i += 1
    return total


def _count_exemptions_in_attr(inner: str) -> int:
    m = re.match(r"^(allow|expect)\s*\((.*)\)\s*$", inner, re.DOTALL)
    if m:
        return _count_lint_items_in_args(m.group(2))

    m_cfg = re.match(r"^cfg_attr\s*\((.*)\)\s*$", inner, re.DOTALL)
    if m_cfg:
        items = split_top_level_commas(m_cfg.group(1))
        if len(items) >= 2 and not _is_test_only_cfg(items[0]):
            return sum(_count_exemptions_in_attr(sub) for sub in items[1:])
    return 0


def count_cargo_toml_allows(cargo_toml: pathlib.Path) -> int:
    """Count lints explicitly set to `\"allow\"` in [lints.*] or [workspace.lints.*]."""
    if not cargo_toml.exists():
        return 0
    data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    total = 0
    for section in (data.get("lints", {}), data.get("workspace", {}).get("lints", {})):
        if not isinstance(section, dict):
            continue
        for group_val in section.values():
            if not isinstance(group_val, dict):
                continue
            for lint_val in group_val.values():
                if lint_val == "allow":
                    total += 1
                elif isinstance(lint_val, dict) and lint_val.get("level") == "allow":
                    total += 1
    return total


def strip_sql_comments(sql: str) -> str:
    """Remove SQL `--` and `/* ... */` comments without touching quoted SQL tokens."""
    out: list[str] = []
    i = 0
    n = len(sql)
    while i < n:
        if sql[i] in ("'", '"', "`"):
            quote = sql[i]
            out.append(quote)
            i += 1
            while i < n:
                if sql[i : i + 2] == quote * 2:
                    out.append(quote * 2)
                    i += 2
                elif sql[i] == quote:
                    out.append(quote)
                    i += 1
                    break
                else:
                    out.append(sql[i])
                    i += 1
            continue
        if sql[i] == "[":
            end = sql.find("]", i + 1)
            if end != -1:
                out.append(sql[i : end + 1])
                i = end + 1
                continue
        if sql[i : i + 2] == "--":
            nl = sql.find("\n", i)
            if nl == -1:
                break
            out.append("\n")
            i = nl + 1
            continue
        if sql[i : i + 2] == "/*":
            end = sql.find("*/", i + 2)
            if end == -1:
                break
            out.append(" ")
            i = end + 2
            continue
        out.append(sql[i])
        i += 1
    return "".join(out)


def mask_sql_string_literals(sql: str) -> str:
    """Replace contents of SQL `'...'` literals with `''` while preserving quoted identifiers."""
    out: list[str] = []
    i = 0
    n = len(sql)
    while i < n:
        if sql[i] in ('"', "`"):
            quote = sql[i]
            out.append(quote)
            i += 1
            while i < n:
                if sql[i : i + 2] == quote * 2:
                    out.append(quote * 2)
                    i += 2
                elif sql[i] == quote:
                    out.append(quote)
                    i += 1
                    break
                else:
                    out.append(sql[i])
                    i += 1
            continue
        if sql[i] == "[":
            end = sql.find("]", i + 1)
            if end != -1:
                out.append(sql[i : end + 1])
                i = end + 1
                continue
        if sql[i] == "'":
            out.append("''")
            i += 1
            while i < n:
                if sql[i : i + 2] == "''":
                    i += 2
                elif sql[i] == "'":
                    i += 1
                    break
                else:
                    i += 1
            continue
        out.append(sql[i])
        i += 1
    return "".join(out)


def count_sql_objects(sql_path: pathlib.Path) -> tuple[int, int, int]:
    """Return (tables, virtual_tables, views) from a SQL schema snapshot (comments ignored)."""
    cleaned = mask_sql_string_literals(strip_sql_comments(sql_path.read_text(encoding="utf-8")))
    return (
        len(SQL_TABLE_RE.findall(cleaned)),
        len(SQL_VTABLE_RE.findall(cleaned)),
        len(SQL_VIEW_RE.findall(cleaned)),
    )
