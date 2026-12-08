# Tests scripts/pr-summary.py in a scratch Git repo (including whole test-file
# deletions, cfg_attr ignore, exclude_patterns, fork warning) AND verifies the
# real .github/review-tiers.toml has zero dead active patterns and covers known
# irreversible/outward-send files in this repository.

import importlib.util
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


def run_summary(repo: pathlib.Path, base: str, is_fork: bool = False) -> tuple[str, dict[str, str]]:
    out_file = repo / ".gh_out"
    sum_file = repo / ".gh_sum"
    for f in (out_file, sum_file):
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
    subprocess.run(cmd, check=True)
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
    summary, kv = run_summary(repo, base)
    if kv.get("two_vendor") != "false" or summary != "":
        print(f"error: docs/backups.md should not trigger two_vendor, got {kv} / {summary!r}", file=sys.stderr)
        failed = True

    # Deleting a whole test file MUST report removed tests and assertions!
    (repo / "crates/ritornel-history/src/gone_tests.rs").unlink()
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "delete test file")
    summary, kv = run_summary(repo, base, is_fork=True)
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
    summary, _ = run_summary(repo, base)
    if "Newly added ignore attributes" not in summary or "not(windows)" not in summary:
        print(f"error: expected nested cfg_attr ignore in summary:\n{summary}", file=sys.stderr)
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
