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

Pull requests targeting `main` run the full CI check across Linux, macOS, and Windows (skipping platform builds only when every change since the trunk branch is documentation, an agent skill, or a licence file). On `v0.2`, ordinary pull requests run the fast Linux gate (parallel lint + headless hub smoke tests, three workspace test shards, and path-gated desktop check), while full Linux, macOS, and Windows runs execute asynchronously on pushes to `v0.2` and on pull requests editing `.github/` or carrying the `full-ci` label (add `full-ci` before pushing, or add it and click **Re-run all jobs**).

## Using AI

Ritornel was written with coding agents, and contributions made the same way are welcome. End the pull request with the model and harness that did the work. Do not add `Co-Authored-By:` trailers for AI models or agents to commits or squash merges; reserve `Co-Authored-By:` for human co-authors. What matters is that you can say what the change does for someone using the app, that you ran it, and how you checked it.

## Two rules

- **Test data is invented.** Nothing from a real music library or a real listening history is committed, and nothing invented is copied from a real catalogue.
- **Dependencies pass licence and advisory checks.** Every dependency carries a licence that `deny.toml` lists and passes the RustSec advisory checks in `deny.advisories.toml` and `apps/desktop/deny.advisories.toml`; `mise run licenses` fails otherwise. Ask before adding a licence to the list, and only ignore an advisory with a concrete reason when no safe upgrade exists.

## Licence

Ritornel is MIT-licensed. By contributing you agree that your contribution is under the same licence.
