# Generates a lean PR step summary and review-tier classification:
#   1. Review-tier check: matches changed paths against .github/review-tiers.toml
#      and sets `two_vendor=true|false` and `review_tier_label` in GITHUB_OUTPUT.
#   2. Test-hygiene delta: reports files with net-removed tests/assertions
#      (including deleted test files) and newly added #[ignore] / cfg_attr ignore.
#   3. Surface diff note: reports changed contract/, schema/, or budgets.toml files.
#   4. Issue linkage notice: non-blocking reminder when a feat/fix PR targeting
#      main omits `Closes #N`, `Part of #N`, or an explicit no-tracked-issue note.

import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent

TEST_ATTR_RE = re.compile(r"^\s*#\[(?:[A-Za-z0-9_]+::)*test\b")
ASSERT_RE = re.compile(r"\b(?:debug_)?assert(?:_eq|_ne|_matches)?!\s*\(")
SURFACE_PREFIXES = ("contract/", "schema/")
SURFACE_FILES = {"budgets.toml", "clippy.template.toml"}
LINKAGE_TITLE_RE = re.compile(r"^(?:feat|fix)(?:\([^)]+\))?!?\s*:", re.IGNORECASE)
LINKAGE_BOT_AUTHORS = frozenset(
    {
        "dependabot",
        "dependabot[bot]",
        "app/dependabot",
        "renovate",
        "renovate[bot]",
        "app/renovate",
    }
)
FENCE_OPEN_RE = re.compile(r"^[ \t]{0,3}(`{3,}|~{3,})(.*)$")
INLINE_CODE_RE = re.compile(r"`[^`\n]+`")
ISSUE_LINK_RE = re.compile(
    r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|part\s+of)\b(?:\s*:)?\s+"
    r"(?:https?://github\.com/ritornel/[A-Za-z0-9_.-]+/issues/[1-9]\d*(?=[/?#\s.,;)\]]|$)"
    r"|(?<![A-Za-z0-9_.-])ritornel/[A-Za-z0-9_.-]+#[1-9]\d*(?![A-Za-z0-9_])"
    r"|(?<![A-Za-z0-9_./-])#[1-9]\d*(?![A-Za-z0-9_]))",
    re.IGNORECASE,
)
NO_TRACKED_ISSUE_RE = re.compile(
    r"\b(?:no\s+(?:tracked|linked)\s+issue|no\s+issue\s+tracked|untracked\s+(?:fix|change))\b",
    re.IGNORECASE,
)


def strip_markdown_code(text: str) -> str:
    """Remove CommonMark fenced code blocks (LF/CRLF) and inline code spans."""
    lines = text.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    kept: list[str] = []
    fence_char = ""
    fence_len = 0
    for line in lines:
        if not fence_char:
            match = FENCE_OPEN_RE.match(line)
            if match:
                marker = match.group(1)
                info = match.group(2)
                # Backtick fence info strings cannot contain backticks (CommonMark).
                if marker[0] == "`" and "`" in info:
                    kept.append(line)
                else:
                    fence_char = marker[0]
                    fence_len = len(marker)
            else:
                kept.append(line)
        else:
            stripped = line.lstrip(" \t")
            indent = len(line) - len(stripped)
            if (
                indent <= 3
                and stripped.startswith(fence_char * fence_len)
                and stripped.rstrip(" \t").strip(fence_char) == ""
            ):
                fence_char = ""
                fence_len = 0
    return INLINE_CODE_RE.sub("", "\n".join(kept))


def load_pr_metadata(event_path: pathlib.Path | None) -> tuple[str, str, str, str] | None:
    """Read (title, body, base_ref, author) from a GitHub Actions pull_request event payload."""
    if event_path is None or not event_path.is_file():
        return None
    try:
        payload = json.loads(event_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    pr = payload.get("pull_request")
    if not isinstance(pr, dict):
        return None
    title = str(pr.get("title") or "")
    body = str(pr.get("body") or "")
    base = pr.get("base")
    base_ref = str(base.get("ref") or "") if isinstance(base, dict) else ""
    user = pr.get("user")
    author = str(user.get("login") or "") if isinstance(user, dict) else ""
    return title, body, base_ref, author


def check_issue_linkage(
    title: str | None,
    body: str | None,
    base_ref: str | None,
    author: str | None,
) -> str | None:
    """Return a non-blocking notice when a feat/fix PR to main lacks issue linkage."""
    if (base_ref or "").strip() != "main":
        return None
    if (author or "").strip().lower() in LINKAGE_BOT_AUTHORS:
        return None
    if not LINKAGE_TITLE_RE.match((title or "").strip()):
        return None
    cleaned_body = strip_markdown_code(body or "")
    if ISSUE_LINK_RE.search(cleaned_body) or NO_TRACKED_ISSUE_RE.search(cleaned_body):
        return None
    return (
        "This `feat`/`fix` pull request targets `main` without an issue reference. "
        "Add `Closes #N` (or `Part of #N` for a stack layer or partial landing), "
        "or note explicitly that there is no tracked issue."
    )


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


def analyze_rust_test_deltas(
    root: pathlib.Path, base: str
) -> tuple[list[tuple[str, int]], list[tuple[str, int]], list[tuple[str, str]]]:
    """Return (net_removed_tests, net_removed_asserts, added_ignores) from unified diff."""
    diff = subprocess.check_output(
        ["git", "-c", "core.quotePath=false", "-C", str(root), "diff", "-U0", "--no-renames", base, "HEAD", "--", "*.rs"],
        text=True,
        errors="replace",
    )
    current_file = ""
    old_file = ""
    test_delta: dict[str, int] = {}
    assert_delta: dict[str, int] = {}
    added_ignores: list[tuple[str, str]] = []

    for line in diff.splitlines():
        if line.startswith("diff --git "):
            current_file = ""
            old_file = ""
            continue
        if line.startswith("--- a/"):
            old_file = line[6:]
            current_file = old_file
            continue
        if line.startswith("--- /dev/null"):
            old_file = ""
            continue
        if line.startswith("+++ b/"):
            current_file = line[6:]
            continue
        if line.startswith("+++ /dev/null"):
            # Deleted file: retain the `--- a/<path>` path so removed tests are attributed.
            current_file = old_file
            continue
        if line.startswith("@@ "):
            continue
        if not current_file:
            continue
        if line.startswith("+") and not line.startswith("+++"):
            content = line[1:]
            if TEST_ATTR_RE.match(content):
                test_delta[current_file] = test_delta.get(current_file, 0) + 1
            if ASSERT_RE.search(content):
                assert_delta[current_file] = assert_delta.get(current_file, 0) + len(ASSERT_RE.findall(content))
            if gl.is_ignore_attr(content):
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
        print(f"error: missing {tiers_path}", file=sys.stderr)
        sys.exit(1)
    cfg = tomllib.loads(tiers_path.read_text(encoding="utf-8"))
    label = str(cfg.get("label", "review:two-vendor"))
    excludes = [glob_to_regex(p) for p in cfg.get("exclude_patterns", [])]
    patterns = list(cfg.get("patterns", []))
    compiled = [glob_to_regex(p) for p in patterns]
    matched = [
        path
        for path in paths
        if not any(ex.match(path) for ex in excludes) and any(rx.match(path) for rx in compiled)
    ]
    return label, matched


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate lean PR step summary and review-tier output")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    parser.add_argument("--base", required=True, help="Base commit SHA to diff HEAD against")
    parser.add_argument("--is-fork", action="store_true", help="Note that auto-labeling is skipped on fork PRs")
    parser.add_argument("--github-output", type=pathlib.Path, default=None)
    parser.add_argument("--summary-out", type=pathlib.Path, default=None)
    parser.add_argument("--event-path", type=pathlib.Path, default=None)
    args = parser.parse_args()

    root = args.root.resolve()
    paths = changed_paths(root, args.base)
    label, matched_two_vendor = match_review_tiers(root, paths)
    removed_tests, removed_asserts, added_ignores = analyze_rust_test_deltas(root, args.base)
    surface_paths = sorted(
        p for p in paths if p in SURFACE_FILES or p.startswith(SURFACE_PREFIXES)
    )
    event_path = args.event_path or (
        pathlib.Path(os.environ["GITHUB_EVENT_PATH"]) if os.environ.get("GITHUB_EVENT_PATH") else None
    )
    pr_meta = load_pr_metadata(event_path)
    linkage_notice = check_issue_linkage(*pr_meta) if pr_meta is not None else None

    sections: list[str] = []

    if matched_two_vendor:
        lines = [f"### Review tier: `{label}`\n"]
        if args.is_fork:
            lines.append(
                f"> Fork pull request: GitHub tokens are read-only on forks, so apply `{label}` manually.\n"
            )
        lines.append("Matched irreversible/outward-send paths:\n")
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
            lines.append("\n**Newly added ignore attributes:**")
            for f, text in added_ignores:
                lines.append(f"- `{f}`: `{text}`")
        sections.append("\n".join(lines))

    if surface_paths:
        lines = ["### Surface / budget files changed\n"]
        for p in surface_paths:
            lines.append(f"- `{p}`")
        sections.append("\n".join(lines))

    if linkage_notice:
        sections.append(f"### Issue linkage\n\n> [!NOTE]\n> {linkage_notice}")
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(f"::notice title=Issue linkage::{linkage_notice}")

    summary_text = ("\n\n".join(sections) + "\n") if sections else ""

    gh_out = args.github_output or (
        pathlib.Path(os.environ["GITHUB_OUTPUT"]) if os.environ.get("GITHUB_OUTPUT") else None
    )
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
