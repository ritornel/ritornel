# Generates a lean PR step summary and review-tier classification:
#   1. Test-delta check: reports files with net-removed tests/assertions and any
#      newly added `#[ignore]` attributes in Rust diffs.
#   2. Surface/budget summary: when touching contract/, schema/, budgets.toml,
#      or Rust source, appends the budget table from scripts/check-budgets.py.
#   3. Review-tier check: matches changed paths against .github/review-tiers.toml
#      and sets `two_vendor=true|false` and `review_tier_label` in GITHUB_OUTPUT.

import argparse
import os
import pathlib
import re
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent

TEST_ATTR_RE = re.compile(r"^\s*#\[(?:[A-Za-z0-9_]+::)*test\b")
ASSERT_RE = re.compile(r"\b(?:debug_)?assert(?:_eq|_ne|_matches)?!\s*\(")
IGNORE_ATTR_RE = re.compile(r"^\s*#\[ignore(?:\s*=|\s*\(|\s*\])")
SURFACE_PREFIXES = ("contract/", "schema/")
SURFACE_FILES = {"budgets.toml"}


def glob_to_regex(pattern: str) -> re.Pattern[str]:
    """Compile a POSIX glob supporting `*`, `?`, and `**` into a full-match regex."""
    i = 0
    n = len(pattern)
    parts: list[str] = ["^"]
    while i < n:
        if pattern[i : i + 3] == "**/":
            parts.append("(?:.*/)?")
            i += 3
        elif pattern[i : i + 2] == "**":
            parts.append(".*")
            i += 2
        elif pattern[i] == "*":
            parts.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            parts.append("[^/]")
            i += 1
        else:
            parts.append(re.escape(pattern[i]))
            i += 1
    parts.append(r"\Z")
    return re.compile("".join(parts))


def changed_paths(root: pathlib.Path, base: str) -> list[str]:
    raw = subprocess.check_output(
        ["git", "-C", str(root), "diff", "-z", "--name-only", "--no-renames", base, "HEAD"]
    )
    return [p.decode("utf-8", errors="surrogateescape") for p in raw.split(b"\0") if p]


def analyze_rust_test_deltas(root: pathlib.Path, base: str) -> tuple[list[tuple[str, int]], list[tuple[str, int]], list[tuple[str, str]]]:
    """Return (net_removed_tests, net_removed_asserts, added_ignores) from unified diff."""
    diff = subprocess.check_output(
        ["git", "-C", str(root), "diff", "-U0", "--no-renames", base, "HEAD", "--", "*.rs"],
        text=True,
        errors="replace",
    )
    current_file = ""
    test_delta: dict[str, int] = {}
    assert_delta: dict[str, int] = {}
    added_ignores: list[tuple[str, str]] = []

    for line in diff.splitlines():
        if line.startswith("+++ b/"):
            current_file = line[6:]
            continue
        if line.startswith("+++ /dev/null"):
            current_file = ""
            continue
        if line.startswith("--- ") or line.startswith("@@ ") or line.startswith("diff --git "):
            if line.startswith("--- a/"):
                # Track deleted files under their old path so removed tests still show up.
                current_file = line[6:]
            continue
        if not current_file:
            continue
        if line.startswith("+") and not line.startswith("+++"):
            content = line[1:]
            if TEST_ATTR_RE.match(content):
                test_delta[current_file] = test_delta.get(current_file, 0) + 1
            if ASSERT_RE.search(content):
                assert_delta[current_file] = assert_delta.get(current_file, 0) + len(ASSERT_RE.findall(content))
            if IGNORE_ATTR_RE.match(content):
                added_ignores.append((current_file, content.strip()))
        elif line.startswith("-") and not line.startswith("---"):
            content = line[1:]
            if TEST_ATTR_RE.match(content):
                test_delta[current_file] = test_delta.get(current_file, 0) - 1
            if ASSERT_RE.search(content):
                assert_delta[current_file] = assert_delta.get(current_file, 0) - len(ASSERT_RE.findall(content))

    removed_tests = sorted((f, -d) for f, d in test_delta.items() if d < 0)
    removed_asserts = sorted((f, -d) for f, d in assert_delta.items() if d < 0)
    return removed_tests, removed_asserts, added_ignores


def match_review_tiers(root: pathlib.Path, paths: list[str]) -> tuple[str, list[str]]:
    tiers_path = root / ".github" / "review-tiers.toml"
    if not tiers_path.exists():
        return "review:two-vendor", []
    cfg = tomllib.loads(tiers_path.read_text(encoding="utf-8"))
    label = str(cfg.get("label", "review:two-vendor"))
    compiled = [glob_to_regex(p) for p in cfg.get("patterns", [])]
    matched = [path for path in paths if any(rx.match(path) for rx in compiled)]
    return label, matched


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate lean PR step summary and review-tier output")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    parser.add_argument("--base", required=True, help="Base commit SHA to diff HEAD against")
    parser.add_argument("--skip-deps", action="store_true", help="Pass --skip-deps to check-budgets.py")
    parser.add_argument("--github-output", type=pathlib.Path, default=None)
    parser.add_argument("--summary-out", type=pathlib.Path, default=None)
    args = parser.parse_args()

    root = args.root.resolve()
    paths = changed_paths(root, args.base)
    label, matched_two_vendor = match_review_tiers(root, paths)
    removed_tests, removed_asserts, added_ignores = analyze_rust_test_deltas(root, args.base)

    sections: list[str] = []

    if matched_two_vendor:
        lines = [f"### Review tier: `{label}`\n", "Matched irreversible/outward-send paths:\n"]
        for p in matched_two_vendor[:20]:
            lines.append(f"- `{p}`")
        if len(matched_two_vendor) > 20:
            lines.append(f"- *…and {len(matched_two_vendor) - 20} more*")
        sections.append("\n".join(lines))

    if removed_tests or removed_asserts or added_ignores:
        lines = ["### Test-hygiene delta\n"]
        if removed_tests:
            lines.append("**Net removed tests:**")
            for f, count in removed_tests:
                lines.append(f"- `{f}`: -{count}")
        if removed_asserts:
            lines.append("\n**Net removed assertions:**")
            for f, count in removed_asserts:
                lines.append(f"- `{f}`: -{count}")
        if added_ignores:
            lines.append("\n**Newly added `#[ignore]` attributes:**")
            for f, text in added_ignores:
                lines.append(f"- `{f}`: `{text}`")
        sections.append("\n".join(lines))

    touches_surface = any(
        p in SURFACE_FILES or p.startswith(SURFACE_PREFIXES) or p.endswith(".rs")
        for p in paths
    )
    budgets_script = root / "scripts" / "check-budgets.py"
    if touches_surface and budgets_script.exists() and (root / "budgets.toml").exists():
        cmd = [sys.executable, str(budgets_script), "--root", str(root), "--markdown"]
        if args.skip_deps:
            cmd.append("--skip-deps")
        done = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if done.stdout.strip():
            sections.append(done.stdout.strip())

    summary_text = ("\n\n".join(sections) + "\n") if sections else ""

    gh_out = args.github_output or (pathlib.Path(os.environ["GITHUB_OUTPUT"]) if os.environ.get("GITHUB_OUTPUT") else None)
    if gh_out is not None:
        with gh_out.open("a", encoding="utf-8") as fh:
            fh.write(f"two_vendor={'true' if matched_two_vendor else 'false'}\n")
            fh.write(f"review_tier_label={label}\n")

    summary_out = args.summary_out or (
        pathlib.Path(os.environ["GITHUB_STEP_SUMMARY"]) if os.environ.get("GITHUB_STEP_SUMMARY") else None
    )
    if summary_out is not None:
        if summary_text:
            with summary_out.open("a", encoding="utf-8") as fh:
                fh.write(summary_text)
    elif summary_text:
        print(summary_text, end="")


if __name__ == "__main__":
    main()
