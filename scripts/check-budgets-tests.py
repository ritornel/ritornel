# Tests scripts/check-budgets.py in a scratch repository: unlisted crates,
# shipped LOC ceiling, locked per-crate max_loc, lint exemption caps,
# test-exclusion rules (multi-line attributes, fake.rs, tests/), and schema/RPC caps.

import pathlib
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "check-budgets.py"
failed = False


def run_budgets(root: pathlib.Path) -> bool:
    done = subprocess.run(
        [sys.executable, str(script), "--root", str(root), "--skip-deps"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return done.returncode == 0


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def base_budgets(max_shipped: int = 10, max_exemptions: int = 0, extra_crate: str = "") -> str:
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
max_replica_tables = 1

[contract]
max_rpcs = 1
max_wire_types = 1

[binaries]
max_player_server_mib = 20
max_ritornelctl_mib = 10

[crates."crates/alpha"]
baseline_loc = 4
shipped = true
{extra_crate}
"""


with tempfile.TemporaryDirectory(prefix="ritornel-check-budgets-") as tmp:
    root = pathlib.Path(tmp)
    write(root / "Cargo.toml", '[workspace]\nmembers = ["crates/alpha"]\n')
    write(root / "crates/alpha/Cargo.toml", '[package]\nname = "alpha"\nversion = "0.1.0"\n')
    write(
        root / "crates/alpha/src/lib.rs",
        'pub fn hi() -> i32 {\n'
        '    // #[allow(dead_code)] in a comment is ignored\n'
        '    42\n'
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
        '        assert_eq!(super::hi(), 42);\n'
        '    }\n'
        '}\n',
    )
    # Test files and fake.rs must not count toward LOC or exemptions.
    write(
        root / "crates/alpha/src/fake.rs",
        "#![allow(clippy::unwrap_used)]\n" + "pub fn f() {}\n" * 50,
    )
    write(
        root / "crates/alpha/tests/integration.rs",
        "#![allow(clippy::unwrap_used)]\n" + "#[test] fn x() {}\n" * 50,
    )
    write(root / "schema/library.sql", "CREATE TABLE a (id INTEGER);\n")
    write(root / "schema/server.sql", "CREATE TABLE s (id INTEGER);\n")
    write(root / "contract/contract.json", '{"methods": {"m.one": {}}}\n')
    write(root / "contract/contract.ts", "export type One = string;\n")
    write(root / "budgets.toml", base_budgets(max_shipped=5, max_exemptions=0))

    def expect(want: bool, what: str) -> None:
        global failed
        if run_budgets(root) != want:
            print(f"error: check-budgets.py should {'pass' if want else 'fail'} {what}", file=sys.stderr)
            failed = True

    expect(True, "a clean crate with test modules, comments, and fake.rs excluded")

    # Exceeding max_shipped_loc fails.
    write(root / "budgets.toml", base_budgets(max_shipped=4, max_exemptions=0))
    expect(False, "when shipped non-test LOC exceeds max_shipped_loc")

    # Exceeding locked per-crate max_loc fails.
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0, extra_crate="max_loc = 4\n"))
    expect(False, "when a crate exceeds its locked max_loc")

    # Unlisted crate fails.
    write(root / "budgets.toml", base_budgets(max_shipped=20, max_exemptions=0))
    write(root / "Cargo.toml", '[workspace]\nmembers = ["crates/alpha", "crates/beta"]\n')
    write(root / "crates/beta/Cargo.toml", '[package]\nname = "beta"\nversion = "0.1.0"\n')
    write(root / "crates/beta/src/lib.rs", "pub fn b() {}\n")
    expect(False, "when a workspace crate is missing from budgets.toml")

    # Restore single member; adding a non-test #[allow] fails max_lint_exemptions = 0.
    write(root / "Cargo.toml", '[workspace]\nmembers = ["crates/alpha"]\n')
    write(root / "crates/alpha/src/extra.rs", "#[allow(dead_code)]\npub fn unused() {}\n")
    expect(False, "when non-test lint exemptions exceed max_lint_exemptions")
    (root / "crates/alpha/src/extra.rs").unlink()

    # Exceeding table count fails.
    write(root / "schema/library.sql", "CREATE TABLE a (id INTEGER);\nCREATE TABLE b (id INTEGER);\n")
    expect(False, "when library.sql exceeds max_library_tables")
    write(root / "schema/library.sql", "CREATE TABLE a (id INTEGER);\n")

    # Exceeding RPC count fails.
    write(root / "contract/contract.json", '{"methods": {"m.one": {}, "m.two": {}}}\n')
    expect(False, "when contract.json exceeds max_rpcs")

sys.exit(1 if failed else 0)
