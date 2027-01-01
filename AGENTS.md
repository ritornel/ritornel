# Working on Ritornel

Ritornel is a music player for a collection you own: a server, `ritornel-server`, that owns the library, the player, and the listening history, and clients (plus linked satellites) that talk to it over loopback HTTP/WebSocket, private-network TLS, or in-memory channels. [`README.md`](README.md) says where it stands and what is in each folder, and [`ARCHITECTURE.md`](ARCHITECTURE.md) maps the crates, dependency rules, invariants, CI checks, and vocabulary.

## Commands

`mise.toml` holds the tasks and pins the tools, and `mise tasks` lists them. A new checkout needs `mise trust` and `mise install` once.

- `mise run check` runs the local equivalent of pull-request CI on macOS, Linux, and Windows (tasks defined in [`mise.toml`](mise.toml)).
- `mise run docs` checks `docs/internals/` citations, doc structure, `ARCHITECTURE.md` invariant citations, and rustdoc intra-doc links.
- `mise run test` runs the tests. Some run `ritornelctl` against `ritornel-server` and take the server from the whole workspace's build, which `cargo test --package` alone does not rebuild.
- `mise run schema` regenerates `schema/library.sql` and `schema/server.sql` after a migration is added (update `schema/tables.toml` and `schema/replica.sql` when tables or replicated columns change; `mise run schema-check` verifies `schema/tables.toml` and the production SQL JSON ban).
- `mise run statistics` makes `crates/ritornel-store/statistics/library.tsv` again after a table or an index of `library.db` was added or changed: the statistics by which SQLite plans the queries of every library. It invents a library first, which takes minutes. A test in `ritornel-store` says when it is due.
- `mise run contract` regenerates `contract/contract.ts`, `contract/contract.json`, `contract/RitornelContract.swift`, and `contract/contract.version` after a call or wire type changes. A test fails when any schema or contract artifact is out of date.
- `mise run contract-version` checks `CONTRACT_VERSION`, `MIN_CONTRACT_VERSION`, `contract/version.toml`, and wire/replica compatibility against the trunk merge-base (`origin/main`) and any pinned `floor_commit`. One `CONTRACT_VERSION` bump covers every pull request of a change.
- `mise run desktop:run` runs the desktop app on an invented library. `scripts/desktop.sh tones` runs it on a small one that plays. On Windows, use PowerShell 7 or later: `pwsh -File scripts/desktop.ps1 run`, `tones`, and `app` do the same, building the server too, and `check` and `release` are what `mise run desktop:check` and `mise run desktop:release` run there.

## Good to know

- Dependencies point strictly one way, as drawn in [`ARCHITECTURE.md`](ARCHITECTURE.md) ("Workspace and dependency direction"). `scripts/check-deps.py` enforces the graph, and every crate in both workspaces must be registered in [`budgets.toml`](budgets.toml).
- A call is defined once, in the method table in `crates/ritornel-contract/src/methods.rs` (including its `ON_SATELLITE` placement and required permissions).
- A shipped migration (one on `main`) is never edited, because the server refuses a database whose recorded checksum differs. A schema change adds a new numbered migration file.
- The desktop app, `apps/desktop`, is a Cargo workspace of its own (containing `ritornel-desktop-gpui`, `ritornel-ui`, and the unshipped `ritornel-ui-gallery`), so the server and headless hub build without GPUI or any desktop library.
- macOS, Linux, and Windows are all supported (alongside headless Linux hub/player builds and an embedded `aarch64-apple-ios` player build). What differs between systems sits in a `platform` module in each crate that needs one—one file per system offering the same plain functions—keeping OS `cfg` out of shared code except in platform-specific tests, target/feature wiring, and `ritornel-windows` ([`apps/desktop/src/platform/mod.rs`](apps/desktop/src/platform/mod.rs) is the example). The server runs on macOS (CoreAudio, Now Playing, `launchd`), Linux (ALSA, MPRIS, `systemd` user unit), and Windows (WASAPI, System Media Transport Controls, Task Scheduler at sign-in), and the desktop app runs on all three (Wayland or X11 on Linux). [`docs/internals/platforms.md`](docs/internals/platforms.md) says what runs where and the decisions behind each port: update it in the same PR when platform behavior changes.
- Shipped main-workspace crates forbid `unsafe_code` except `ritornel-windows`; see [`ARCHITECTURE.md`](ARCHITECTURE.md) for per-crate rules and scoped exceptions.
- On Linux the default build links ALSA for the server's audio output, so it needs ALSA's development files (`alsa-lib` on Arch, `libasound2-dev` on Debian and Ubuntu). The headless hub, built with `--no-default-features --features artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats`, links no system library beyond libc, and CI's Linux job enforces that.
- On Linux the desktop app needs the development files of fontconfig, xcb, and xkbcommon (`fontconfig`, `libxcb`, `libxkbcommon`, and `libxkbcommon-x11` on Arch; `libfontconfig-dev`, `libxcb1-dev`, `libxkbcommon-dev`, and `libxkbcommon-x11-dev` on Debian and Ubuntu). Without them `scripts/desktop.sh` names what is missing and skips. `scripts/desktop.sh app` builds `apps/desktop/target/release/bundle/ritornel/`, the app with its bundled server beside it.
- With `RITORNEL_OFFSCREEN=1`, `scripts/desktop.sh` opens the app on an offscreen display (macOS only; on Linux it refuses to start), using `RITORNEL_TEST_DISPLAY` if set or `hidden-display` when installed, and a server run with `--output null` makes no sound. Both help when an agent works on a machine someone is using.
- Shipped subsystem documentation lives in `docs/internals/` (listed in [`ARCHITECTURE.md`](ARCHITECTURE.md)). Any PR that changes invariants, wire behavior, or subsystem architecture updates the matching `docs/internals/` guide in the same PR.

## Skills

Read the matching skill under `.agents/skills/` before starting work in its area:

- [`.agents/skills/ritornel-docs/SKILL.md`](.agents/skills/ritornel-docs/SKILL.md) — documentation structure, voice, code-to-doc citations, and maintenance.
- [`.agents/skills/ritornel-issues/SKILL.md`](.agents/skills/ritornel-issues/SKILL.md) — filing, structuring, typing, and scoping public GitHub issues.
- [`.agents/skills/ritornel-review/SKILL.md`](.agents/skills/ritornel-review/SKILL.md) — adversarial self-check and pull-request review checklist grounded in public invariants and CI checks.
- [`.agents/skills/ritornel-surface-change/SKILL.md`](.agents/skills/ritornel-surface-change/SKILL.md) — checklist for changing the wire contract, SQLite schemas, CLI flags, `config.toml` settings, or HTTP routes.

## Rules

- **Leave real libraries alone.** Tests and experiments pass `--data-dir` with a temporary directory. They pass `--no-lookups` too, or point the server at a loopback fake: a hub looks its albums up at MusicBrainz by default. The default data directory holds a person's library and listening history.
- **Test data is invented.** Nothing from a real library or listening history is committed.
- **Licences and advisories.** A dependency carries a licence that `deny.toml` lists and passes the RustSec advisory policies in `deny.advisories.toml` and `apps/desktop/deny.advisories.toml`; `mise run licenses` checks both. Only ignore an advisory when there is no safe upgrade and record the concrete reason beside it.

## Writing tests that don't depend on timing

CI runs the tests in parallel on small, busy machines, Windows' slowest of all, so a test that counts on how long something takes fails there now and then. A test waits for what it checks, never for time to pass.

- **Wait on an event or a condition, not a fixed sleep.** Look again until it holds, inside the test's `WAIT`: `while partial(&scratch).is_empty() { sleep(20 ms) }`, not `sleep(500 ms)` and hope. `scripts/check-test-sleeps.py`, part of `mise run check`, asks every sleep in a test for a `// sleep:` comment that says why no event will do.
- **Use the clock the code takes.** Where code takes a `Clock`, a `now`, or tokio's time, give it a fixed or paused one: `#[tokio::test(start_paused = true)]`, `elastic.scroll_at(&mut top, wheel, max, t0 + Duration::from_millis(10))`. Add a narrow seam where it is cheap.
- **A deadline is a backstop, and says what never happened.** `assert!(Instant::now() < deadline, "the decoder never {what}")`, with a deadline of a minute. An upper bound on elapsed time is only for a claim about time, and the wait it proves against is made far longer than the bound: the stop test sets `Bounds::hub_call_wait` to a minute and asserts `took < 30 s`, rather than racing the default eight seconds.
- **Hold what a test must catch.** Hold the null output where the test looks (`AudioRenderer::held`), or play slowly enough that each step outlasts any look, rather than race a short track at speed.
- **Assert on what the test caused, not on the latest.** Follow the job a call returned. Where more may come, such as a watcher's second rescan or a delivery still sending, wait until nothing is on its way, or accept a later one: `last.job_id >= Some(rescan.job_id)`.
- **A scratch folder is always new.** Hold a `tempfile::Builder::new().prefix("ritornel-server-pages-").tempdir()` (`tempfile::TempDir`) directly rather than wrapping `.keep()` in a new `Scratch` helper, and never build a name from the process ID, which Windows soon gives out again.
- **Tests listen on loopback unless they test interface selection.** `Listen::on_port(0)` or `--listen 127.0.0.1:0`. Only `a_server_on_the_private_network_is_found_on_loopback` binds every interface, because that is what it tests; on Windows each new test binary that does raises the firewall's prompt.
- **Keep a port you rely on.** A port is yours only while you hold it: keep the listener (`unanswering.incoming().for_each(drop)`), and retry a bind to a port just let go.
- **A failed subprocess says why.** `ok(&data_dir, &["library", "create"])`, which fails with the exit code, stdout, and stderr, not `assert_eq!(ritornelctl(..).0, Some(0))`. A server's stderr goes to the test (`Stdio::inherit()`), and nextest shows it with the failure.
- **Tests share nothing.** No environment variable, current directory, or static that a test changes: a server gets its environment through `Command::env` or `Run`.
- **Name new and rewritten tests concisely; leave existing names alone.** Put the subject in the module path and state the outcome in the leaf name, skipping leading articles (`a_`, `an_`, `the_`). Treat `_and_` as a prompt to check whether two independent behaviors belong in separate tests, while keeping genuine compound invariants together. Never bulk-rename or rename tests inside a crate-move PR (unchanged names let reviewers prove nothing was dropped), and keep the `process::`, `launch::`, and `playback::` integration module names in sync with the headless-hub smoke filter in `.github/workflows/ci.yml`.
- **Keep new tests in-process and lean.** Prefer in-process calls and in-memory store constructors when disk, WAL, locking, restart, recovery, or backups are not under test; reuse existing test harnesses instead of copying another server-subprocess wrapper; and use a child process when the behavior crosses a process or version boundary (such as process-death, launcher, thin CLI smoke, mixed-version binary compatibility, or the excluded desktop workspace's connection/query-lifecycle boundary).

## Pull requests

An agent opens a pull request when asked. The title is `type(scope): what changed`, and the body ends with one closing line naming the authoring model(s) and harness(es)—for example, `Written with Gemini 4 Neon (Antigravity).` or `Written with Gemini 4 Neon (Antigravity) and Claude Opus 5.5 (Claude Code).` When another model updates the PR, rewrite that line concisely instead of appending clauses; deduplicate models, omit revision history, and name any shared host or tool at most once. Never add `Co-Authored-By:` trailers for AI models or agents to commits or squash merges (reserve `Co-Authored-By:` for human co-authors; enforced by `scripts/check-commit-trailers.py`). [`CONTRIBUTING.md`](CONTRIBUTING.md) has the rest.

Keep partial work on its branch until it works end to end rather than merging something half-built onto the trunk branch. For a feature that changes the contract or adds migrations, use one `CONTRACT_VERSION` bump and collapse migrations not yet on the trunk branch into as few files as it needs. Changes matching `.github/review-tiers.toml` (writing the library, listening history, or backups, or sending scrobbles or Now Playing) require extra review.

## Rules hygiene

Keep this file short, factual, and limited to durable repository-wide commands and rules. Subsystem design belongs in `docs/internals/`, crate boundaries and checked invariants belong in [`ARCHITECTURE.md`](ARCHITECTURE.md), local invariants belong in rustdoc (`///`), and step-by-step checklists belong in `.agents/skills/`. When a CI script or test takes over a prose rule, remove redundant wording here and cite the check in [`ARCHITECTURE.md`](ARCHITECTURE.md).
