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
- **Judge taste and simplicity alongside correctness.** Check naming, module boundaries, control flow, and readability. Ask what can be simplified, consolidated, or deleted—prefer the smallest design that preserves every invariant.
- **Weigh findings against code.** Treat review feedback, CI notes, and automated summaries as evidence to verify against the actual diff and tests, not authority to obey blindly.

## High-risk paths and review depth

`.github/review-tiers.toml` (evaluated by `scripts/pr-summary.py`) marks paths whose mistakes outlive a revert:

- Library and listening-history writes (`crates/ritornel-store/`, `crates/ritornel-history/`, `schema/`, `migrations/`, `sqlite.rs`)
- Backups, restore, and migration/parity tooling (`*backup*`, `*restore*`, `crates/ritornel-migrate/`, `crates/ritornel-diff/`)
- Outward sends (`*lastfm*`, `*scrobbl*`, `*now_playing*`)
- Satellite link/listen ingestion, external players, and portable device play logs/counters

Changes touching these paths require two independent reviews and explicit verification of transaction boundaries, crash/restart recovery, idempotency, and rollback behavior.

## What CI checks vs. what reviewers must check

`mise run check` already enforces mechanical invariants listed in [`ARCHITECTURE.md`](../../../ARCHITECTURE.md) ("Invariants and checks"): crate dependency direction (`scripts/check-deps.py`), crate registration and LOC/exemption/surface caps (`scripts/check-budgets.py`), per-crate Clippy bans (`scripts/check-clippy-config.py`), SQL JSON extraction and `schema/tables.toml` parity (`scripts/check-schema.py`), contract snapshots and version compatibility (`scripts/check-contract.py`), test sleep justifications (`scripts/check-test-sleeps.py`), doc citations (`scripts/check-docs.py`), build versions (`scripts/check-build-version.py`), and commit trailers (`scripts/check-commit-trailers.py`).

Focus human and agent review time on what CI cannot catch:

- **Transaction and persistence boundaries:** Verify no I/O happens inside a SQLite transaction, idempotency receipts commit atomically with their mutations, cross-database operations (`server.db` + `library.db`) tolerate a crash between files, and append-only tables are never mutated or replaced.
- **Concurrency and lock ordering:** Check shared lock order (for example `Stores::registering` -> `Backups::writing_both` -> library; device claim vs. database locks), bounded channels/task lifecycles, shutdown drain behavior, and `await_holding_lock` hazards.
- **Hands-off master audio files:** Confirm no code path modifies, renames, or deletes user music files, and offline roots are skipped without dropping locations.
- **Platform boundaries:** Confirm OS-specific logic stays inside per-crate `platform` modules (or `crates/ritornel-windows`) with consistent cross-platform behavior and matching `docs/internals/platforms.md` updates.

## Code quality and test hygiene

- **No test-only seams in shipped code.** Never add production runtime flags, public mutators, bypass hooks, or `#[cfg(test)]`-branching control flow solely to poke internal state from tests. Test through real boundaries: pure functions in `ritornel-domain`, injected `Clock`/`Entropy` traits, in-memory `ServerStore`/`LibraryStore`, `LocalAudioBackend::stepped`, or in-process `ritornel-server` + `ritornel-client`.
- **Keep Rust lines readable and within 100 columns.** Run `cargo fmt --all --check` (`rustfmt` defaults to 100 columns) and break up dense chains, wide signatures, or deeply nested expressions that obscure intent.
- **Do not weaken tests or accumulate exemptions.** `scripts/pr-summary.py` flags net-removed tests/assertions and newly added `#[ignore]` attributes; `scripts/check-budgets.py` enforces `max_lint_exemptions` in `budgets.toml` and `scripts/check-clippy-config.py` forbids relaxing `disallowed_methods`/`disallowed_types`. Every sleep in test code needs a `// sleep:` justification (`scripts/check-test-sleeps.py`).
- **Invented test data only.** Verify fixtures and examples contain only invented artists, albums, tracks, and listening histories, with zero personal file paths.

## Threat model

Ritornel is a single-user music player running on a non-hostile local machine and private LAN/tailnet links, not a multi-tenant internet service.

- **Enforce the real boundaries strictly:** Loopback-or-TLS gating for owner credentials and WebSocket tickets, TLS-only Ed25519-pinned transport for link sessions (with immediate revocation if a link token appears over plain HTTP), constant-time token comparison, `0600` secret file permissions on Unix, `OpsConnection` `SQLITE_DENY` isolation for all `secret_*` columns, and zero credentials in backups or logs (see [`docs/internals/linking.md`](../../../docs/internals/linking.md) and [`docs/internals/server.md`](../../../docs/internals/server.md)).
- **Reject speculative hardening:** Do not add multi-tenant tenancy layers, unnecessary cryptography, or defensive boilerplate for threat models Ritornel does not serve.

## Documentation, commits, and PR readiness

- **Same-PR documentation:** Any change to invariants, wire behavior, schemas, platform behavior, or crate layout updates the matching `docs/internals/<area>.md` and [`ARCHITECTURE.md`](../../../ARCHITECTURE.md) in the same PR (see [`.agents/skills/ritornel-docs/SKILL.md`](../ritornel-docs/SKILL.md)).
- **Surface changes:** If the PR modifies the wire contract, SQLite schema, CLI flags, `config.toml`, or HTTP routes, verify every item in [`.agents/skills/ritornel-surface-change/SKILL.md`](../ritornel-surface-change/SKILL.md).
- **Complete, reversible landings:** Partial or half-built work stays off the trunk branch. Features changing the contract use one `CONTRACT_VERSION` bump and collapse new migrations not yet on trunk.
- **Zero AI `Co-Authored-By:` commit trailers:** Never include AI model or agent `Co-Authored-By:` trailers on commits or squash merges (`scripts/check-commit-trailers.py`; reserve `Co-Authored-By:` for human co-authors). Record the contributing model and harness in the PR description instead.
