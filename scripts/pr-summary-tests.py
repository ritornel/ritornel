# Tests scripts/pr-summary.py in a scratch Git repo: review-tier glob matching,
# net removed tests/assertions, added #[ignore] detection, and clean non-matches.

import pathlib
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "pr-summary.py"
failed = False


def git(repo: pathlib.Path, *args: str) -> str:
    isolated = [
        "-c", "core.autocrlf=false",
        "-c", "commit.gpgsign=false",
        "-c", "user.name=Test",
        "-c", "user.email=test@example.invalid",
    ]
    return subprocess.check_output(["git", "-C", str(repo), *isolated, *args], text=True).strip()


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def run_summary(repo: pathlib.Path, base: str) -> tuple[str, dict[str, str]]:
    out_file = repo / ".gh_out"
    sum_file = repo / ".gh_sum"
    for f in (out_file, sum_file):
        if f.exists():
            f.unlink()
    subprocess.run(
        [
            sys.executable, str(script),
            "--root", str(repo),
            "--base", base,
            "--skip-deps",
            "--github-output", str(out_file),
            "--summary-out", str(sum_file),
        ],
        check=True,
    )
    kv = {}
    for line in out_file.read_text(encoding="utf-8").splitlines():
        k, v = line.split("=", 1)
        kv[k] = v
    summary = sum_file.read_text(encoding="utf-8") if sum_file.exists() else ""
    return summary, kv


with tempfile.TemporaryDirectory(prefix="ritornel-pr-summary-") as tmp:
    repo = pathlib.Path(tmp)
    git(repo, "init", "--quiet")
    write(
        repo / ".github/review-tiers.toml",
        'label = "review:two-vendor"\npatterns = ["schema/**", "crates/ritornel-history/**"]\n',
    )
    write(
        repo / "crates/ritornel-history/src/lib.rs",
        "#[test]\nfn a() { assert_eq!(1, 1); }\n#[test]\nfn b() { assert!(true); }\n",
    )
    write(repo / "README.md", "hi\n")
    git(repo, "add", ".")
    git(repo, "commit", "--quiet", "-m", "base")
    base = git(repo, "rev-parse", "HEAD")

    # Docs-only change: two_vendor=false, empty summary.
    write(repo / "README.md", "hi again\n")
    git(repo, "add", "README.md")
    git(repo, "commit", "--quiet", "-m", "docs")
    summary, kv = run_summary(repo, base)
    if kv.get("two_vendor") != "false" or summary != "":
        print(f"error: expected two_vendor=false and empty summary for docs edit, got {kv} / {summary!r}", file=sys.stderr)
        failed = True

    # Removing a test, removing an assertion, adding #[ignore], and touching history triggers all sections.
    write(
        repo / "crates/ritornel-history/src/lib.rs",
        "#[test]\n#[ignore = \"later\"]\nfn a() {}\n",
    )
    git(repo, "add", "crates/ritornel-history/src/lib.rs")
    git(repo, "commit", "--quiet", "-m", "weaken test")
    summary, kv = run_summary(repo, base)
    if kv.get("two_vendor") != "true":
        print(f"error: expected two_vendor=true for history edit, got {kv}", file=sys.stderr)
        failed = True
    for needle in ("review:two-vendor", "Net removed tests", "Net removed assertions", "Newly added `#[ignore]`"):
        if needle not in summary:
            print(f"error: summary missing {needle!r}:\n{summary}", file=sys.stderr)
            failed = True

sys.exit(1 if failed else 0)
