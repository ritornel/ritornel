# Tests the `ARCHITECTURE.md` Invariants and checks table rules in
# scripts/check-docs.py, in a scratch repository: a well-formed table citing a
# script, a `mise` task, and live Rust tests passes; a missing separator row, a
# data row without its leading `|`, a blank line splitting the table, a row with
# the wrong number of cells, a missing script, task or test, a test commented
# out with `//` or `/* ... */`, and a test ignored with `#[ignore]`,
# `#[cfg_attr(..., ignore)]` or either with a space after `#[` each fail.

import pathlib
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "check-docs.py"
failed = False

HEADER = "| Invariant | Enforced by | Notes |\n|---|---|---|\n"
GOOD_ROWS = (
    "| Script check | `scripts/check-thing.py` | A script. |\n"
    "| Task check | `mise run thing` | A task. |\n"
    "| Test check | `crates/thing/src/lib.rs::live_test`, `crates/thing/src/lib.rs::async_test` | Tests. |\n"
    "| Review only | Prose / manual review | No check. |\n"
)

RUST = """\
#[cfg(test)]
mod tests {
    #[test]
    fn live_test() {}

    /// Runs on the async runtime.
    #[tokio::test(flavor = "current_thread")]
    async fn async_test() {}

    // #[test]
    // fn line_commented_test() {}

    /*
    #[test]
    fn block_commented_test() {}
    */

    #[test]
    #[ignore = "slow"]
    fn ignored_test() {}

    #[cfg_attr(all(test), ignore)]
    #[test]
    fn cfg_attr_ignored_test() {}

    #[test]
    #[ ignore]
    fn spaced_ignored_test() {}

    #[ cfg_attr(all(test), ignore)]
    #[test]
    fn spaced_cfg_attr_ignored_test() {}

    const NOT_A_TEST: &str = "#[test] fn string_test() {}";
}
"""


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def run_check(root: pathlib.Path, table: str) -> subprocess.CompletedProcess[str]:
    write(root / "ARCHITECTURE.md", f"# Architecture\n\n## Invariants and checks\n\n{table}\n## Vocabulary\n")
    return subprocess.run(
        [sys.executable, str(script), "--root", str(root)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        encoding="utf-8",
    )


def expect(root: pathlib.Path, table: str, ok: bool, what: str, needle: str = "") -> None:
    global failed
    done = run_check(root, table)
    if (done.returncode == 0) != ok:
        print(f"error: {what}: exit {done.returncode}, want {'0' if ok else 'non-zero'}", file=sys.stderr)
        print(done.stdout + done.stderr, file=sys.stderr)
        failed = True
    elif needle and needle not in done.stderr:
        print(f"error: {what}: output lacks {needle!r}:\n{done.stderr}", file=sys.stderr)
        failed = True


def test_row(name: str) -> str:
    return f"| Test check | `crates/thing/src/lib.rs::{name}` | A test. |\n"


with tempfile.TemporaryDirectory(prefix="ritornel-check-docs-") as tmp:
    root = pathlib.Path(tmp)
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    write(root / "mise.toml", '[tasks.thing]\nrun = "true"\n')
    write(root / "scripts" / "check-thing.py", "")
    write(root / "crates" / "thing" / "src" / "lib.rs", RUST)

    # Well-formed tables pass, with or without trailing pipes and with aligned separators.
    expect(root, HEADER + GOOD_ROWS, True, "well-formed table")
    expect(
        root,
        "Invariant | Enforced by | Notes\n:---|:---:|---:\n"
        "| Script check | `scripts/check-thing.py` | A script.\n",
        False,
        "header without leading pipe",
    )
    expect(
        root,
        "| Invariant | Enforced by | Notes\n| :--- | :---: | ---: |\n| Script check | `scripts/check-thing.py` | A script.\n",
        True,
        "aligned separator and rows without trailing pipes",
    )

    # Table structure fails closed.
    expect(root, "| Invariant | Enforced by | Notes |\n" + GOOD_ROWS, False, "missing separator row", "separator row")
    expect(
        root,
        "| Invariant | Enforced by | Notes |\n|---|---|\n" + GOOD_ROWS,
        False,
        "separator row with too few cells",
        "separator row",
    )
    expect(
        root,
        "| Invariant | Enforced by | Notes |\n| -- | x | -- |\n" + GOOD_ROWS,
        False,
        "malformed separator row",
        "separator row",
    )
    expect(
        root,
        HEADER + GOOD_ROWS + "Missing check | `scripts/missing.py` | Should be checked. |\n",
        False,
        "data row omitting its leading pipe",
        "must start with '|'",
    )
    expect(
        root,
        HEADER + GOOD_ROWS + "\n| Missing check | `scripts/missing.py` | Split off. |\n",
        False,
        "blank line splitting the table",
        "blank line inside",
    )
    expect(
        root,
        HEADER + GOOD_ROWS + "\nMissing check | `scripts/missing.py` | Split off. |\n",
        False,
        "row without a leading pipe after a blank line",
        "blank line inside",
    )
    expect(root, HEADER + "| Too few | `scripts/check-thing.py` |\n", False, "row with too few cells", "cells")
    expect(root, "", False, "section without a table", "has no table")
    expect(root, HEADER, False, "table without data rows", "no data rows")

    # Citations must resolve.
    expect(root, HEADER + "| Missing | `scripts/missing.py` | x |\n", False, "missing script", "missing check file")
    expect(root, HEADER + "| Missing | `mise run missing` | x |\n", False, "missing mise task", "missing mise task")
    expect(root, HEADER + "| Missing | No citation | x |\n", False, "cell with no citation", "must cite")
    expect(root, HEADER + test_row("no_such_test"), False, "missing Rust test", "missing Rust test")
    expect(root, HEADER + test_row("line_commented_test"), False, "line-commented test", "missing Rust test")
    expect(root, HEADER + test_row("block_commented_test"), False, "block-commented test", "missing Rust test")
    expect(root, HEADER + test_row("string_test"), False, "test inside a string literal", "missing Rust test")
    expect(root, HEADER + test_row("ignored_test"), False, "#[ignore] test", "is ignored")
    expect(root, HEADER + test_row("cfg_attr_ignored_test"), False, "#[cfg_attr(all(test), ignore)] test", "is ignored")
    expect(root, HEADER + test_row("spaced_ignored_test"), False, "#[ ignore] test", "is ignored")
    expect(
        root, HEADER + test_row("spaced_cfg_attr_ignored_test"), False, "#[ cfg_attr(..., ignore)] test", "is ignored"
    )

if failed:
    sys.exit(1)
print("check-docs tests: ok.")
