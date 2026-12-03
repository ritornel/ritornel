# Checks that commits since the trunk base branch do not carry AI/agent
# Co-Authored-By trailers (human co-authors remain allowed; see CONTRIBUTING.md).
#
# Uses Git's own trailer parser (`%(trailers:key=Co-Authored-By,unfold,only)`)
# so examples quoted in a commit body are ignored and folded trailers are checked.
# $RITORNEL_TRAILERS_BASE names an explicit base commit; otherwise the trunk
# merge-base against origin/main or origin/v0.2 is used.

import os
import pathlib
import re
import subprocess
import sys

os.chdir(pathlib.Path(__file__).resolve().parent.parent)

TRUNKS = ("origin/main", "origin/v0.2")

AI_VENDOR_DOMAINS = {
    "anthropic.com",
    "openai.com",
    "google.com",
    "x.ai",
    "cursor.com",
    "aider.chat",
    "cognition.ai",
    "devin.ai",
    "deepseek.com",
    "moonshot.cn",
    "zhipuai.cn",
    "mistral.ai",
    "opencode.ai",
    "factory.ai",
    "sourcegraph.com",
    "codeium.com",
    "windsurf.ai",
    "cline.bot",
    "ampcode.com",
}

AI_MAILBOX_DOMAINS = AI_VENDOR_DOMAINS | {
    "github.com",
    "jetbrains.com",
    "amazon.com",
}

AI_LOCAL_PARTS = {
    "claude",
    "claude-code",
    "codex",
    "openai-codex",
    "gemini",
    "gemini-code-assist",
    "antigravity",
    "grok",
    "copilot",
    "cursor",
    "cursoragent",
    "aider",
    "devin",
    "devin-ai",
    "devin-ai-integration",
    "opencode",
    "windsurf",
    "codeium",
    "cline",
    "junie",
    "kiro",
    "amp",
    "ampcode",
    "droid",
    "factory-droid",
    "sweep",
    "sweep-ai",
    "bot",
    "agent",
}

GITHUB_AI_LOGINS = {
    "copilot",
    "claude",
    "claude-code",
    "codex",
    "openai-codex",
    "cursoragent",
    "aider",
    "devin-ai-integration",
    "gemini-code-assist",
    "factory-droid",
    "ampcode",
    "sweep-ai",
}

AI_NAME_RE = re.compile(
    r"\[bot\]"
    r"|^aider\s*\("
    r"|\b(?:"
    r"claude\s+(?:code|opus|sonnet|haiku|fable|[0-9])"
    r"|openai\s+codex"
    r"|github\s+copilot"
    r"|gpt-[0-9]"
    r"|glm-[0-9]"
    r"|gemini\s+[0-9]"
    r"|gemini-code-assist"
    r"|cursor\s+agent"
    r"|devin-ai(?:-integration)?"
    r"|antigravity"
    r"|opencode"
    r")\b",
    re.IGNORECASE,
)


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def git(*args: str) -> str | None:
    """Git's output, or None if it fails."""
    done = subprocess.run(
        ["git", *args], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, encoding="utf-8"
    )
    return done.stdout if done.returncode == 0 else None


def resolve_trunk_base() -> str:
    """Find the trunk merge-base against origin/main or origin/v0.2."""
    candidates: list[tuple[str, str]] = []
    for ref in TRUNKS:
        mb = (git("merge-base", "HEAD", ref) or "").strip()
        if mb:
            candidates.append((ref, mb))

    if not candidates:
        fail(
            "cannot find where this leaves origin/main or origin/v0.2: "
            "fetch them, or set RITORNEL_TRAILERS_BASE"
        )
    if len(candidates) == 1:
        return candidates[0][1]

    (_, mb_a), (_, mb_b) = candidates[0], candidates[1]
    if mb_a == mb_b:
        return mb_a
    if git("merge-base", "--is-ancestor", mb_a, mb_b) is not None:
        return mb_b
    if git("merge-base", "--is-ancestor", mb_b, mb_a) is not None:
        return mb_a
    fail(
        f"ambiguous trunk base: HEAD has incomparable merge-bases with "
        f"{candidates[0][0]} ({mb_a[:12]}) and {candidates[1][0]} ({mb_b[:12]}); "
        f"set RITORNEL_TRAILERS_BASE"
    )


def domain_matches(domain: str, allowed: set[str]) -> bool:
    return domain in allowed or any(domain.endswith("." + d) for d in allowed)


def is_ai_email(email: str) -> bool:
    if "@" not in email:
        return False
    local, domain = email.rsplit("@", 1)
    if not local or not domain:
        return False

    if domain == "users.noreply.github.com":
        login = re.sub(r"^\d+\+", "", local)
        return login.endswith("[bot]") or login in GITHUB_AI_LOGINS

    if local == "noreply" and domain_matches(domain, AI_VENDOR_DOMAINS):
        return True
    if domain.startswith("noreply.") and domain_matches(domain[len("noreply.") :], AI_VENDOR_DOMAINS):
        return True

    if domain_matches(domain, AI_MAILBOX_DOMAINS):
        if (
            local in AI_LOCAL_PARTS
            or local.endswith("[bot]")
            or local.endswith("-bot")
            or local.endswith("-agent")
        ):
            return True

    return False


def is_ai_coauthor(value: str) -> bool:
    m = re.search(r"<([^<>]+)>", value)
    if m:
        email = m.group(1).strip().lower()
        name = (value[: m.start()] + " " + value[m.end() :]).strip()
    else:
        email = ""
        name = value.strip()

    if email and is_ai_email(email):
        return True
    if name and AI_NAME_RE.search(name):
        return True
    return False


def main() -> None:
    if "RITORNEL_TRAILERS_BASE" in os.environ:
        base = os.environ["RITORNEL_TRAILERS_BASE"].strip()
        if not base:
            fail("RITORNEL_TRAILERS_BASE is set but empty")
    else:
        base = resolve_trunk_base()

    if git("rev-parse", "--verify", f"{base}^{{commit}}") is None:
        fail(f"cannot resolve base commit {base!r}")

    raw = git("log", "--format=%H%x1f%(trailers:key=Co-Authored-By,unfold,only)%x1e", f"{base}..HEAD")
    if raw is None:
        fail(f"git log failed for {base}..HEAD")

    bad: list[tuple[str, str]] = []
    for entry in raw.split("\x1e"):
        entry = entry.strip("\n")
        if not entry:
            continue
        sha, trailers = entry.split("\x1f", 1)
        for line in trailers.splitlines():
            stripped = line.strip()
            if not stripped or ":" not in stripped:
                continue
            _, value = stripped.split(":", 1)
            if is_ai_coauthor(value.strip()):
                bad.append((sha[:12], stripped))

    if bad:
        print(
            "error: AI/agent Co-Authored-By trailers are forbidden on commits (see CONTRIBUTING.md):",
            file=sys.stderr,
        )
        for sha, line in bad:
            print(f"  {sha}: {line}", file=sys.stderr)
        sys.exit(1)

    print(f"Commit trailers: ok ({base[:12]}..HEAD).")


if __name__ == "__main__":
    main()
