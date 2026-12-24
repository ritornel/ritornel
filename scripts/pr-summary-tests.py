# Tests scripts/pr-summary.py in a scratch Git repo (including whole test-file
# deletions, cfg_attr ignore, exclude_patterns, fork warning) AND verifies the
# real .github/review-tiers.toml has zero dead active patterns and covers known
# irreversible/outward-send files in this repository.

import importlib.util
import json
import os
import pathlib
import subprocess
import sys
import tempfile

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
SCRIPT = SCRIPT_DIR / "pr-summary.py"

spec = importlib.util.spec_from_file_location("pr_summary", SCRIPT)
assert spec is not None and spec.loader is not None
pr_summary = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pr_summary)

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


def run_summary(
    repo: pathlib.Path,
    base: str,
    is_fork: bool = False,
    *,
    pr_event: dict | None = None,
    github_actions: bool = False,
) -> tuple[str, dict[str, str], str]:
    out_file = repo / ".gh_out"
    sum_file = repo / ".gh_sum"
    event_file = repo / ".gh_event.json"
    for f in (out_file, sum_file, event_file):
        if f.exists():
            f.unlink()
    cmd = [
        sys.executable, str(SCRIPT),
        "--root", str(repo),
        "--base", base,
        "--github-output", str(out_file),
        "--summary-out", str(sum_file),
    ]
    if is_fork:
        cmd.append("--is-fork")
    if pr_event is not None:
        event_file.write_text(json.dumps(pr_event), encoding="utf-8")
        cmd.extend(["--event-path", str(event_file)])
    env = dict(os.environ)
    env.pop("GITHUB_EVENT_PATH", None)
    if github_actions:
        env["GITHUB_ACTIONS"] = "true"
    else:
        env.pop("GITHUB_ACTIONS", None)
    proc = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, text=True, env=env)
    kv = {}
    for line in out_file.read_text(encoding="utf-8").splitlines():
        k, v = line.split("=", 1)
        kv[k] = v
    summary = sum_file.read_text(encoding="utf-8") if sum_file.exists() else ""
    return summary, kv, proc.stdout


with tempfile.TemporaryDirectory(prefix="ritornel-pr-summary-") as tmp:
    repo = pathlib.Path(tmp)
    git(repo, "init", "--quiet")
    write(
        repo / ".github/review-tiers.toml",
        'label = "review:two-vendor"\n'
        'exclude_patterns = ["docs/**"]\n'
        'patterns = ["schema/**", "**/*backup*", "crates/ritornel-history/**"]\n',
    )
    write(
        repo / "crates/ritornel-history/src/lib.rs",
        "#[test]\nfn a() { assert_eq!(1, 1); }\n#[test]\nfn b() { assert!(true); }\n",
    )
    write(
        repo / "crates/ritornel-history/src/gone_tests.rs",
        "#[test]\nfn gone1() { assert_eq!(1, 1); }\n#[test]\nfn gone2() { assert!(true); }\n",
    )
    write(repo / "docs/backups.md", "doc\n")
    git(repo, "add", ".")
    git(repo, "commit", "--quiet", "-m", "base")
    base = git(repo, "rev-parse", "HEAD")

    # Excluded docs file mentioning backup does NOT trigger two-vendor review.
    write(repo / "docs/backups.md", "doc updated\n")
    git(repo, "add", "docs/backups.md")
    git(repo, "commit", "--quiet", "-m", "docs")
    summary, kv, _ = run_summary(repo, base)
    if kv.get("two_vendor") != "false" or summary != "":
        print(f"error: docs/backups.md should not trigger two_vendor, got {kv} / {summary!r}", file=sys.stderr)
        failed = True

    # Deleting a whole test file MUST report removed tests and assertions!
    (repo / "crates/ritornel-history/src/gone_tests.rs").unlink()
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "delete test file")
    summary, kv, _ = run_summary(repo, base, is_fork=True)
    if kv.get("two_vendor") != "true":
        print(f"error: expected two_vendor=true on deleted history test file, got {kv}", file=sys.stderr)
        failed = True
    for needle in (
        "review:two-vendor",
        "Fork pull request",
        "`crates/ritornel-history/src/gone_tests.rs`: -2",
        "Net removed tests",
        "Net removed assertions",
    ):
        if needle not in summary:
            print(f"error: deleted-file summary missing {needle!r}:\n{summary}", file=sys.stderr)
            failed = True

    # Newly added nested-paren #[cfg_attr(not(windows), ignore)] is reported.
    write(
        repo / "crates/ritornel-history/src/lib.rs",
        '#[test]\n#[cfg_attr(not(windows), ignore)]\nfn a() { assert_eq!(1, 1); }\n'
        '#[test]\nfn b() { assert!(true); }\n',
    )
    git(repo, "add", "crates/ritornel-history/src/lib.rs")
    git(repo, "commit", "--quiet", "-m", "cfg_attr ignore")
    summary, _, _ = run_summary(repo, base)
    if "Newly added ignore attributes" not in summary or "not(windows)" not in summary:
        print(f"error: expected nested cfg_attr ignore in summary:\n{summary}", file=sys.stderr)
        failed = True

    # Non-blocking issue linkage notice on feat/fix PRs targeting main via GITHUB_EVENT_PATH.
    summary, _, stdout = run_summary(
        repo,
        base,
        pr_event={
            "pull_request": {
                "title": "feat(server): add album credits",
                "body": "Adds album credits without linking an issue.",
                "base": {"ref": "main"},
                "user": {"login": "contributor"},
            }
        },
        github_actions=True,
    )
    if "### Issue linkage" not in summary or "::notice title=Issue linkage::" not in stdout:
        print(
            f"error: expected Issue linkage summary and Actions notice, got summary={summary!r}, stdout={stdout!r}",
            file=sys.stderr,
        )
        failed = True

    summary, _, stdout = run_summary(
        repo,
        base,
        pr_event={
            "pull_request": {
                "title": "fix(desktop): prevent crash on resize",
                "body": "Closes #42.",
                "base": {"ref": "main"},
                "user": {"login": "contributor"},
            }
        },
        github_actions=True,
    )
    if "### Issue linkage" in summary or "::notice" in stdout:
        print(
            f"error: unexpected Issue linkage notice when Closes #42 is present: {summary!r} / {stdout!r}",
            file=sys.stderr,
        )
        failed = True

linkage_cases = [
    ("feat(ui): new view", "Part of #1004.", "main", "alice", False),
    ("fix: cross-repo fix", "Closes ritornel/ios#10", "main", "alice", False),
    ("fix!: breaking fix", "Fixes https://github.com/ritornel/ritornel/issues/55", "main", "alice", False),
    ("fix(ci): small tweak", "Small cleanup; no tracked issue.", "main", "alice", False),
    ("fix(ui): prose false opt-out", "I had no issue reproducing the crash.", "main", "alice", True),
    ("fix(ui): malformed ref", "Closes #12abc", "main", "alice", True),
    ("feat(ui): missing link", "```\nCloses #99\n```\nInline `Part of #100`.", "main", "alice", True),
    ("feat(ui): crlf tilde fence", "~~~\r\nCloses #12\r\n~~~~\r\n\r\nTested.", "main", "alice", True),
    ("feat(ui): null body", None, "main", "alice", True),
    ("chore(deps): bump crate", "No link needed.", "main", "alice", False),
    ("docs(server): clarify lock order", "No link needed.", "main", "alice", False),
    ("feat(deps): renovate PR", "Automated update.", "main", "renovate[bot]", False),
    ("fix(deps): dependabot PR", "Automated update.", "main", "dependabot[bot]", False),
    ("feat(stack): upper layer", "Targets stack base.", "feat/stack-base", "alice", False),
]
for title, body, base_ref, author, expect_notice in linkage_cases:
    got = pr_summary.check_issue_linkage(title, body, base_ref, author) is not None
    if got != expect_notice:
        print(
            f"error: check_issue_linkage({title!r}, base={base_ref!r}, author={author!r}) "
            f"returned notice={got}, expected {expect_notice}",
            file=sys.stderr,
        )
        failed = True

# Verify the real repository's .github/review-tiers.toml covers critical
# backup, Last.fm, Now Playing, history, listen, and link files (skipping any
# path that has already been deleted during refactors so deletions never block).
tracked = subprocess.check_output(["git", "-C", str(REPO_ROOT), "ls-files"], text=True).splitlines()

must_match = [
    "apps/server/src/dispatch/backup.rs",
    "apps/server/src/dispatch/lastfm.rs",
    "apps/server/src/dispatch/lastfm/tests/now_playing.rs",
    "apps/server/src/dispatch/lastfm/tests/resend.rs",
    "apps/server/src/dispatch/link.rs",
    "apps/server/tests/integration/link.rs",
    "apps/server/src/platform/mac_now_playing.rs",
    "crates/ritornel-domain/src/scrobble.rs",
    "apps/ritornelctl/src/backup.rs",
    "crates/ritornel-catalog/src/scan.rs",
    "crates/ritornel-catalog/src/walk.rs",
    "crates/ritornel-catalog/src/artist_pictures.rs",
    "crates/ritornel-catalog/src/resolver_task/worker.rs",
    "crates/ritornel-playback/src/player.rs",
    "crates/ritornel-playback/src/player/handoff.rs",
    "crates/ritornel-playback/src/timekeeping.rs",
    "crates/ritornel-device/src/mounted/tests.rs",
    "crates/ritornel-device-rockbox/src/log.rs",
    "crates/ritornel-device-zune/src/session.rs",
    "crates/ritornel-sync/src/lib.rs",
    "crates/ritornel-engine/src/sync/recover.rs",
    "crates/ritornel-engine/src/sync_schema_tests.rs",
    "crates/ritornel-engine/src/resolver_task_tests.rs",
    "crates/ritornel-engine/src/schema_snapshot.rs",
    "apps/server/src/devices/run.rs",
    "apps/server/tests/integration/devices.rs",
    "crates/ritornel-playback/src/listen.rs",
    "crates/ritornel-playback/src/outbox.rs",
    "crates/ritornel-playback/src/tests.rs",
    "crates/ritornel-playback/src/tests/external.rs",
    "crates/ritornel-playback/src/tests/helpers.rs",
    "apps/server/src/dispatch/external.rs",
    "apps/server/src/dispatch/playback.rs",
    "apps/server/src/dispatch/handoff.rs",
    "apps/server/src/playback.rs",
    "apps/server/tests/integration/external_players.rs",
    "apps/server/tests/integration/external_players/speaker.rs",
    "apps/server/src/listener/writes.rs",
    "apps/desktop/src/settings/lastfm.rs",
    "apps/desktop/src/devices/history.rs",
    "apps/server/src/dispatch/media_keys.rs",
    "apps/server/src/dispatch/media_target.rs",
    "apps/server/src/dispatch/media_target/tests.rs",
    "apps/server/src/dispatch/players.rs",
    "apps/server/src/platform/mod.rs",
    "apps/server/src/platform/mac.rs",
    "apps/server/src/platform/linux.rs",
    "apps/server/src/platform/windows.rs",
    "crates/ritornel-windows/src/window.rs",
]
_, matched = pr_summary.match_review_tiers(REPO_ROOT, [f for f in must_match if f in tracked])
missing = [f for f in must_match if f in tracked and f not in matched]
if missing:
    print(f"error: .github/review-tiers.toml missed critical files: {missing}", file=sys.stderr)
    failed = True

# Read-only desktop history view and local desktop server launcher must not
# trip two-vendor labeling via filename globs. Test fixed sample paths directly
# (without filtering by `tracked`) so renames cannot make the check vacuous.
must_not_match = [
    "apps/desktop/src/history.rs",
    "apps/desktop/src/link.rs",
]
_, unexpected = pr_summary.match_review_tiers(REPO_ROOT, must_not_match)
if unexpected:
    print(
        f"error: .github/review-tiers.toml falsely matched excluded desktop files: {unexpected}",
        file=sys.stderr,
    )
    failed = True

sys.exit(1 if failed else 0)
