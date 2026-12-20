# Contributing to Ritornel

Ritornel is early and has one maintainer, so please keep that in mind when you wait for an answer.

## Before you start

- **Bugs and small fixes:** open an issue or a pull request directly.
- **Anything larger:** open an issue first and say what you have in mind. Much of the design is settled in notes that are not public yet, and a short conversation is cheaper than a pull request that goes against them.

## Making a change

[`AGENTS.md`](AGENTS.md) has the commands and the few rules. The short version:

1. Install [mise](https://mise.jdx.dev), then run `mise trust` and `mise install` in your checkout.
2. Make your change, with a test that fails without it.
3. Run `mise run check`. It runs the local equivalent of pull-request CI.
4. Write the commit subject as `type(scope): what changed`, as the history does.

A change to the database schema is a new numbered migration plus `mise run schema`, and a migration already on `main` is never edited. A change to a call or a wire type is that change plus `mise run contract`.

Keep partial work on its branch until it works end to end rather than merging something half-built onto `main`. A feature that changes the contract or adds migrations should use one `CONTRACT_VERSION` bump and collapse migrations not yet on `main` into as few files as it needs.

Pull requests targeting `main` run the full CI check across Linux, macOS, and Windows (skipping platform builds only when every change since `main` is documentation, an agent skill, or a licence file, unless overridden with the `full-ci` label).

## Using AI

Ritornel was written with coding agents, and contributions made the same way are welcome. End the pull request with a single closing line naming the authoring model(s) and harness(es)—for example, `Written with Claude Opus 5.5 (Claude Code).` or `Written with Gemini 4 Neon (Antigravity) and Claude Opus 5.5 (Claude Code).` When another model updates the PR, rewrite that line concisely rather than appending clauses; deduplicate models, omit revision history, and name any shared host or tool at most once. Do not add `Co-Authored-By:` trailers for AI models or agents to commits or squash merges; reserve `Co-Authored-By:` for human co-authors. What matters is that you can say what the change does for someone using the app, that you ran it, and how you checked it.

## Two rules

- **Test data is invented.** Nothing from a real music library or a real listening history is committed, and nothing invented is copied from a real catalogue.
- **Dependencies pass licence and advisory checks.** Every dependency carries a licence that `deny.toml` lists and passes the RustSec advisory checks in `deny.advisories.toml` and `apps/desktop/deny.advisories.toml`; `mise run licenses` fails otherwise. Ask before adding a licence to the list, and only ignore an advisory with a concrete reason when no safe upgrade exists.

## Licence

Ritornel is MIT-licensed. By contributing you agree that your contribution is under the same licence.
