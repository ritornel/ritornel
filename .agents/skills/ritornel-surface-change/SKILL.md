---
name: ritornel-surface-change
description: >-
  Checklist for changes that modify Ritornel's wire contract, SQLite schemas,
  CLI flags, config.toml settings, or HTTP routes. Read before altering any
  public, persisted, or cross-process surface.
---

# Ritornel surface-change checklist

Any pull request that changes the wire contract, SQLite schemas, CLI flags, `config.toml` settings, or HTTP routes must keep generated artifacts, budgets, conformance tests, and subsystem docs synchronized in the same PR.

## 1. Wire contract (`crates/ritornel-contract/`)

Every RPC method, event, permission, route constant, and wire type lives in `crates/ritornel-contract/`.

1. **Define each call once** in `crates/ritornel-contract/src/methods.rs`, including its required `Permission` set and its explicit `ON_SATELLITE` placement (`OnSatellite`: answered on satellite, forwarded to hub, or refused). Reserve `ops.*` for read-only operator inspection that no listener-facing client depends on. Choosing this prefix lets breaking changes confined to these methods and their exclusive types keep the same compatibility floor.
2. **Preserve wire compatibility rules:** Keep `from_server` response/event types tolerant of additive unknown fields, and keep `to_server` request types strict where `deny_unknown_fields` applies (every call's params but `HelloParams`). Every enum is closed unless annotated `x-ritornel-enum-class: "open"`, so adding a variant to an unmarked one is a breaking change. Open one only for a stated reason, and give its Rust type a string-only reader (`#[serde(from = "String")]`) that maps an unknown string to a read-only `#[serde(skip_serializing)]` variant, as `ErrorCode::Unrecognized`; `wire_rules.rs` fails when a schema class and its Rust reader disagree (see [`docs/internals/contract.md`](../../../docs/internals/contract.md)).
3. **Update version constants when wire or replica surface changes:** Raise `CONTRACT_VERSION` in `crates/ritornel-contract/src/lib.rs` once above the trunk merge-base (`origin/main`), and update `MIN_CONTRACT_VERSION` and `contract/version.toml` only when intentionally moving the compatibility floor. One version bump covers every PR of a change.
4. **Regenerate all contract artifacts:**
   ```sh
   mise run contract
   ```
   Verify all four generated files are updated cleanly:
   - `contract/contract.ts`
   - `contract/contract.json`
   - `contract/RitornelContract.swift`
   - `contract/contract.version`
5. **Verify contract compatibility and budgets:**
   ```sh
   mise run contract-version
   mise run budgets
   ```
   Check `[contract]` caps (`max_rpcs`, `max_wire_types`) in [`budgets.toml`](../../../budgets.toml).
6. **Update conformance fixtures and tests:** When negotiation, capabilities, events, or method contracts change, update `crates/ritornel-conformance-server/` (`src/lib.rs` and `tests/mixed_version.rs`).
7. **Update docs:** Update [`docs/internals/contract.md`](../../../docs/internals/contract.md) (and [`docs/internals/linking.md`](../../../docs/internals/linking.md) if satellite forwarding or link methods changed).

## 2. SQLite schemas (`crates/ritornel-store/migrations/`, `schema/`)

1. **Keep shipped migrations immutable:** Never edit a shipped migration (one on `main`): `schema_migration` verifies SHA-256 checksums on startup. Add a new numbered migration file, or collapse unmerged migrations on your branch into as few files as needed before landing.
2. **Follow schema invariants:**
   - Every table is `STRICT`; never use `AUTOINCREMENT` in `server.db` or `replica.sql`.
   - Every `library.db` base table carries a non-null `INTEGER` `rev` column (only `schema_migration` and virtual `search_text` are exempt).
   - Every `durable_immutable` table carries `_no_update` and `_no_delete` triggers (enforced under `PRAGMA recursive_triggers = ON`).
   - Every `server.db` credential or key column starts with `secret_` and is never placed in `library.db` or `ops_public_columns`.
   - Never use production SQL JSON extraction (`json_extract`, `json_tree`, `json_each(<column>)`, `->`, `->>`).
3. **Classify every table in `schema/tables.toml`:** Update `[library.<table>]` (`role`, `layer`, `backup`, `replica`, `replica_columns`) or `[server.<table>]` (`role`, `layer`, `backup`, `replica`, `secret_columns`, `ops_public_columns`, `path_redacted_columns`).
4. **Regenerate snapshots and update replica schema:**
   ```sh
   mise run schema
   ```
   This regenerates `schema/library.sql` and `schema/server.sql`. If any `replica = true` table or column changed, update `schema/replica.sql` (written by hand and embedded as `REPLICA_SCHEMA`) and export logic in `crates/ritornel-store/src/replica.rs` (remember `scripts/check-contract.py` also tracks `schema/replica.sql` compatibility).
   After a table or an index of `library.db` was added or changed, run `mise run statistics` as well. It makes the query planner's statistics that every library is given (`crates/ritornel-store/statistics/library.tsv`), and says if a new table needs an amount in `scripts/make-statistics.py`.
5. **Run schema, budget, and snapshot checks:**
   ```sh
   mise run schema-check
   mise run budgets
   cargo test --locked --package ritornel-engine schema_snapshot
   ```
   Check `[schema]` table/view caps in [`budgets.toml`](../../../budgets.toml).
6. **Check offline restore verification and docs:** If durable tables or backup behavior changed, update `crates/ritornel-diff/` restore checks and update [`docs/internals/schema.md`](../../../docs/internals/schema.md) (plus [`docs/internals/server.md`](../../../docs/internals/server.md) or [`docs/internals/cutover.md`](../../../docs/internals/cutover.md) if backup or cutover behavior changed).

## 3. CLI flags, `config.toml`, and runtime settings

1. **Preserve resolution order** in `apps/server/src/config.rs`: CLI flag -> `RITORNEL_*` environment variable -> `config.toml` -> default. Keep `#[serde(deny_unknown_fields)]` on `config.toml` so typos fail loudly.
2. **Track provenance (`Origin` / `SetBy`):** If the setting is surfaced via `server.settings`, wire it through `crates/ritornel-contract/src/settings.rs`, `apps/server/src/dispatch/settings.rs`, and `apps/ritornelctl/src/settings.rs`, and regenerate the contract (`mise run contract`).
3. **Keep `ritornelctl` strictly client-side:** `apps/ritornelctl` talks only through `ritornel-client` and never opens SQLite directly (`scripts/check-deps.py`). Keep `--json` and error outputs stable for scripts.
4. **Update docs:** Update the configuration table and settings rules in [`docs/internals/server.md`](../../../docs/internals/server.md) (and [`docs/internals/platforms.md`](../../../docs/internals/platforms.md) if platform-specific).

## 4. HTTP routes (`apps/server/src/listener/`)

1. **Enforce the shared transport/auth gate:** Route every endpoint through `auth::enforce` (`apps/server/src/listener/auth.rs`). Verify:
   - Loopback-or-TLS enforcement for owner credentials and `/v1/ws?ticket=`
   - TLS-only enforcement and immediate revocation on plain HTTP for link tokens
   - `Origin` checks and `GET`/`HEAD` parity
   - Request header and frame bounds (`apps/server/src/bounds.rs`)
2. **Extend the auth test matrix** in `apps/server/src/listener/auth_tests.rs`.
3. **Update docs:** Document the route and auth policy in [`docs/internals/contract.md`](../../../docs/internals/contract.md) and [`docs/internals/linking.md`](../../../docs/internals/linking.md) (or [`docs/internals/server.md`](../../../docs/internals/server.md) for streaming routes).

## 5. Final check before opening or updating a PR

Run the full local gate (or, for quick iteration, the targeted tasks first and `mise run check` before marking ready):

```sh
mise run check
```
