# Tests scripts/check-budgets.py and the scanner in scripts/guardrails_lib.py:
# code-line counting (blank and comment lines never count, literal lines do),
# skipping #[cfg(test)] items of every kind and #[cfg(test)] mod x; files while
# keeping #[cfg(not(test))] ones, external-only dependency counting from
# `cargo tree` output (colour, (*) and (proc-macro) markers, first-party
# workspace paths), the --cutover cap, and, in a scratch repository, adversarial
# lexical edge cases: multiline raw strings containing fake #[cfg(test)] blocks,
# '"' char literals, cfg_attr(..., allow(...)), multi-lint allow(a, b),
# Cargo.toml [lints] = "allow", quoted and commented CREATE TABLE, replica
# virtual tables, and fail-closed checks on missing schema/contract snapshots.

import importlib.util
import os
import pathlib
import subprocess
import sys
import tempfile

scripts = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(scripts))
import guardrails_lib as gl

script = scripts / "check-budgets.py"
spec = importlib.util.spec_from_file_location("check_budgets", script)
assert spec is not None and spec.loader is not None
cb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cb)
failed = False


def check(ok: bool, what: str) -> None:
    global failed
    if not ok:
        print(f"error: {what}", file=sys.stderr)
        failed = True


def run_budgets(root: pathlib.Path, *extra: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(script), "--root", str(root), "--skip-cargo", *extra],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        encoding="utf-8",
    )


def loc_of(src: str) -> int:
    return gl.scan_rust(src.splitlines()).loc


def expect_loc(src: str, want: int, what: str) -> None:
    got = loc_of(src)
    check(got == want, f"{what}: counted {got} code lines, want {want}")


# --- Code lines: blank and comment lines never count; code and literal lines do.
expect_loc(
    "//! Crate docs.\n"
    "\n"
    "/// Doc comment.\n"
    "/* block\n"
    "   comment */\n"
    "pub fn f() -> u8 { // trailing comment\n"
    "    /* inline */ 1\n"
    "}\n"
    "   \n"
    "// pub fn hidden() {}\n",
    3,
    "blank, doc, line and block comments",
)
expect_loc(
    'pub const SQL: &str = r#"\n'
    "    SELECT a\n"
    "\n"
    "    FROM t\n"
    '"#;\n'
    "pub const LIST: &[&str] = &[\n"
    '    "a"\n'
    "];\n",
    7,
    "lines inside literals count, blank lines inside them do not",
)

# --- #[cfg(test)] items of every kind are skipped; what follows them counts.
expect_loc(
    "#[cfg(test)]\n"
    "fn helper() {\n"
    '    let s = "} ; {";\n'
    "    if true { let _ = [1; 2]; }\n"
    "}\n"
    "pub fn kept1() {}\n"
    "#[allow(dead_code)]\n"
    "#[cfg(test)]\n"
    "#[inline]\n"
    "pub(crate) fn stacked<A, B>(a: A, b: B) where A: Clone {\n"
    "    let _ = (a, b);\n"
    "}\n"
    "pub fn kept2() {}\n"
    "#[cfg(test)] struct Unit;\n"
    "#[cfg(test)]\n"
    "struct Tuple(u8, u16);\n"
    "#[cfg(test)]\n"
    "pub(crate) const C: Point = Point { x: 1, y: 2 };\n"
    "#[cfg(test)]\n"
    "const D: u8 = Point { x: 1, y: 2 }\n"
    "    .x;\n"
    "#[cfg(test)]\n"
    "use std::{fmt, io};\n"
    "#[cfg(test)]\n"
    "static S: &str = \";{\";\n"
    "#[cfg(test)]\n"
    "type Pair<A, B> = (A, B);\n"
    "#[cfg(all(unix, test))]\n"
    "impl Point {\n"
    "    fn nested(&self) { { } }\n"
    "}\n"
    "#[cfg(test)]\n"
    "macro_rules! m { () => {}; }\n"
    "#[cfg(test)]\n"
    "enum E { A, B }\n"
    "#[cfg(all(test, feature = \"x\"))]\n"
    "trait T { fn t(&self); }\n"
    "pub fn kept3() {}\n",
    3,
    "standalone #[cfg(test)] items",
)
expect_loc(
    "#[cfg(not(test))]\n"
    "fn shipped() {}\n"
    "#[cfg(any(test, unix))]\n"
    "fn also_shipped() {}\n"
    "#[cfg(all(not(test), unix))]\n"
    "fn shipped_too() {}\n",
    6,
    "#[cfg(not(test))], #[cfg(any(test, ..))] and #[cfg(all(not(test), ..))] items",
)
expect_loc(
    "pub struct S {\n"
    "    #[cfg(test)]\n"
    "    probe: HashMap<u8, u8>,\n"
    "    pub kept: u8,\n"
    "    #[cfg(test)]\n"
    "    last: u8\n"
    "}\n"
    "pub fn new() -> S {\n"
    "    #[cfg(test)]\n"
    "    {\n"
    "        count += 1;\n"
    "    }\n"
    "    #[cfg(test)]\n"
    "    let x = Foo { a: 1 };\n"
    "    S {\n"
    "        #[cfg(test)]\n"
    "        probe: Default::default(),\n"
    "        kept: 0,\n"
    "        #[cfg(test)]\n"
    "        last: 0\n"
    "    }\n"
    "}\n",
    8,
    "#[cfg(test)] fields, struct-literal fields, statements and blocks",
)
expect_loc(
    "pub struct S {\n"
    "    #[cfg(test)]\n"
    "    a: Result<Vec<(A, B)>, E>,\n"
    "    #[cfg(test)]\n"
    "    b: Box<dyn Iterator<Item = fn(u8) -> u8>>,\n"
    "    #[cfg(test)]\n"
    "    c: std::collections::HashMap<u8, Vec<u8>>,\n"
    "    kept: u8,\n"
    "}\n",
    3,
    "#[cfg(test)] fields with commas inside generic arguments",
)
expect_loc(
    "pub fn f() -> S {\n"
    "    S {\n"
    "        #[cfg(test)]\n"
    "        flag: a<b,\n"
    '''        kept: "SELECT json_extract(doc, '$.a') FROM t" > "",\n'''
    "    }\n"
    "}\n",
    5,
    "a comparison after a #[cfg(test)] field must not hide the next field",
)
expect_loc(
    "pub fn f() -> S {\n"
    "    S {\n"
    "        #[cfg(test)]\n"
    "        flag: a<b,\n"
    "        kept: c > d,\n"
    "    }\n"
    "}\n",
    5,
    "a comparison with no literal after a #[cfg(test)] field must not hide the next field",
)
scan = gl.scan_rust(
    [
        "pub fn f(a: u8, b: u8) -> S {",
        "    S {",
        "        #[cfg(test)]",
        "        flag: a<b, ..if a > b {",
        """            S { q: "SELECT json_extract(doc, '$.a') FROM t" }""",
        "        } else { S::default() }",
        "    }",
        "}",
    ]
)
check(scan.loc == 7, f"a #[cfg(test)] field must not reach across `..` struct update syntax, counted {scan.loc}")
check(len(scan.literals) == 1, f"the struct update's literal must stay visible, got {scan.literals}")
scan = gl.scan_rust(
    [
        "pub mod t {",
        "    #![cfg(test)]",
        "    pub fn x() {}",
        "    mod sub;",
        "}",
        "pub mod u {",
        "    pub fn y() { emit!(#![cfg(test)]); }",
        "}",
    ]
)
check(scan.loc == 3, f"an inline module opening with #![cfg(test)] must not count, counted {scan.loc}")
check(scan.mods == [gl.ModDecl("sub", None, True, ("t",))], f"its modules must be test modules, got {scan.mods}")
check(gl._generic_args_end("HashMap<u8, Vec<(u8, u8)>>,", 7) == 26, "generic arguments span to their closing >")
check(gl._generic_args_end("a < b, c > d", 2) is None, "a spaced < must not open generic arguments")
check(gl._generic_args_end("a<b, c: d>", 1) is None, "a lone : must end generic arguments")
check(gl._generic_args_end("a<b => c>", 1) is None, "=> must end generic arguments")
expect_loc("#[cfg(test,)]\nfn t() {}\n#[cfg(all(test, unix,))]\nfn u() {}\npub fn kept() {}\n", 1, "#[cfg(test,)]")
expect_loc(
    'pub const RAW: &str = r#"\n#[cfg(test)]\nfn f() {\n"#;\npub fn after() {}\n',
    5,
    "a raw string faking #[cfg(test)]",
)
scan = gl.scan_rust(
    "#[cfg(test)]\n"
    "#[allow(clippy::unwrap_used)]\n"
    "fn t() {\n"
    """    let _ = "SELECT json_extract(a, '$.b') FROM t";\n"""
    "    #[allow(dead_code)]\n"
    "    fn inner() {}\n"
    "}\n"
    "#[allow(dead_code)]\n"
    'pub const Q: &str = "SELECT 1";\n'.splitlines()
)
check(gl.count_lint_exemptions(scan.code_text) == 1, "exemptions inside or on #[cfg(test)] items must not count")
check(scan.literals == [(9, "SELECT 1")], f"literals of #[cfg(test)] items must be dropped, got {scan.literals}")
check(gl.scan_rust(["#![cfg(test)]", "pub fn f() {}"]).loc == 0, "a #![cfg(test)] file must not count")
check(
    gl.scan_rust(["//! Docs.", "#![allow(dead_code)]", "#![cfg(test)]", "mod m;"]).mods == [gl.ModDecl("m", None, True)],
    "a #![cfg(test)] file's modules must be test modules",
)
check(
    gl.scan_rust(["pub fn f() {", "    emit!(#![cfg(test)]);", "}", "pub fn g() {}"]).loc == 4,
    "#![cfg(test)] after the file's first code must not hide the file",
)
scan = gl.scan_rust(
    [
        "pub fn f() {",
        "    #[cfg(test)]",
        "    const { () }",
        """    let q = "SELECT json_extract(doc, '$.a') FROM t";""",
        "}",
    ]
)
check(scan.loc == 3, f"a #[cfg(test)] const block must not hide the next statement, counted {scan.loc}")
check(
    scan.literals == [(4, "SELECT json_extract(doc, '$.a') FROM t")],
    f"a #[cfg(test)] const block must not hide the next statement's literals, got {scan.literals}",
)
check(gl.scan_rust(["pub mod/**/shared;"]).mods == [gl.ModDecl("shared", None, False)], "mod/**/name declares name")

# --- #[cfg(test)] mod x; files are left out with the modules they declare.
with tempfile.TemporaryDirectory(prefix="ritornel-check-budgets-mods-") as tmp:
    crate = pathlib.Path(tmp)
    files = {
        "src/lib.rs": (
            "#[cfg(test)]\nmod foo;\n"
            "#[cfg(all(test, unix))]\n#[allow(dead_code)]\npub(crate) mod bar;\n"
            "#[cfg(not(test))]\nmod keep;\n"
            "#[cfg(test)]\n#[path = \"elsewhere/x.rs\"]\nmod px;\n"
            "#[cfg(test)]\n#[path = \"shared.rs\"]\nmod shared_for_tests;\n"
            "mod shared;\n"
            "mod a;\n"
            "#[cfg(test)] mod bin;\n"
            "mod inline {\n    #[cfg(test)]\n    mod deeper;\n    pub mod prod;\n}\n"
            "#[path = \"p\"]\nmod pinl {\n    mod q;\n}\n"
            "#[cfg(test)]\nmod tmod {\n    mod helper;\n    #[path = \"tp.rs\"]\n    mod tp;\n}\n"
            "#[cfg(test)] #[path = \"aliased.rs\"] mod aliased_for_tests;\n"
            "pub mod/**/aliased;\n"
            "mod linked;\n"
            "#[cfg(test)]\nmod custom;\n"
        ),
        "src/inline/deeper.rs": "pub fn deeper() {}\n",
        "src/inline/prod.rs": "pub fn prod() {}\n",
        "src/p/q.rs": "pub fn q() {}\n",
        "src/tmod/helper.rs": "pub fn helper() {}\n",
        "src/tmod/tp.rs": "pub fn tp() {}\n",
        "src/aliased.rs": "pub fn aliased() {}\n",
        "src/custom.rs": "fn main() {}\n",
        "src/test_tool.rs": "fn main() {}\n",
        "src/foo.rs": "mod inner;\npub fn f() {}\n",
        "src/foo/inner.rs": "pub fn i() {}\n",
        "src/foo/undeclared.rs": "pub fn u() {}\n",
        "src/bar/mod.rs": "pub mod deep;\n",
        "src/bar/deep.rs": "pub fn d() {}\n",
        "src/keep.rs": "pub fn k() {}\n",
        "src/elsewhere/x.rs": "pub fn x() {}\n",
        "src/shared.rs": "pub fn s() {}\n",
        "src/a.rs": "#[cfg(test)]\nmod b;\nmod c;\n",
        "src/a/b.rs": "pub fn b() {}\n",
        "src/a/c.rs": "pub fn c() {}\n",
        "src/bin/tool.rs": "fn main() {}\n",
        "src/deeper.rs": "pub fn orphan() {}\n",
        "src/fake.rs": "pub fn by_name() {}\n",
    }
    crate = pathlib.Path(tmp) / "crate"
    for rel, content in files.items():
        (crate / rel).parent.mkdir(parents=True, exist_ok=True)
        (crate / rel).write_text(content, encoding="utf-8")
    # A module folder that is a symlink to one outside the crate.
    outside = pathlib.Path(tmp) / "outside"
    outside.mkdir()
    (outside / "mod.rs").write_text("pub fn linked() {}\n", encoding="utf-8")
    (crate / "src/linked").symlink_to(outside, target_is_directory=True)
    shared = [
        "src/a.rs", "src/a/c.rs", "src/aliased.rs", "src/deeper.rs", "src/inline/prod.rs",
        "src/keep.rs", "src/lib.rs", "src/linked/mod.rs", "src/p/q.rs", "src/shared.rs",
    ]
    got = sorted(p.as_posix() for p in gl.shipped_rust_files(crate))
    want = sorted(shared + ["src/bin/tool.rs"])
    check(got == want, f"shipped files (default layout): got {got}, want {want}")
    # Cargo's own target list wins: [[bin]]s at src/custom.rs and
    # src/test_tool.rs ship whatever declares them or however they are named,
    # and with autobins = false src/bin/tool.rs is no target.
    roots = {os.path.realpath(crate / rel) for rel in ("src/lib.rs", "src/custom.rs", "src/test_tool.rs")}
    got = sorted(p.as_posix() for p in gl.shipped_rust_files(crate, roots))
    want = sorted(shared + ["src/custom.rs", "src/test_tool.rs"])
    check(got == want, f"shipped files (cargo targets): got {got}, want {want}")

# A #[path] whose target depends on whether its file is itself a #[path]
# target must still settle (here `src/leaf.rs` flips between two readings).
with tempfile.TemporaryDirectory(prefix="ritornel-check-budgets-paths-") as tmp:
    crate = pathlib.Path(tmp)
    (crate / "src").mkdir()
    (crate / "src/lib.rs").write_text("mod leaf;\n", encoding="utf-8")
    (crate / "src/leaf.rs").write_text(
        '#[path = ".."]\nmod inner {\n    #[path = "leaf.rs"]\n    mod alternate;\n}\n', encoding="utf-8"
    )
    try:
        done = subprocess.run(
            [
                sys.executable,
                "-c",
                "import pathlib, sys; sys.path.insert(0, sys.argv[1]); import guardrails_lib as gl; "
                "print(sorted(p.as_posix() for p in gl.shipped_rust_files(pathlib.Path(sys.argv[2]))))",
                str(scripts),
                str(crate),
            ],
            stdout=subprocess.PIPE,
            encoding="utf-8",
            timeout=60,
        )
        check(
            done.stdout.strip() == "['src/leaf.rs', 'src/lib.rs']",
            f"self-referential #[path] modules: got {done.stdout.strip()!r}",
        )
    except subprocess.TimeoutExpired:
        check(False, "resolving self-referential #[path] modules must terminate")

# Count SQLite reads in the scope where the row is bound. Identical spellings
# on collections, including a slice also named row, are common.
for source, want in [
    ("fn read(item: &rusqlite::Row<'_>) { item /* column */ . get ( 0 ); }", 1),
    ("stm.query_map(params![call(a, b)], move |found| found.get :: <_, Option<[u8; 16]>> (3))", 1),
    ("conn.query_row(SQL, [], |r| Ok((r.get(0)?, r.get(1)?)))", 2),
    ("fn read(connection: &Connection) { ordered.visit(connection, |index, item| item.get(0)) }", 1),
    ("fn read(connection: &Connection) { rows(connection, SQL, |f| f.get(0)) }", 1),
    ("let mut rows = stmt.query([])?; while let Some(r) = rows.next()? { r.get(0); }", 1),
    ("while let Some(row) = packets.next()? { row.get(0); }", 0),
    ("fn read(r: &Row, i: usize) { r.get(i); r.get(i+2); }", 2),
    ("fn read(r: &Row) { for i in 1..n { r.get(i); } }", 1),
    ("rusqlite :: Row :: get :: <_, Vec<u8>> (rows.next()?, 0,)", 1),
    ('fn read(row: &Row, name: &str) { row.get("title"); Row::get(row, name); }', 0),
    ("fn read(row: &[u8]) { row.get(0); HashMap::get(map, &0); }", 0),
    ("stmt.query_map([], |row| row.get(0)); values.iter().map(|row| row.get(0));", 1),
    ("fn read(row: &Row) { { let row = bytes; row.get(0); } row.get(1); }", 1),
    ("fn read(row: &Row) { data.iter().map(|row| row.get(0)); row.get(1); }", 1),
    ("fn read(row: &Row) { self.row.get(1); values.get(0); row.get_ref(2); }", 1),
    ("stmt.query_one([], |r| (r.get_unwrap(0), Row::get_ref_unwrap(r, 1)))", 2),
    ('stmt.query_one([], |r| (r.get_ref("name"), r.get_unwrap("title")))', 0),
    ("items.list(ctx, |row| row.get(0))", 0),
    ("use rusqlite::Connection; items.list(ctx, |row| row.get(0))", 0),
    ("items.rows(ctx, |row| row.get(0))", 0),
    ("items.visit(ctx, |i, row| row.get(0))", 0),
    ("for_each_in(ctx, xs, |row| row.get(0))", 0),
    ("xs.map(|row: &Row| row.get(0)).and_then(|row| row.get(1))", 1),
    ("let pair = (|row: &Row| row.get(0), row.get(1));", 1),
    ("let ops = [|row: &Row| row.get(0)]; row.get(1);", 1),
    ("{ let op = |row: &Row| row.get(0); } row.get(1);", 1),
    ("let op = { |row: &Row| row.get(0) }; row.get(1);", 1),
    ("let op = |n, row: &Row, i: usize| -> Result<_, Error> { row.get(i) }; row.get(1);", 1),
    ("let mut rs = match kind { A => stmt.query([])?, B => other.query([])? }; "
     "while let Some(r) = rs.next()? { r.get(0); }", 1),
    ("let mut rs: rusqlite::Rows<'_> = self.conn.prepare(SQL)?.query([])?; "
     "let Some(r) = rs.next()? else { return Ok(()); }; r.get(2);", 1),
    ("{ let mut rs = self.stmt.raw_query(); let Some(r) = rs.next()? else { return }; r.get(0) } "
     "r.get(1)", 1),
    ("let rs = stmt.query([])?; let rs = packets; "
     "while let Some(row) = rs.next()? { row.get(0); }", 0),
]:
    got = cb.positional_row_gets(gl.scan_rust(source.splitlines()).code_text)
    check(got == want, f"{source}: counted {got} positional reads, want {want}")

for source, want in [
    ("r.unwrap_or_else(std :: sync :: PoisonError :: into_inner)", 1),
    ("PoisonError::into_inner(err)", 1),
    ("state.lock().unwrap_or_else(|err| err.into_inner())", 1),
    ("state.write().unwrap_or_else(move |poison| { poison . into_inner ( ) })", 1),
    ("m.lock().unwrap_or_else(|e| { report(&e); e.into_inner() })", 1),
    ("match mutex.lock() { Ok(g) => g, Err(e) => e.into_inner() }", 1),
    ("match writer.into_inner() { Ok(file) => file, Err(e) => e.into_inner() }", 0),
    ("state.read().unwrap_or_else(|err| other.into_inner())", 0),
    ("writer.into_inner().unwrap_or_else(|err| err.into_inner())", 0),
    ("match self.get_state().lock() { Ok(g) => { match writer.into_inner() { "
     "Err(e) => e.into_inner(), Ok(x) => x } }, Err(e) if check(&e) => Some(e.into_inner()), }", 1),
    ("match m.lock() { Err(e) => { match writer.into_inner() { Err(e) => e.into_inner(), Ok(x) => x }; "
     "e.into_inner() }, Ok(g) => g }", 1),
    ("match m.lock() { Ok(g) => match writer.into_inner() { Err(e) => e.into_inner(), Ok(x) => x } "
     "Err(e) => e.into_inner() }", 1),
    ("match writer.into_inner() { Err(e) if ready() => Some(e.into_inner()), Ok(x) => x }", 0),
    ("mutex.lock().unwrap_or_else(|mut e: std::sync::PoisonError<_>| (*e.into_inner()).clone())", 1),
    ("state.read().map_or_else(|e| Some(e.into_inner()), |e| Some(e.into_inner()))", 1),
    ("state.write().map_or_else(|e| other.into_inner(), |e| e.into_inner())", 0),
    ("if let Err(mut e) = self.get_state().lock() { log(e.into_inner()) } else { e.into_inner() }", 1),
    ("if let Err(e) = writer.into_inner() { log(e.into_inner()) }", 0),
    ("match m.try_lock() { Err(TryLockError::Poisoned(mut e)) => Some(e.into_inner()), _ => None }", 1),
    ("match err { std::sync::TryLockError::Poisoned(e) => e.into_inner(), _ => return }", 1),
    ("if let Err(TryLockError::Poisoned(e)) = m.try_read() { e.into_inner() }", 1),
    ("cv.wait(g).unwrap_or_else(|e| e.into_inner())", 1),
    ("cv.wait_while(g, |x| check(x)).map_or_else(|e| Some(e.into_inner()), Some)", 1),
    ("match cv.wait_timeout(g, duration()) { Err(e) => Some(e.into_inner()), Ok(v) => Some(v) }", 1),
    ("if let Err(e) = cv.wait_timeout_while(g, d, |x| { check(x) }) { e.into_inner() }", 1),
    ("Mutex::into_inner(lock); token.into_inner(); BufWriter::into_inner(output);", 0),
]:
    got = cb.poison_recoveries(gl.scan_rust(source.splitlines()).code_text)
    check(got == want, f"{source}: counted {got} poison recoveries, want {want}")

# --- External dependencies: colour, markers and first-party paths.
ws = "/repo/crates/ritornel-contract"
check(
    cb.parse_tree_line("async-trait v0.1.92 (proc-macro) \x1b[33m\x1b[2m(*)\x1b[39m\x1b[22m")
    == ("async-trait", "0.1.92", ""),
    "a coloured (proc-macro) (*) line must parse as the bare package",
)
check(
    cb.parse_tree_line(f"ritornel-contract v0.1.0 ({ws}) (*)") == ("ritornel-contract", "0.1.0", ws),
    "a path package's source must be its path",
)
try:
    cb.parse_tree_line("not a package line")
    check(False, "an unexpected cargo tree line must be rejected")
except ValueError:
    pass
plain = "\n".join(
    [
        f"ritornel-contract v0.1.0 ({ws})",
        "serde v1.0.0",
        "serde_derive v1.0.0 (proc-macro)",
        "vendored v0.1.0 (/repo/vendor/vendored)",
        "gpui v0.3.0 (https://github.com/example/gpui?rev=abc#abc)",
        f"ritornel-contract v0.1.0 ({ws}) (*)",
        "serde v1.0.0 (*)",
        "serde_derive v1.0.0 (proc-macro) (*)",
        "serde v1.0.1",
    ]
)
coloured = plain.replace(" (*)", " \x1b[33m\x1b[2m(*)\x1b[39m\x1b[22m")
first_party = {("ritornel-contract", "0.1.0", os.path.realpath(ws))}
check(cb.count_external_packages(plain, first_party) == 5, "external packages: workspace path excluded, vendored path counted")
check(
    cb.count_external_packages(coloured, first_party) == 5,
    "external packages must count the same under CARGO_TERM_COLOR=always",
)
check(
    cb.count_external_packages(plain.replace(ws, "/elsewhere/ritornel-contract"), first_party) == 6,
    "a same-named path crate outside the workspace must count",
)
check(
    cb.count_external_packages(plain.replace(ws, "/repo/\x1b[31mcrates/ritornel-contract"), first_party) == 6,
    "a path crate whose path holds an escape sequence must count",
)
check(
    cb.count_external_packages(plain.replace("ritornel-contract v0.1.0", "ritornel-contract v0.1.1"), first_party) == 6,
    "a path crate at a workspace member's path but another version must count",
)


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def base_budgets(
    max_shipped: int = 20,
    cutover_max: int | None = None,
    max_exemptions: int = 0,
    extra_crate: str = "",
    replica_required: bool = False,
    max_replica_vtables: int = 0,
) -> str:
    return f"""[workspace]
max_shipped_loc = {max_shipped}
cutover_max_shipped_loc = {max_shipped if cutover_max is None else cutover_max}
max_lint_exemptions = {max_exemptions}
max_unmigrated_clippy_crates = {len(gl.LEGACY_UNMIGRATED_CRATES)}
max_positional_row_gets = 0
max_poison_into_inner = 0
max_workspace_deps = 10
max_headless_hub_deps = 10
max_desktop_deps = 10

[schema]
max_library_tables = 1
max_library_virtual_tables = 0
max_library_views = 0
max_server_tables = 1
replica_schema_required = {'true' if replica_required else 'false'}
max_replica_tables = 1
max_replica_virtual_tables = {max_replica_vtables}

[contract]
max_rpcs = 1
max_wire_types = 1

[binaries]
max_player_server_mib = 20
max_ritornelctl_mib = 10

[crates."crates/alpha"]
baseline_loc = 5
shipped = true
{extra_crate}
"""


with tempfile.TemporaryDirectory(prefix="ritornel-check-budgets-") as tmp:
    root = pathlib.Path(tmp)
    write(root / "Cargo.toml", '[workspace]\nmembers = ["crates/*"]\n')
    write(root / "crates/alpha/Cargo.toml", '[package]\nname = "alpha"\nversion = "0.1.0"\n')
    write(
        root / "crates/alpha/src/lib.rs",
        '#![cfg_attr(test, allow(clippy::unwrap_used))]\n'
        'pub fn hi(c: char) -> bool {\n'
        '    // #[allow(dead_code)] in a comment is ignored\n'
        '    c == \'"\'\n'
        '}\n'
        '\n'
        '#[cfg(test)]\n'
        '#[allow(\n'
        '    clippy::unwrap_used,\n'
        '    clippy::indexing_slicing,\n'
        ')]\n'
        'mod tests {\n'
        '    #[test]\n'
        '    fn t() {\n'
        '        let _s = "brace } inside string";\n'
        '        assert!(super::hi(\'"\'));\n'
        '    }\n'
        '}\n',
    )
    write(root / "crates/alpha/src/fake.rs", "#![allow(clippy::unwrap_used)]\n" + "pub fn f() {}\n" * 50)
    write(root / "crates/alpha/tests/integration.rs", "#![allow(clippy::unwrap_used)]\n" + "#[test] fn x() {}\n" * 50)
    # Commented CREATE TABLE is ignored; quoted CREATE TABLE "a" is counted.
    write(root / "schema/library.sql", '-- CREATE TABLE commented (id INTEGER);\nCREATE TABLE "a" (id INTEGER);\n')
    write(root / "schema/server.sql", "CREATE TABLE s (id INTEGER);\n")
    write(root / "contract/contract.json", '{"methods": {"m.one": {}}}\n')
    write(root / "contract/contract.ts", "export type One = string;\n")
    write(root / "budgets.toml", base_budgets(max_shipped=6, max_exemptions=0))

    def expect(want: bool, what: str, *extra: str) -> None:
        check(
            (run_budgets(root, *extra).returncode == 0) == want,
            f"check-budgets.py{''.join(' ' + e for e in extra)} should {'pass' if want else 'fail'} {what}",
        )

    expect(True, "a clean crate with glob workspace, test cfg_attr, char literal, and quoted table")

    # Double-quote char literal must NOT mask a following #[allow].
    write(
        root / "crates/alpha/src/quote_allow.rs",
        'pub fn is_q(c: char) -> bool { c == \'"\' }\n#[allow(dead_code)]\npub fn hidden() {}\n',
    )
    expect(False, "when #[allow] follows a '\"' char literal")
    (root / "crates/alpha/src/quote_allow.rs").unlink()

    # Multiline raw string containing fake #[cfg(test)] mod tests { must NOT hide production lines after it.
    write(
        root / "crates/alpha/src/raw.rs",
        'pub const RAW: &str = r#"\n#[cfg(test)]\nmod tests {\n"#;\n'
        'pub fn after1() {}\npub fn after2() {}\npub fn after3() {}\n',
    )
    expect(False, "when a raw string fakes #[cfg(test)] mod tests { to hide production LOC")
    (root / "crates/alpha/src/raw.rs").unlink()

    # Non-test cfg_attr(..., allow(...)) is counted, including nested all(any(test, unix), ...).
    write(
        root / "crates/alpha/src/cfg_ex.rs",
        '#[cfg_attr(all(any(test, unix), debug_assertions), allow(dead_code))]\npub fn x() {}\n',
    )
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0))
    expect(False, "when cfg_attr(all(any(test, unix), ...), allow(...)) exceeds max_lint_exemptions")
    (root / "crates/alpha/src/cfg_ex.rs").unlink()

    # Double-quoted identifier containing `--` must NOT swallow a second same-line CREATE TABLE.
    write(root / "schema/library.sql", 'CREATE TABLE "a--b" (id INTEGER); CREATE TABLE b (id INTEGER);\n')
    expect(False, "when same-line quoted table containing -- hides a second CREATE TABLE")
    write(root / "schema/library.sql", '-- CREATE TABLE commented (id INTEGER);\nCREATE TABLE "a" (id INTEGER);\n')

    # Multi-lint #[allow(a, b)] counts as 2, not 1.
    write(root / "crates/alpha/src/multi.rs", "#[allow(dead_code, unused_variables)]\npub fn m() {}\n")
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=1))
    expect(False, "when #[allow(a, b)] counts as 2 exemptions against cap 1")
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=2))
    expect(True, "when #[allow(a, b)] matches cap 2")
    (root / "crates/alpha/src/multi.rs").unlink()

    # Cargo.toml [lints.clippy] = "allow" counts toward exemptions.
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0))
    write(root / "crates/alpha/Cargo.toml", '[package]\nname = "alpha"\nversion = "0.1.0"\n[lints.clippy]\nunwrap_used = "allow"\n')
    expect(False, "when Cargo.toml sets a lint to allow")
    write(root / "crates/alpha/Cargo.toml", '[package]\nname = "alpha"\nversion = "0.1.0"\n')

    # Locked per-crate max_loc fails when exceeded.
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0, extra_crate="max_loc = 3\n"))
    expect(False, "when a crate exceeds its locked max_loc")

    # Missing required contract.json fails closed.
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0))
    (root / "contract/contract.json").unlink()
    expect(False, "when contract.json is missing")
    write(root / "contract/contract.json", '{"methods": {"m.one": {}}}\n')

    # Replica virtual table budget enforced; missing required replica.sql fails closed.
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0, replica_required=True, max_replica_vtables=0))
    expect(False, "when replica_schema_required = true and replica.sql is missing")
    write(root / "schema/replica.sql", "CREATE TABLE r (id INTEGER);\nCREATE VIRTUAL TABLE f USING fts5(x);\n")
    expect(False, "when replica.sql exceeds max_replica_virtual_tables")
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0, replica_required=True, max_replica_vtables=1))
    expect(True, "when replica.sql is within table and virtual-table budgets")

    # The buildout cap is enforced by default, the cutover target with --cutover;
    # both deltas are reported either way. The crate ships 4 code lines.
    (root / "schema/replica.sql").unlink()
    write(root / "budgets.toml", base_budgets(max_shipped=4, cutover_max=3))
    expect(True, "at max_shipped_loc while above cutover_max_shipped_loc")
    expect(False, "above cutover_max_shipped_loc", "--cutover")
    write(root / "budgets.toml", base_budgets(max_shipped=3, cutover_max=3))
    expect(False, "above max_shipped_loc")
    write(root / "budgets.toml", base_budgets(max_shipped=10, cutover_max=4))
    expect(True, "at cutover_max_shipped_loc", "--cutover")
    summary = root / "summary.md"
    done = run_budgets(root, "--summary-out", str(summary))
    check(
        "4/10 (-6) against max_shipped_loc, 4/4 (+0) against cutover_max_shipped_loc" in done.stdout,
        f"stdout must report both shipped-code-line deltas, got:\n{done.stdout}",
    )
    md = summary.read_text(encoding="utf-8")
    check(
        "| Shipped code lines (buildout cap) | 4 | 10 (-6) |" in md
        and "| Shipped code lines (cutover target) | 4 | 4 (+0) |" in md,
        f"the Markdown summary must report both shipped-code-line deltas, got:\n{md}",
    )

    # Nested workspace members under apps/desktop are discovered once and never
    # double-counted inside apps/desktop's own LOC scan.
    write(
        root / "apps/desktop/Cargo.toml",
        '[package]\nname = "desktop"\nversion = "0.1.0"\n'
        '[workspace]\nmembers = [".", "crates/ui"]\n',
    )
    write(root / "apps/desktop/src/main.rs", "fn main() {}\n")
    write(
        root / "apps/desktop/crates/ui/Cargo.toml",
        '[package]\nname = "ui"\nversion = "0.1.0"\n',
    )
    write(
        root / "apps/desktop/crates/ui/src/lib.rs",
        "pub fn one() {}\npub fn two() {}\n",
    )
    discovered = gl.discover_crates(root, use_cargo=False)
    check(
        discovered == ["apps/desktop", "apps/desktop/crates/ui", "crates/alpha"],
        f"discover_crates must include nested desktop workspace members once, got {discovered}",
    )
    crate_dirs = {os.path.realpath(root / c) for c in discovered}
    desktop_loc = cb.measure_crate(root / "apps/desktop", exclude_dirs=crate_dirs).loc
    ui_loc = cb.measure_crate(root / "apps/desktop/crates/ui", exclude_dirs=crate_dirs).loc
    check(
        desktop_loc == 1 and ui_loc == 2,
        f"nested desktop crate must not be double-counted: desktop={desktop_loc}, ui={ui_loc}",
    )
    write(
        root / "budgets.toml",
        base_budgets(max_shipped=7, cutover_max=7)
        + '[crates."apps/desktop"]\nbaseline_loc = 1\nshipped = true\n'
        + '[crates."apps/desktop/crates/ui"]\nbaseline_loc = 0\nshipped = true\n',
    )
    expect(True, "when nested desktop workspace member is registered and counted once (4+1+2=7)")
    write(
        root / "budgets.toml",
        base_budgets(max_shipped=6, cutover_max=6)
        + '[crates."apps/desktop"]\nbaseline_loc = 1\nshipped = true\n'
        + '[crates."apps/desktop/crates/ui"]\nbaseline_loc = 0\nshipped = true\n',
    )
    expect(False, "when nested desktop workspace member pushes total shipped LOC over cap (7>6)")

    # A stray Cargo.toml inside a non-member subdirectory must NOT hide .rs
    # files or lint exemptions from the owning crate's budget scan.
    write(root / "crates/alpha/src/sub/Cargo.toml", '[package]\nname = "decoy"\n')
    write(
        root / "crates/alpha/src/sub/extra.rs",
        "#[allow(dead_code)]\npub fn hidden() {}\n",
    )
    alpha = cb.measure_crate(root / "crates/alpha", exclude_dirs=crate_dirs)
    check(
        alpha.loc == 6 and alpha.exemptions == 1,
        f"stray Cargo.toml must not hide code or exemptions: loc={alpha.loc}, ex={alpha.exemptions}",
    )
    write(
        root / "budgets.toml",
        base_budgets(max_shipped=8, cutover_max=8, max_exemptions=1)
        + '[crates."apps/desktop"]\nbaseline_loc = 1\nshipped = true\n'
        + '[crates."apps/desktop/crates/ui"]\nbaseline_loc = 0\nshipped = true\n',
    )
    expect(False, "when stray Cargo.toml subdirectory pushes total shipped LOC over cap (9>8)")
    write(
        root / "budgets.toml",
        base_budgets(max_shipped=9, cutover_max=9, max_exemptions=0)
        + '[crates."apps/desktop"]\nbaseline_loc = 1\nshipped = true\n'
        + '[crates."apps/desktop/crates/ui"]\nbaseline_loc = 0\nshipped = true\n',
    )
    expect(False, "when stray Cargo.toml subdirectory pushes lint exemptions over cap (1>0)")
    write(
        root / "budgets.toml",
        base_budgets(max_shipped=9, cutover_max=9, max_exemptions=1)
        + '[crates."apps/desktop"]\nbaseline_loc = 1\nshipped = true\n'
        + '[crates."apps/desktop/crates/ui"]\nbaseline_loc = 0\nshipped = true\n',
    )
    expect(True, "when stray Cargo.toml subdirectory is accounted for in LOC and exemptions")

    # Exercise the three caps independently through the CLI and CI summary.
    debt = "fn read(row: &rusqlite::Row) { row.get(0); lock.lock().unwrap_or_else(PoisonError::into_inner); }"
    write(root / "crates/alpha/src/lib.rs", f'''
{debt}
// {debt}
/* nested /* {debt} */ comment */
const EXAMPLE: &str = r##"{debt}"##;
#[cfg(test)] mod checks {{ {debt} }}
#[test] {debt}
#[tokio::test(start_paused = true)] {debt}
#[cfg(test)] mod fixtures;
''')
    for rel in ["src/fixtures.rs", "tests/external.rs"]:
        write(root / "crates/alpha" / rel, debt)
    for name in ["ritornel-store", "tool"]:
        write(root / f"crates/{name}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "1.0.0"\n')
        write(root / f"crates/{name}/src/lib.rs", debt)
    config = base_budgets(max_shipped=50, max_exemptions=5) + (
        '[crates."crates/ritornel-store"]\nshipped = true\n'
        '[crates."crates/tool"]\nshipped = false\n'
        '[crates."apps/desktop"]\nshipped = true\n'
        '[crates."apps/desktop/crates/ui"]\nshipped = true\n'
    )
    config = config.replace("max_positional_row_gets = 0", "max_positional_row_gets = 1")
    config = config.replace("max_poison_into_inner = 0", "max_poison_into_inner = 2")
    write(root / "budgets.toml", config)
    summary = root / "debt-summary.md"
    done = run_budgets(root, "--summary-out", str(summary))
    check(done.returncode == 0, f"debt exactly at each cap should pass: {done.stderr}")
    for metric, count in [
        ("max_unmigrated_clippy_crates", len(gl.LEGACY_UNMIGRATED_CRATES)),
        ("max_positional_row_gets", 1),
        ("max_poison_into_inner", 2),
    ]:
        check(f"{metric}: {count}/{count}" in done.stdout, f"stdout missing {metric} count/cap")
        check(f"| `{metric}` | {count} | {count} |" in summary.read_text(), f"summary missing {metric}")
        exact = f"{metric} = {count}"
        write(root / "budgets.toml", config.replace(exact, f"{metric} = {count - 1}"))
        over = run_budgets(root)
        check(over.returncode == 1 and f"{metric}: {count} exceeds cap {count - 1}" in over.stderr,
              f"{metric} must independently reject growth: {over.stderr}")
        if metric in {"max_positional_row_gets", "max_poison_into_inner"}:
            check("crates/alpha: positional_row_gets=1, poison_into_inner=1" in over.stderr,
                  f"{metric} must report the contributing crates: {over.stderr}")
        write(root / "budgets.toml", config.replace(exact, f"{metric} = {count + 1}"))
        expect(True, f"below {metric}")

sys.exit(1 if failed else 0)
