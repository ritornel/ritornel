# Tests scripts/check-budgets.py in a scratch repository, including adversarial
# lexical edge cases: multiline raw strings containing fake #[cfg(test)] blocks,
# '"' char literals, cfg_attr(..., allow(...)), multi-lint allow(a, b), Cargo.toml
# [lints] = "allow", quoted and commented CREATE TABLE, replica virtual tables,
# and fail-closed checks on missing schema/contract snapshots.

import pathlib
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "check-budgets.py"
failed = False


def run_budgets(root: pathlib.Path) -> bool:
    done = subprocess.run(
        [sys.executable, str(script), "--root", str(root), "--skip-cargo"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return done.returncode == 0


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def base_budgets(
    max_shipped: int = 20,
    max_exemptions: int = 0,
    extra_crate: str = "",
    replica_required: bool = False,
    max_replica_vtables: int = 0,
) -> str:
    return f"""[workspace]
max_shipped_loc = {max_shipped}
max_lint_exemptions = {max_exemptions}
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

    def expect(want: bool, what: str) -> None:
        global failed
        if run_budgets(root) != want:
            print(f"error: check-budgets.py should {'pass' if want else 'fail'} {what}", file=sys.stderr)
            failed = True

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
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0, extra_crate="max_loc = 4\n"))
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

sys.exit(1 if failed else 0)
