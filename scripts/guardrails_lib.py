# Shared Rust lexical scanner, Cargo workspace discovery, and SQL schema helpers
# used by scripts/check-budgets.py, scripts/check-clippy-config.py,
# scripts/check-schema.py, scripts/check-docs.py, and scripts/pr-summary.py so
# every guardrail uses identical parsing rules.

import dataclasses
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib

# Legacy v0.1 crates pending rewrite; remove each crate from this list as it is
# rewritten to adopt clippy.template.toml. Every newly created crate is strict
# from its first commit.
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

# Stands in for a string or char literal in lexed code, so a line holding one still reads as code.
LIT = "\x01"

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


# Cargo target kinds that ship; test, bench and example targets do not.
SHIPPED_TARGET_KINDS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro", "bin", "custom-build"}


@dataclasses.dataclass
class Member:
    """A Cargo workspace member: its name, version, real directory, and shipped target sources' real paths."""

    name: str
    version: str
    dir: str
    target_roots: set[str]


def workspace_members(root: pathlib.Path, manifest_path: str | None = None) -> list[Member]:
    """A Cargo workspace's members, from `cargo metadata`."""
    manifest = ["--manifest-path", manifest_path] if manifest_path else []
    done = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--color", "never", *manifest],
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
    return [
        Member(
            pkg["name"],
            pkg["version"],
            os.path.realpath(pathlib.Path(pkg["manifest_path"]).parent),
            {
                os.path.realpath(t["src_path"])
                for t in pkg.get("targets", [])
                if SHIPPED_TARGET_KINDS.intersection(t.get("kind", []))
            },
        )
        for pkg in meta.get("packages", [])
        if pkg.get("id") in ws_ids
    ]


def _manifest_members(root: pathlib.Path, manifest_path: pathlib.Path) -> set[str]:
    """Resolve workspace members declared in `manifest_path` to repo-relative paths."""
    base = manifest_path.parent
    manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    found: set[str] = set()
    if "package" in manifest:
        found.add(base.resolve().relative_to(root).as_posix())
    for pattern in manifest.get("workspace", {}).get("members", []):
        if any(ch in pattern for ch in "*?["):
            for m in sorted(base.glob(pattern)):
                if m.is_dir():
                    found.add(m.resolve().relative_to(root).as_posix())
        else:
            found.add((base / pattern).resolve().relative_to(root).as_posix())
    return found


def crate_workspaces(root: pathlib.Path, use_cargo: bool = True) -> dict[str, str]:
    """Map each crate directory to the manifest that supplies its inherited settings."""
    root = root.resolve()
    owners = {}
    for manifest in ("Cargo.toml", "apps/desktop/Cargo.toml"):
        if not (root / manifest).is_file():
            continue
        if use_cargo:
            members = {pathlib.Path(m.dir).relative_to(root).as_posix() for m in workspace_members(root, manifest)}
        else:
            members = _manifest_members(root, root / manifest)
        owners.update(dict.fromkeys(members, manifest))
    return owners


def discover_crates(root: pathlib.Path, use_cargo: bool = True) -> list[str]:
    """Return sorted repo-relative crate paths across root and apps/desktop workspaces."""
    return sorted(crate_workspaces(root, use_cargo))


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


# Without one of these, a line outside a literal and a comment is all code.
_LITERAL_OR_COMMENT_RE = re.compile(r"""["'/]""")
# Text inside a string that neither ends it nor escapes anything.
_STRING_RUN_RE = re.compile(r'[^\\"]+')
# Text inside an item that neither nests, ends it, nor may begin an attribute or `mod`.
_ITEM_RUN_RE = re.compile(r"[^#()\[\]{};m]+")


def lex_rust_lines(lines: list[str]) -> list[tuple[str, list[tuple[int, int, str]]]]:
    """Lex Rust lines once, returning per line `(code, finished_string_literals)`.

    `code` drops comments and replaces every literal with `LIT`: once where it
    opens, and once on each later line it spans that holds a non-blank part of
    it or its closing quote, so a line inside a literal still reads as code.
    `finished_string_literals` holds `(1-based start_line, start column in that
    line's code, content)` for string literals that close on this line.
    """
    result: list[tuple[str, list[tuple[int, int, str]]]] = []
    block_comment = 0
    in_string = False
    raw_hashes: int | None = None
    str_start = (1, 0)
    str_buf: list[str] = []

    for idx, line in enumerate(lines):
        if not (block_comment or in_string or raw_hashes is not None or _LITERAL_OR_COMMENT_RE.search(line)):
            result.append((line, []))
            continue
        lineno = idx + 1
        code_chars: list[str] = []
        finished_lits: list[tuple[int, int, str]] = []
        marked = False
        j = 0
        n = len(line)

        def mark() -> None:
            nonlocal marked
            if not marked:
                code_chars.append(LIT)
                marked = True

        def open_literal() -> None:
            nonlocal str_start, str_buf, marked
            str_start = (lineno, len(code_chars))
            str_buf = []
            code_chars.append(LIT)
            marked = True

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
                    mark()
                    finished_lits.append((*str_start, "".join(str_buf)))
                    str_buf = []
                    j += len(close_seq)
                    raw_hashes = None
                else:
                    if not line[j].isspace():
                        mark()
                    str_buf.append(line[j])
                    j += 1
                continue

            if in_string:
                if run := _STRING_RUN_RE.match(line, j):
                    if not run.group().isspace():
                        mark()
                    str_buf.append(run.group())
                    j = run.end()
                    continue
                ch = line[j]
                if not ch.isspace():
                    mark()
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
                    finished_lits.append((*str_start, "".join(str_buf)))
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
                # A comment separates tokens, as `mod/**/name` shows.
                code_chars.append(" ")
                block_comment = 1
                j += 2
                continue

            # Byte/C/raw string prefix: r#"...", br#"...", cr#"..."
            if line[j] in ("r", "b", "c") and (j == 0 or not (line[j - 1].isalnum() or line[j - 1] == "_")):
                m_raw = re.match(r'(?:b|c)?r(#*)"', line[j:])
                if m_raw:
                    raw_hashes = len(m_raw.group(1))
                    open_literal()
                    j += m_raw.end()
                    continue
                if line[j] == "b" and j + 1 < n and line[j + 1] == "'":
                    end_c = _match_char_literal(line, j + 1)
                    if end_c is not None:
                        code_chars.append(LIT)
                        j = end_c
                        continue
                if line[j] in ("b", "c") and j + 1 < n and line[j + 1] == '"':
                    in_string = True
                    open_literal()
                    j += 2
                    continue

            if line[j] == "'":
                end_c = _match_char_literal(line, j)
                if end_c is not None:
                    code_chars.append(LIT)
                    j = end_c
                    continue

            if line[j] == '"':
                in_string = True
                open_literal()
                j += 1
                continue

            code_chars.append(line[j])
            j += 1

        result.append(("".join(code_chars), finished_lits))

    return result


def _is_test_only_cfg(cond: str) -> bool:
    """Whether a `cfg(...)` predicate holds only under `cfg(test)`: `test` or `all(.., test, ..)`."""
    c = cond.strip()
    if c == "test":
        return True
    m = re.match(r"^all\s*\((.*)\)\s*$", c, re.DOTALL)
    if m:
        return any(_is_test_only_cfg(arg) for arg in split_top_level_commas(m.group(1)))
    return False


def _attr_is_test_cfg(inner: str) -> bool:
    if re.fullmatch(r"(?:tokio\s*::\s*)?test(?:\s*\(.*\))?", inner.strip(), re.DOTALL):
        return True
    m = re.match(r"^cfg\s*\((.*)\)\s*$", inner.strip(), re.DOTALL)
    if m is None:
        return False
    args = split_top_level_commas(m.group(1))
    return len(args) == 1 and _is_test_only_cfg(args[0])


def _attr_run(text: str, i: int) -> tuple[int, bool, list[tuple[int, str]]] | None:
    """Parse the attributes starting at `text[i] == '#'`.

    Returns `(end, inner, attrs)` where `attrs` holds `(offset of the
    attribute's body, body)` for each attribute in an unbroken run of outer
    attributes (or for a single inner `#![...]`), or None if `#` starts none.
    """
    n = len(text)
    attrs: list[tuple[int, str]] = []
    inner = False
    end = i
    j = i
    while j < n and text[j] == "#":
        k = j + 1
        bang = k < n and text[k] == "!"
        if bang:
            k += 1
        while k < n and text[k].isspace():
            k += 1
        if k >= n or text[k] != "[" or (bang and attrs):
            break
        depth = 0
        body = k + 1
        while k < n:
            if text[k] == "[":
                depth += 1
            elif text[k] == "]":
                depth -= 1
                if depth == 0:
                    break
            k += 1
        attrs.append((body, text[body:k]))
        end = min(k + 1, n)
        if bang:
            inner = True
            break
        j = end
        while j < n and text[j].isspace():
            j += 1
    if not attrs:
        return None
    return end, inner, attrs


_QUALIFIERS_RE = re.compile(
    r"\s*(?:(?:pub\s*(?:\([^)]*\))?|unsafe|safe|async|default|extern(?:\s*" + LIT + r")?"
    r"|const(?=\s+(?:fn|unsafe|async|extern)\b))\s+)*"
)
_WORD_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
# Items that end at a `;` or after their `{ ... }` body, never at a comma (generics, where clauses).
_BODY_ITEMS = {"fn", "impl", "trait", "mod", "struct", "enum", "union"}
# Items and statements that end only at a `;`, though a `{ ... }` value may come first.
_SEMI_ITEMS = {"const", "static", "use", "type", "let", "crate"}
_MOD_RE = re.compile(r"mod\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*([;{])")
_VIS_MOD_RE = re.compile(r"\s*(?:pub\s*(?:\([^)]*\))?\s+)?(?:unsafe\s+)?" + _MOD_RE.pattern)


def _generic_args_end(text: str, k: int) -> int | None:
    """If `text[k] == '<'` opens generic arguments, return the offset after their closing `>`.

    Only `Name<..>` or `::<..>` with no space before `<` qualifies, and the
    span is refused (None) at anything a type cannot hold: a literal, `;`,
    `{`, `}`, `=>`, `..`, a lone `:`, or an unmatched `)` or `]`. So a comparison
    such as `a < b, c: d > e` is never read as one span.
    """
    prev = text[k - 1] if k > 0 else ""
    if not (prev.isalnum() or prev == "_" or text[max(k - 2, 0) : k] == "::"):
        return None
    n = len(text)
    angle = 0
    nested = 0
    j = k
    while j < n:
        c = text[j]
        if c == "<":
            angle += 1
        elif c == ">" and text[j - 1] != "-":
            angle -= 1
            if angle == 0:
                return j + 1 if nested == 0 else None
        elif c in "([":
            nested += 1
        elif c in ")]":
            if nested == 0:
                return None
            nested -= 1
        elif c in ";{}" + LIT or text[j : j + 2] in ("=>", ".."):
            return None
        elif c == ":":
            if text[j + 1 : j + 2] != ":":
                return None
            j += 1
        j += 1
    return None


def _item_end(text: str, start: int) -> int:
    """End offset (exclusive) of the item, field, variant, or statement starting at `start`.

    Ends early rather than late when unsure, so text after a `#[cfg(test)]`
    item is never hidden: it stops before a bracket that closes an enclosing
    one, and a field, variant, argument, or statement ends at a top-level `,`
    or `;` (outside generic arguments), or after a top-level `{ ... }` (with a
    `,` or `;` right after it).
    """
    n = len(text)
    m = _QUALIFIERS_RE.match(text, start)
    after_quals = m.end() if m else start
    w = _WORD_RE.match(text, after_quals)
    word = w.group(0) if w else ""
    mode = "body" if word in _BODY_ITEMS else "semi" if word in _SEMI_ITEMS else "any"
    if word == "const" and w and text[w.end() :].lstrip().startswith("{"):
        mode = "any"  # an inline `const { .. }` block, not a `const NAME: T = ..;` item
    depth = 0
    k = start
    while k < n:
        c = text[k]
        if c == "<" and depth == 0 and mode == "any":
            close = _generic_args_end(text, k)
            if close is not None:
                k = close
                continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                return k
            depth -= 1
            if c == "}" and depth == 0 and mode != "semi":
                after = k + 1
                while after < n and text[after].isspace():
                    after += 1
                if after < n and text[after] in (";," if mode == "any" else ";"):
                    return after + 1
                return k + 1
        elif depth == 0 and (c == ";" or (c == "," and mode == "any")):
            return k + 1
        k += 1
    return n


def matching_brace(text: str, k: int) -> int:
    """Offset of the `}` closing the `{` at `k` (or the end of `text`)."""
    depth = 0
    for j in range(k, len(text)):
        if text[j] == "{":
            depth += 1
        elif text[j] == "}":
            depth -= 1
            if depth == 0:
                return j
    return len(text)


@dataclasses.dataclass
class ModDecl:
    """A `mod name;` declaration (file module), with the inline modules around it."""

    name: str
    path: str | None
    test: bool
    # Directory of each enclosing inline `mod x { .. }`: its `#[path]` or its name.
    scope: tuple[str, ...] = ()


@dataclasses.dataclass
class RustScan:
    loc: int
    code_text: str
    literals: list[tuple[int, str]]
    mods: list[ModDecl]


def scan_rust(lines: list[str]) -> RustScan:
    """Scan one Rust file for what ships: everything outside `#[cfg(test)]` items.

    An item, field, variant, or statement under an outer attribute run holding
    `#[cfg(test)]` or `#[cfg(all(.., test, ..))]` is skipped, and a file whose
    first code is `#![cfg(test)]` is skipped whole. `loc` counts the lines left
    with code (blank and comment-only lines are not counted; a line holding
    part of a literal is). `mods` lists `mod name;` declarations at module
    level, in inline modules too, marked `test` when under a test-only cfg.
    """
    lexed = lex_rust_lines(lines)
    code_lines = [code for code, _ in lexed]
    text = "\n".join(code_lines)
    n = len(text)
    line_offsets: list[int] = []
    off = 0
    for code in code_lines:
        line_offsets.append(off)
        off += len(code) + 1
    literal_at: dict[int, tuple[int, str]] = {}
    for _, lits in lexed:
        for start_line, col, content in lits:
            literal_at[line_offsets[start_line - 1] + col] = (start_line, content)

    def path_of(attrs: list[tuple[int, str]]) -> str | None:
        for body_off, body in attrs:
            m = re.match(r"\s*path\s*=\s*(" + LIT + r")\s*$", body)
            if m and body_off + m.start(1) in literal_at:
                return literal_at[body_off + m.start(1)][1]
        return None

    skip = bytearray(n)
    mods: list[ModDecl] = []

    def walk(lo: int, hi: int, scope: tuple[str, ...], in_test: bool, top: bool) -> bool:
        """Walk a module's `text[lo:hi]`; True when `top` and it opens with `#![cfg(test)]`."""
        depth = 0
        pending_path: str | None = None
        seen_code = False
        item_start: int | None = None
        i = lo
        while i < hi:
            if item_start is not None and (skipped := _ITEM_RUN_RE.match(text, i, hi)):
                i = skipped.end()
                continue
            c = text[i]
            if c == "#":
                run = _attr_run(text, i)
                if run is not None:
                    end, inner, attrs = run
                    is_test = any(_attr_is_test_cfg(body) for _, body in attrs)
                    if inner:
                        if is_test and top and depth == 0 and not seen_code:
                            return True
                        i = end
                        continue
                    seen_code = True
                    if item_start is None:
                        item_start = i
                    if is_test and not in_test:
                        item_end = min(_item_end(text, end), hi)
                        skip[i:item_end] = b"\x01" * (item_end - i)
                        m = _VIS_MOD_RE.match(text, end)
                        if depth == 0 and m and m.end() <= item_end:
                            name = m.group(1)
                            if m.group(2) == ";":
                                mods.append(ModDecl(name, path_of(attrs), True, scope))
                            else:
                                close = matching_brace(text, m.end() - 1)
                                walk(m.end(), close, scope + (path_of(attrs) or name,), True, False)
                        i = item_end
                        item_start = None
                        continue
                    pending_path = path_of(attrs)
                    i = end
                    continue
            if not c.isspace():
                seen_code = True
                if item_start is None:
                    item_start = i
            if c in "([{":
                depth += 1
                pending_path = None
            elif c in ")]}":
                depth -= 1
                pending_path = None
                if depth == 0:
                    item_start = None
            elif c == ";":
                pending_path = None
                if depth == 0:
                    item_start = None
            elif c == "m" and depth == 0 and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
                m = _MOD_RE.match(text, i)
                if m and m.end() <= hi:
                    name = m.group(1)
                    if m.group(2) == ";":
                        mods.append(ModDecl(name, pending_path, in_test, scope))
                        i = m.end()
                    else:
                        close = matching_brace(text, m.end() - 1)
                        inner_scope = scope + (pending_path or name,)
                        if walk(m.end(), close, inner_scope, in_test, not in_test):
                            # `mod x { #![cfg(test)] .. }`: the whole module is test code.
                            start = i if item_start is None else item_start
                            skip[start : close + 1] = b"\x01" * (close + 1 - start)
                            walk(m.end(), close, inner_scope, True, False)
                        i = close + 1
                    pending_path = None
                    item_start = None
                    continue
            i += 1
        return False

    if walk(0, n, (), False, True):
        skip[:] = b"\x01" * n
        mods.clear()
        walk(0, n, (), True, False)

    loc = 0
    kept_lines: list[str] = []
    for idx, code in enumerate(code_lines):
        base = line_offsets[idx]
        kept = code
        if 1 in skip[base : base + len(code)]:
            kept = "".join(ch for k, ch in enumerate(code) if not skip[base + k])
        kept_lines.append(kept)
        if kept.strip():
            loc += 1
    literals = sorted(lit for at, lit in literal_at.items() if not skip[at])
    return RustScan(loc, "\n".join(kept_lines), literals, mods)


def scan_non_test_rust(lines: list[str]) -> tuple[int, str, list[tuple[int, str]]]:
    """Return `(code lines, code text, string literals)` outside `#[cfg(test)]` items; see `scan_rust`."""
    scan = scan_rust(lines)
    return scan.loc, scan.code_text, scan.literals


def _is_target_root(rel: pathlib.Path) -> bool:
    """Whether Cargo builds this crate-relative file as a target by default (used without `cargo metadata`)."""
    parts = rel.parts
    return (
        parts in (("build.rs",), ("src", "lib.rs"), ("src", "main.rs"))
        or (len(parts) == 3 and parts[:2] == ("src", "bin"))
        or (len(parts) == 4 and parts[:2] == ("src", "bin") and parts[3] == "main.rs")
    )


def _rust_files(
    crate_dir: pathlib.Path, exclude_dirs: set[str] | None = None
) -> list[pathlib.Path]:
    """Crate-relative `.rs` paths, following symlinked folders, outside target/tests/benches/examples and nested workspace crates."""
    found: list[pathlib.Path] = []
    seen: set[str] = set()
    excluded = exclude_dirs or set()
    crate_real = os.path.realpath(crate_dir)
    for dirpath, dirnames, filenames in os.walk(crate_dir, followlinks=True):
        real = os.path.realpath(dirpath)
        if real in seen or (real != crate_real and real in excluded):
            dirnames[:] = []
            continue
        seen.add(real)
        cur = pathlib.Path(dirpath)
        dirnames[:] = sorted(
            d
            for d in dirnames
            if d not in ("target", "tests", "benches", "examples")
            and os.path.realpath(cur / d) not in excluded
        )
        rel_dir = cur.relative_to(crate_dir)
        found.extend(rel_dir / f for f in sorted(filenames) if f.endswith(".rs"))
    return found


def shipped_rust_files(
    crate_dir: pathlib.Path,
    target_roots: set[str] | None = None,
    exclude_dirs: set[str] | None = None,
) -> dict[pathlib.Path, RustScan]:
    """Scan a crate's Rust files and return those that ship, keyed by crate-relative path.

    `target_roots` holds the real paths of the crate's Cargo target sources
    (from `cargo metadata`); without it, the default layout's roots are used.
    `exclude_dirs` holds real directory paths of other workspace crates so
    nested workspace members are scanned only under their own crate entry.
    A file is left out when `is_excluded_test_file` says so (unless it is a
    target source), or when it is
    reached only through `#[cfg(test)] mod x;` declarations: `x.rs`,
    `x/mod.rs` or a `#[path]` target, the modules those declare, and anything
    else under `x/`. Every other file counts, including files no module
    declares, so nothing hides by being declared in an unexpected way. A file
    reached through a symlink counts once.
    """
    scans: dict[pathlib.Path, RustScan] = {}
    for rel in _rust_files(crate_dir, exclude_dirs):
        scans[rel] = scan_rust((crate_dir / rel).read_text(encoding="utf-8").splitlines())
    real = {rel: os.path.realpath(crate_dir / rel) for rel in scans}
    if target_roots is None:
        roots = {rel for rel in scans if _is_target_root(rel)}
    else:
        roots = {rel for rel in scans if real[rel] in target_roots}

    def norm(path: pathlib.Path) -> pathlib.Path:
        return pathlib.Path(os.path.normpath(path))

    def resolve(
        path_targets: set[pathlib.Path],
    ) -> tuple[dict[pathlib.Path, list[tuple[pathlib.Path, bool]]], set[pathlib.Path], list[pathlib.Path], set[pathlib.Path]]:
        edges: dict[pathlib.Path, list[tuple[pathlib.Path, bool]]] = {}
        declared: set[pathlib.Path] = set()
        test_dirs: list[pathlib.Path] = []
        found_path_targets: set[pathlib.Path] = set()
        for rel, scan in scans.items():
            mod_rs = rel.name == "mod.rs" or rel in roots or rel in path_targets
            base = rel.parent if mod_rs else rel.parent / rel.stem
            out: list[tuple[pathlib.Path, bool]] = []
            for d in scan.mods:
                inline = norm(base.joinpath(*d.scope)) if d.scope else base
                if d.path is not None:
                    target = norm((inline if d.scope else rel.parent) / d.path)
                    found_path_targets.add(target)
                    targets = [target]
                else:
                    targets = [inline / f"{d.name}.rs", inline / d.name / "mod.rs"]
                    if d.test:
                        test_dirs.append(inline / d.name)
                for t in targets:
                    if t in scans:
                        out.append((t, d.test))
                        declared.add(t)
            edges[rel] = out
        return edges, declared, test_dirs, found_path_targets

    path_targets: set[pathlib.Path] = set()
    while True:
        edges, declared, test_dirs, found = resolve(path_targets)
        # Only grows, so it settles even when a target's kind changes what it declares.
        new_targets = path_targets | found
        if new_targets == path_targets:
            break
        path_targets = new_targets

    def under_test_dir(rel: pathlib.Path) -> bool:
        return any(rel.is_relative_to(d) for d in test_dirs)

    reached: set[pathlib.Path] = set()
    todo = [rel for rel in scans if rel in roots or (rel not in declared and not under_test_dir(rel))]
    while todo:
        rel = todo.pop()
        if rel not in reached:
            reached.add(rel)
            todo.extend(t for t, test in edges[rel] if not test)
    shipped: dict[pathlib.Path, RustScan] = {}
    counted: set[str] = set()
    for rel in sorted(reached):
        if (rel in roots or not is_excluded_test_file(rel)) and real[rel] not in counted:
            counted.add(real[rel])
            shipped[rel] = scans[rel]
    return shipped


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


DIRECT_IGNORE_RE = re.compile(r"^\s*#\[\s*ignore(?:\s*=|\s*\(|\s*\])")
CFG_ATTR_RE = re.compile(r"^\s*#\[\s*cfg_attr\s*\((.*)\)\s*\]\s*$")


def is_ignore_attr(line: str) -> bool:
    """Whether a one-line attribute ignores a test: `#[ignore]` or `#[cfg_attr(<cond>, ..., ignore)]`."""
    code = line.split("//", 1)[0]
    if DIRECT_IGNORE_RE.match(code):
        return True
    m = CFG_ATTR_RE.match(code)
    if not m:
        return False
    items = split_top_level_commas(m.group(1))
    return any(re.match(r"^ignore(?:\s*=|\s*\(|$)", item.strip()) for item in items[1:])


def _count_lint_items_in_args(args_str: str) -> int:
    """Count lint names inside `allow(...)` / `expect(...)`, ignoring `reason = ...`."""
    count = 0
    for item in split_top_level_commas(args_str):
        if re.match(r"^reason\s*=", item):
            continue
        count += 1
    return count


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
