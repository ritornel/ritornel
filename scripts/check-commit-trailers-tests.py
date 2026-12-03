# Tests scripts/check-commit-trailers.py against made-up commits in a scratch
# repository: human co-authors, body examples, folded trailers, known AI agents,
# and default trunk resolution across disjoint and ambiguous histories.

import os
import pathlib
import shutil
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "check-commit-trailers.py"
failed = False


def make_repo(scratch: pathlib.Path) -> None:
    (scratch / "scripts").mkdir(parents=True, exist_ok=True)
    shutil.copy(script, scratch / "scripts")


def git(scratch: pathlib.Path, *args: str) -> str:
    isolated = [
        "-c", "core.autocrlf=false",
        "-c", "commit.gpgsign=false",
        "-c", "tag.gpgsign=false",
        "-c", "user.name=Test User",
        "-c", "user.email=test@example.invalid",
    ]
    done = subprocess.run(
        ["git", "-C", str(scratch), *isolated, *args],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        encoding="utf-8",
    )
    return done.stdout.strip()


def run_check(scratch: pathlib.Path, base: str | None) -> bool:
    env = {k: v for k, v in os.environ.items() if k != "RITORNEL_TRAILERS_BASE"}
    if base is not None:
        env["RITORNEL_TRAILERS_BASE"] = base
    done = subprocess.run(
        [sys.executable, str(scratch / "scripts" / "check-commit-trailers.py")],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return done.returncode == 0


with tempfile.TemporaryDirectory(prefix="ritornel-check-trailers-") as tmp:
    scratch = pathlib.Path(tmp) / "cases"
    scratch.mkdir()
    make_repo(scratch)
    git(scratch, "init", "--quiet")
    git(scratch, "commit", "--quiet", "--allow-empty", "-m", "base")
    base = git(scratch, "rev-parse", "HEAD")

    def expect_msg(want: bool, message: str, what: str) -> None:
        global failed
        git(scratch, "reset", "--hard", "--quiet", base)
        git(scratch, "commit", "--quiet", "--allow-empty", "-m", message)
        if run_check(scratch, base) != want:
            print(
                f"error: check-commit-trailers.py should {'pass' if want else 'fail'} {what}, and did not",
                file=sys.stderr,
            )
            failed = True

    # Empty range passes.
    if not run_check(scratch, base):
        print("error: check-commit-trailers.py should pass an empty range", file=sys.stderr)
        failed = True

    # Allowed cases: human co-authors and non-trailer body mentions.
    expect_msg(True, "feat: plain commit", "a commit with no trailers")
    expect_msg(
        True,
        "feat: pair\n\nCo-Authored-By: Claude Martin <claude@example.org>",
        "a human named Claude at a non-AI domain",
    )
    expect_msg(
        True,
        "feat: pair\n\nCo-Authored-By: Claude Martin <claude@google.com>",
        "a human named Claude at another vendor domain",
    )
    expect_msg(
        True,
        "feat: pair\n\nCo-Authored-By: Devin Smith <devin@example.org>",
        "a human named Devin at a non-AI domain",
    )
    expect_msg(
        True,
        "feat: pair\n\nCo-Authored-By: Bob Jones <bob@google.com>",
        "a human engineer at Google",
    )
    expect_msg(
        True,
        "feat: pair\n\nCo-Authored-By: Paul Gauthier <paul@aider.chat>",
        "a human maintainer at aider.chat",
    )
    expect_msg(
        True,
        "feat: pair\n\nCo-Authored-By: Alice Smith <12345+alicesmith@users.noreply.github.com>",
        "a human with a GitHub noreply address",
    )
    expect_msg(
        True,
        "docs: trailer example\n\nExample:\n  Co-Authored-By: Claude <noreply@anthropic.com>",
        "an indented example not parsed as a Git trailer",
    )
    expect_msg(
        True,
        "docs: body mention\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n\nThis paragraph follows.",
        "a commit-body line outside the Git trailer block",
    )

    # Rejected cases: AI/agent trailers, including folded and mixed trailers.
    expect_msg(
        False,
        "feat: ai\n\nCo-Authored-By: Claude <noreply@anthropic.com>",
        "Claude noreply trailer",
    )
    expect_msg(
        False,
        "feat: folded\n\nCo-Authored-By: Claude\n  Opus 4.6 <noreply@anthropic.com>",
        "a folded Claude trailer",
    )
    expect_msg(
        False,
        "feat: devin\n\nCo-Authored-By: devin-ai-integration[bot] <158243242+devin-ai-integration[bot]@users.noreply.github.com>",
        "the Devin integration bot trailer",
    )
    expect_msg(
        False,
        "feat: aider\n\nCo-Authored-By: aider (unknown-model) <aider@aider.chat>",
        "Aider with an unknown model",
    )
    expect_msg(
        False,
        "feat: aider custom\n\nCo-Authored-By: aider (unknown-model) <custom@example.org>",
        "Aider with a custom email",
    )
    expect_msg(
        False,
        "feat: copilot\n\nCo-Authored-By: Copilot <198982749+Copilot@users.noreply.github.com>",
        "GitHub Copilot trailer",
    )
    expect_msg(
        False,
        "feat: cursor\n\nCo-Authored-By: Cursor <cursoragent@cursor.com>",
        "Cursor agent trailer",
    )
    expect_msg(
        False,
        "feat: gemini\n\nCo-Authored-By: Gemini <noreply@google.com>",
        "Gemini noreply trailer",
    )
    expect_msg(
        False,
        "feat: codex\n\nCo-Authored-By: OpenAI Codex <noreply@openai.com>",
        "OpenAI Codex trailer",
    )
    expect_msg(
        False,
        "feat: grok\n\nCo-Authored-By: Grok <noreply@x.ai>",
        "Grok noreply trailer",
    )
    expect_msg(
        False,
        "feat: mixed\n\nCo-Authored-By: Claude Martin <claude@example.org>\nCo-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>",
        "a commit with both a human and an AI trailer",
    )

    # Empty explicit base fails closed; unknown base fails closed.
    if run_check(scratch, ""):
        print("error: check-commit-trailers.py should fail on an empty RITORNEL_TRAILERS_BASE", file=sys.stderr)
        failed = True
    if run_check(scratch, "nowhere"):
        print("error: check-commit-trailers.py should fail on an unknown base", file=sys.stderr)
        failed = True

    # Default trunk resolution: disjoint origin/main and origin/v0.2.
    disjoint = pathlib.Path(tmp) / "disjoint"
    disjoint.mkdir()
    make_repo(disjoint)
    git(disjoint, "init", "--quiet", "-b", "main")
    git(disjoint, "commit", "--quiet", "--allow-empty", "-m", "main root")
    git(disjoint, "update-ref", "refs/remotes/origin/main", "HEAD")
    git(disjoint, "checkout", "--quiet", "--orphan", "v0.2")
    git(disjoint, "commit", "--quiet", "--allow-empty", "-m", "v0.2 root")
    git(disjoint, "update-ref", "refs/remotes/origin/v0.2", "HEAD")
    git(disjoint, "commit", "--quiet", "--allow-empty", "-m", "feat: clean v0.2 commit")
    if not run_check(disjoint, None):
        print("error: check-commit-trailers.py should resolve origin/v0.2 on disjoint history", file=sys.stderr)
        failed = True
    git(disjoint, "commit", "--quiet", "--allow-empty", "-m", "feat: ai\n\nCo-Authored-By: Claude <noreply@anthropic.com>")
    if run_check(disjoint, None):
        print("error: check-commit-trailers.py should reject AI trailer using default origin/v0.2 base", file=sys.stderr)
        failed = True

    # Incomparable merge-bases fail loudly instead of silently picking main.
    ambig = pathlib.Path(tmp) / "ambig"
    ambig.mkdir()
    make_repo(ambig)
    git(ambig, "init", "--quiet", "-b", "main")
    git(ambig, "commit", "--quiet", "--allow-empty", "-m", "root")
    git(ambig, "checkout", "--quiet", "-b", "v0.2")
    git(ambig, "commit", "--quiet", "--allow-empty", "-m", "v0.2 side")
    git(ambig, "update-ref", "refs/remotes/origin/v0.2", "HEAD")
    git(ambig, "checkout", "--quiet", "main")
    git(ambig, "commit", "--quiet", "--allow-empty", "-m", "main side")
    git(ambig, "update-ref", "refs/remotes/origin/main", "HEAD")
    git(ambig, "checkout", "--quiet", "-b", "merged")
    git(ambig, "merge", "--quiet", "--no-ff", "v0.2", "-m", "merge both")
    if run_check(ambig, None):
        print("error: check-commit-trailers.py should fail on incomparable trunk merge-bases", file=sys.stderr)
        failed = True

sys.exit(1 if failed else 0)
