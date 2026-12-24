---
name: ritornel-review
description: >-
  Public contributor and agent self-check and review guide for Ritornel.
  Read before reviewing a pull request or self-checking non-trivial changes in
  ritornel/ritornel.
---

# Ritornel review standard

Review every non-trivial change adversarially against the shipped architecture in [`ARCHITECTURE.md`](../../../ARCHITECTURE.md), the workspace rules in [`AGENTS.md`](../../../AGENTS.md), the relevant subsystem guides in `docs/internals/`, [`budgets.toml`](../../../budgets.toml), and the CI guardrails in `scripts/check-*.py`.

## Review mindset

- **Try to break the code.** Construct concrete failing inputs, crash points, concurrent races, restart sequences, and boundary values against the actual implementation rather than summarizing or rubber-stamping the author's description.
- **Judge taste, seams, and simplicity alongside correctness.** Check naming, module boundaries, control flow, and readability. Ask what can be simplified, consolidated, or deleted—prefer the smallest design that preserves every invariant. Flag localized workarounds that hide a broken seam (stuffing entity-owned typed state into untyped KV tables like `server_setting`, prose `detail` strings, or ephemeral run ledgers; holding coarse locks across slow I/O instead of fixing the underlying boundary; or landing transitional stopgaps onto `main` when the real fix requires a schema migration, except reverts or narrow containment of active data loss or bad sends that are complete on their own).
- **Pair complementary roles on high-risk two-vendor PRs.** Pair one reviewer focused on deletion, taste, user-visible semantics, and compatibility with a second reviewer constructing concrete crash, concurrency, and replay counterexamples.
- **Weigh findings against code.** Treat review feedback, CI notes, and automated summaries as evidence to verify against the actual diff and tests, not authority to obey blindly.

## High-risk paths and review depth

`.github/review-tiers.toml` (evaluated by `scripts/pr-summary.py`) marks paths whose mistakes outlive a revert:

- Library and listening-history writes (`crates/ritornel-store/`, `crates/ritornel-history/`, `schema/`, `migrations/`, `sqlite.rs`)
- Backups, restore, and migration code (`*backup*`, `*restore*`, `migrat*`, `crates/ritornel-diff/`)
- Outward sends (`*lastfm*`, `*scrobbl*`, `*now_playing*`)
- Satellite link/listen ingestion, external players, and portable device play logs/counters

Changes touching these paths require two independent reviews and explicit verification of transaction boundaries, crash/restart recovery, idempotency, and rollback behavior.

## What CI checks vs. what reviewers must check

`mise run check` already enforces the mechanical invariants listed in [`ARCHITECTURE.md`](../../../ARCHITECTURE.md) ("Invariants and checks"); do not spend review cycles re-checking what those scripts catch. Focus human and agent review time on what CI cannot verify:

- **Transaction and persistence boundaries:** Verify no I/O happens inside a SQLite transaction, idempotency receipts commit atomically with their mutations, cross-database operations (`server.db` + `library.db`) tolerate a crash between files, and append-only tables are never mutated or replaced.
- **Concurrency and lock ordering:** Check shared lock order (for example `Stores::registering` -> `Backups::writing_both` -> library; device claim vs. database locks), bounded channels/task lifecycles, shutdown drain behavior, and `await_holding_lock` hazards.
- **Hands-off master audio files:** Confirm no code path modifies, renames, or deletes user music files, and offline roots are skipped without dropping locations.
- **Platform boundaries:** Confirm OS-specific logic stays inside per-crate `platform` modules (or `crates/ritornel-windows`) with consistent cross-platform behavior and matching `docs/internals/platforms.md` updates.

## Code quality and test hygiene

- **No test-only seams in shipped code.** Never add production runtime flags, public mutators, bypass hooks, or `#[cfg(test)]`-branching control flow solely to poke internal state from tests. Test through real boundaries: pure functions in `ritornel-domain`, injected `Clock`/`Entropy` traits, in-memory `ServerStore`/`LibraryStore`, `LocalAudioBackend::stepped`, or in-process `ritornel-server` + `ritornel-client`.
- **Keep Rust lines readable and within 100 columns.** Run `cargo fmt --all --check` (`rustfmt` defaults to 100 columns) and break up dense chains, wide signatures, or deeply nested expressions that obscure intent.
- **Do not weaken tests or accumulate exemptions.** `scripts/pr-summary.py` flags net-removed tests/assertions and newly added `#[ignore]` attributes; follow the test-hygiene rules in [`AGENTS.md`](../../../AGENTS.md) and the budget/Clippy caps in [`ARCHITECTURE.md`](../../../ARCHITECTURE.md).
- **Invented test data only.** Verify fixtures and examples contain only invented artists, albums, tracks, and listening histories, with zero personal file paths.

## Budgets are tripwires

The caps in [`budgets.toml`](../../../budgets.toml) (shipped lines, wire types, RPC methods, tables, lint exemptions, and dependencies) exist to make growth visible, not to decide design. The same rules apply to every one of them:

1. **No cap justifies a shape.** Never hand-write what a generator should produce, merge two types, calls, or tables to avoid a count, drop documentation or error text, or move code to where a counter cannot see it.
2. **Crossing a cap is a report, not a failure.** Stop and measure, then report what crossed, by how much, and why. Choose between a real deletion elsewhere (code worth deleting if there were no cap) and an exact measured raise, with the reason recorded beside the cap in `budgets.toml` (never silently loosen a cap or alter CI/guardrail controls to bypass a gate).
3. **Near any cap, ask "would this be written this way with no cap?"** Code shaped to fit a budget is a blocking finding.
4. **A PR at or near a cap reports it.** Give the before and after figures, and name anything shaped to fit, or confirm that nothing was.

## Guarantees

Ritornel holds five guarantees:

- Never modify, rename, or delete music files.
- Never lose or corrupt recorded history, ratings, or library edits.
- Never send a scrobble twice.
- A backup always restores.
- An upgrade never leaves a server unable to start on its own data.

A finding blocks when, in ordinary use, it breaks a guarantee, the change does not do what it says, or something that worked stops working. A finding that crosses a boundary in the threat model blocks, as does anything this skill names as blocking. Every blocking finding names which of these it is and gives the sequence. Any other valid finding does not block.

A review with no blocking finding approves, and lists its other findings separately as non-blocking.

## Usage model

Ritornel serves one listener on personal hardware.

- **Ordinary use:** One listener, one hub and its satellites, the shipped clients and CLI, and supported players; a crash, power loss, dropped network, or unplugged device at any point; restoring the server's own backup; and upgrading from the previous release.
- **Not ordinary use:** Hand-written requests, two hubs live on one library, a clock set backwards, a hand-edited database, and two actions that must coincide within milliseconds.
- **Single-listener scrobble policy:** One Last.fm account represents one listener. Do not add machinery to split same-track plays recorded 0–1 seconds apart into separate sends. Recorded times can still collide through clock error or coarse device dates, so never lose or merge the local plays.
- **External scrobble ambiguity fails safe:** Last.fm returns no scrobble ID, accepts no idempotency key, and may rewrite metadata, so Last.fm delivery and restore reconciliation err on the side of **never duplicating an irreversible external scrobble**—preserving uncertainty rather than resending on ambiguous matches.
- **Reachable sequences govern complexity:** Algorithmic complexity such as bipartite matchers or multi-pass heuristics must defend a sequence this usage model counts as ordinary use (or a boundary in the threat model below). When a synthetic coincidence conflicts with simple, deterministic behavior, challenge the premise rather than layering heuristics to satisfy it.

## Threat model

Ritornel is a single-user music player running on a non-hostile local machine and private LAN/tailnet links, not a multi-tenant internet service.

- **Enforce the real boundaries strictly:** Loopback-or-TLS gating for owner credentials and WebSocket tickets, TLS-only Ed25519-pinned transport for link sessions (with immediate revocation if a link token appears over plain HTTP), constant-time token comparison, `0600` secret file permissions on Unix, `OpsConnection` `SQLITE_DENY` isolation for all `secret_*` columns, no credentials in logs, and backups that never copy the Last.fm API key, API secret, or `lastfm.env` (a backed-up `server.db` still holds the server's signing key, the Last.fm session key, and its other `secret_*` columns, closed to other users, with scrobbling unbound on the copy and held after a restore until an import reconciles it; see [`docs/internals/linking.md`](../../../docs/internals/linking.md) and [`docs/internals/server.md`](../../../docs/internals/server.md)).
- **Reject speculative hardening:** Do not add multi-tenant tenancy layers, unnecessary cryptography, or defensive boilerplate for threat models Ritornel does not serve.

## Documentation and PR readiness

- **Same-PR documentation and surface checks:** Verify matching updates to `docs/internals/<area>.md` and [`ARCHITECTURE.md`](../../../ARCHITECTURE.md) per [`.agents/skills/ritornel-docs/SKILL.md`](../ritornel-docs/SKILL.md), and run through [`.agents/skills/ritornel-surface-change/SKILL.md`](../ritornel-surface-change/SKILL.md) when contracts, schemas, CLI/config, or HTTP routes change.
- **PR and commit rules:** Verify the pull-request, reversibility, migration/contract-bump, and commit-trailer rules in [`AGENTS.md`](../../../AGENTS.md) ("Pull requests").
- **PR-to-issue linkage:** For `feat` and `fix` pull requests targeting `main`, verify that the description links its tracked issue (`Closes #N` on the final PR of an issue or stack, or `Part of #N` on an intermediate stack layer or partial landing—using `Closes ritornel/<repo>#N` across repositories) or explicitly notes that there is no tracked issue. `scripts/pr-summary.py` emits a non-blocking notice when a `feat` or `fix` PR targeting `main` omits one.
