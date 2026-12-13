---
name: ritornel-issues
description: >-
  Rules for deciding when to file a GitHub issue on Ritornel, how to structure
  and label issues, and how to separate durable public work from ephemeral
  sprint fixes or architecture docs.
---

# Ritornel issue standard

GitHub Issues and the [Ritornel Roadmap](https://github.com/orgs/ritornel/projects/1) GitHub Project are the public backlog for Ritornel across `ritornel/ritornel`, `ritornel/console`, `ritornel/ios`, `ritornel/website`, and `ritornel/.github`. Keep the tracker low-noise so it stays readable as a roadmap over time.

## Native GitHub Issue Types

Every issue across the `ritornel` organization carries **one** native GitHub Issue Type (`--type` in `gh issue create`):

- **`Epic`** — Multi-slice product capability tracked through linked sub-issues once shaped (an unshaped epic may have no sub-issues yet—do not invent premature sub-tasks).
- **`Feature`** — User-visible new capability, enhancement, or feature slice.
- **`Bug`** — Defect or missing/broken behavior in shipped code (including accessibility defects and flaky tests).
- **`Task`** — Work with no user-visible product change (CI, tooling, docs-only updates, research spikes, measurements).

Do not recreate redundant kind labels (`bug`, `enhancement`, `epic`, `documentation`); use native Issue Types instead.

## Epics and concrete issues

### 1. Epics (`type:Epic`)

An epic body is a **map, never a task list or changelog**. Litmus test: **if shipping a PR means editing an epic body, the body holds the wrong thing.**

- **What belongs in an epic body:** Goal, MVP boundary stated as outcomes, one-line unshaped future scope, contract/migration unit boundaries and wave order, and `docs/internals/` pointers.
- **No hand-maintained sub-issue checklists:** GitHub's native Sub-issues panel is the sole checklist—never duplicate sub-issue checklists or shipped changelogs in the epic body.
- **No polish notes or observations about shipped code:** Never tuck bugs, UX papercuts, or design-settled specs as prose bullets inside an epic body (or inside another sub-issue's body).
- **Epic lifetime:** Once an epic's MVP has shipped and no shaped open children remain, closing it is a **deliberate maintainer decision**—explicitly ask whether anything is still missing or untracked for that epic, and either close it or keep it in `Later` for its remaining unshaped future scope (never leave it open as a changelog or close it silently).

### 2. Concrete issues (`Feature`, `Bug`, `Task`)

Every filed issue must be **durable** (outlives the current PR batch), **concrete and reproduced or shaped**, and **free of private internal references, personal machine names, local paths, or real collection data**.

Within an epic, a line belongs in its own sub-issue rather than the epic body when **any** of these is true (this sets the shape threshold; when an agent may file one is governed by the agent rule below):

1. Someone can start it without a design conversation.
2. It describes shipped code that is wrong or missing something.
3. It requires a maintainer decision (tracked as `Status: Needs Call`).
4. It needs more than two lines or its own acceptance criteria.

Keep issues durable and low-noise:

- **One issue per shippable outcome** (one PR or stack, one surface)—never file one micro-issue per tiny finding, and fix under-one-hour issues inline when already working in that code.
- **At most one open polish issue per surface** (for example, one Devices tab polish issue) so leftovers stay visible on the board and can be closed by a PR.
- **Auto-close on land:** The final PR of an issue or stack must include `Closes #N` (or `Closes ritornel/<repo>#N` across repositories) so shipped work does not linger open.
- **Rewrite on partial landings (no hollow shells):** When a PR lands part of an open concrete issue (`Feature`/`Bug`/`Task`; never an epic), rewrite that issue's title and body in place to cover only what remains (with at most a one-line *Landed:* note) so issue numbers, links, and parent-epic relationships stay intact. Close and open one successor only when the remainder is a genuinely different kind of work and the agent rule below allows it; never leave a "part 1 landed" comment on an issue whose text still describes shipped work.
- **Accurate close reasons:** Reserve `completed` for shipped work (a predecessor closed after a partial landing is `completed`); close dropped or non-backlog items as `not planned` and folded/consolidated items as `duplicate` (`--duplicate-of #N`).

Link concrete feature slices to their parent epic using GitHub's native sub-issue relationship. Standalone bugs and independent work sit directly on the project board without a forced parent epic.

**Agent rule:** Never auto-file batches of micro-issues during an audit or active sprint—triage audit findings with the maintainer first, then file only what survives grouped by theme (still one issue per shippable outcome), folding into an existing issue where one already fits. Only open a public issue when explicitly asked, when a pull request defers a finding that would block under `ritornel-review` but lies outside the PR's scope, or when a serious finding (data-safety, security, or crash) raised in chat goes unanswered in that turn and is safe to be public (recorded as `Status: Needs Call`).

## Project board tracking

Add durable issues and epics to [Ritornel Roadmap](https://github.com/orgs/ritornel/projects/1) with these fields:

- **`Status`** *(concrete issues only — `Feature`, `Bug`, `Task`)*: `Needs Design` (coarse / unshaped), `Needs Call` (waiting on a concrete decision), `Ready` (shaped and ready to pick up), `In Flight` (active branch/PR), or `Done`.
- **`Horizon`:** `Now` (active priority), `Next` (queued), or `Later` (parked out of daily view).

Leave `Status` blank on open `Epic` issues; they rely on `Horizon` and `Sub-issues progress`, and closing an epic sets `Done`.

When work lands, update `docs/internals/<area>.md` in the same PR and ensure the closed issue's board status is `Done`.

## Issue format

Keep issues short, direct, and matter-of-fact. Use literal technical titles and descriptions—avoid literary, folksy, or stylized phrasing (reserve editorial voice for marketing copy), and avoid hardcoding a single hardware brand name into an epic title when the capability is broader. **Keep titles short and scannable** (aim for ~50–65 characters): put implementation details, parenthetical option lists, and enumerated sub-items in the body rather than the title.

```markdown
## Problem (or Goal)
One short paragraph stating what is broken or what this adds for someone using Ritornel.

## Current vs. Expected (or Scope)
Concrete behavior today and what done looks like. For an epic, give a brief MVP outcome boundary, one-line unshaped future scope, and contract/migration unit boundaries—leave tracked work to linked sub-issues.

## Pointers
Relevant crates, files, or `docs/internals/<area>.md` sections.
```

## Labels

Labels are strictly orthogonal to native Issue Types—use only the facets that apply when available on the repository:

- **Area** *(prefer at most two primary areas per issue)*: `area:server`, `area:contract`, `area:identity`, `area:history`, `area:playback`, `area:desktop`, `area:plugins`, `area:sync`
- **Platform** *(when OS-specific)*: `platform:macos`, `platform:linux`, `platform:windows`
- **Cross-cutting qualifiers:** `accessibility`, `flaky-test`

## Pre-flight check before posting

- Every example uses invented artists, albums, and tracks.
- No personal paths (`/Users/...`, `C:\Users\...`), real collection counts, or private internal references appear in the title or body.
- No duplicate issue already tracks the same problem.
