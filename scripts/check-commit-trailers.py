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

AI_MAILBOXES: dict[str, set[str]] = {
    "anthropic.com": {"claude", "claude-code", "noreply"},
    "openai.com": {"codex", "openai-codex", "chatgpt", "noreply"},
    "google.com": {"gemini", "gemini-code-assist", "antigravity", "noreply"},
    "github.com": {"copilot"},
    "x.ai": {"grok", "noreply"},
    "cursor.com": {"cursor", "cursoragent", "noreply"},
    "aider.chat": {"aider", "noreply"},
    "cognition.ai": {"devin", "devin-ai", "devin-ai-integration", "noreply"},
    "devin.ai": {"devin", "devin-ai", "devin-ai-integration", "noreply"},
    "deepseek.com": {"deepseek", "noreply"},
    "moonshot.cn": {"kimi", "noreply"},
    "zhipuai.cn": {"glm", "noreply"},
    "mistral.ai": {"mistral", "noreply"},
    "opencode.ai": {"opencode", "noreply"},
    "factory.ai": {"droid", "factory-droid", "noreply"},
    "sourcegraph.com": {"amp", "cody", "noreply"},
    "codeium.com": {"codeium", "windsurf", "noreply"},
    "windsurf.ai": {"windsurf", "codeium", "noreply"},
    "cline.bot": {"cline", "noreply"},
    "ampcode.com": {"amp", "ampcode", "noreply"},
    "jetbrains.com": {"junie"},
    "amazon.com": {"kiro"},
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


def match_vendor_mailboxes(domain: str) -> set[str] | None:
    for vendor_domain, mailboxes in AI_MAILBOXES.items():
        if domain == vendor_domain or domain.endswith("." + vendor_domain):
            return mailboxes
    return None


def is_ai_email(email: str) -> bool:
    if "@" not in email:
        return False
    local, domain = email.rsplit("@", 1)
    if not local or not domain:
        return False

    if domain == "users.noreply.github.com":
        login = re.sub(r"^\d+\+", "", local)
        return login.endswith("[bot]") or login in GITHUB_AI_LOGINS

    mailboxes = match_vendor_mailboxes(domain)
    if mailboxes is None:
        return False

    if domain.startswith("noreply.") and "noreply" in mailboxes:
        return True
    return (
        local in mailboxes
        or local in {"bot", "agent"}
        or local.endswith(("[bot]", "-bot", "-agent"))
    )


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
