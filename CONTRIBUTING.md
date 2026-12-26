# Contributing to Orbix

Thanks for helping. Orbix is built in the open, and bug reports, docs fixes, and code from anyone are welcome. This page explains how to start, what the project expects, and how to get a change merged. A [code of conduct](CODE_OF_CONDUCT.md) applies to every interaction.

## Quick start

You need [Rust](https://rustup.rs) 1.96.1 and [Zig](https://ziglang.org/download/) 0.16.0. Install [`just`](https://github.com/casey/just) to run the recipes, [`cargo nextest`](https://nexte.st) for the test runner, and [Bun](https://bun.sh) for the docs contract tests.

```bash
git clone https://github.com/anubhavg-icpl/orbix
cd orbix
cargo build --release

just install-hooks   # commit-msg and pre-commit hooks
just lint            # cargo fmt --check + clippy
just test            # cargo nextest + maintenance script tests
just check           # lint + tests + docs contract tests
just ci              # what pull request CI runs
```

Run one test file or one test by filter:

```bash
just test-one agent_prompt_rejects_blocked_agent_without_writing
cargo nextest run --locked -E 'test(/detect::manifests/)'
python3 -m unittest scripts.test_changelog
```

Unit tests live next to the code (`#[cfg(test)] mod tests`). New `AppState` or `Workspace` behavior should be testable with `AppState::test_new()` and `Workspace::test_new()` without PTYs.

When testing a new build from inside an existing Orbix session, clear the inherited socket overrides so the debug binary talks to the `orbix-dev` server:

```bash
env -u ORBIX_SOCKET_PATH -u ORBIX_CLIENT_SOCKET_PATH cargo run -- <command>
```

Read the `AGENTS.md` of the directory you are changing before you start. The root one describes the main project; `orbix-core/` and `orbix-app/` have their own.

## Ways to contribute

### Report a reproducible bug

Use the bug issue template when you have personally encountered and reproduced a bug. Search open and closed issues first.

Keep the report factual and roughly one screen long. Include:

- the current behavior
- the expected behavior
- the shortest exact reproduction
- the effect on your work
- the Orbix version, update channel, operating system, and terminal
- the relevant shell or configuration, when needed
- the smallest useful log excerpt

A stack trace or `orbix agent explain <pane> --json` output helps when it is short. Full investigation dumps make the report harder to read.

If you cannot reproduce the behavior, use a Discussion instead of an issue.

### Propose a feature

Open a GitHub Discussion for feature requests, ideas, and design changes. Explain the problem and why it matters. Short is fine; a design document is not required.

Focusing a proposal before code is written saves everyone time, and it is a request, not a gate: small, well-scoped features that fit the existing design can come straight in as a pull request. If you are unsure whether an idea fits, ask.

### Improve the docs

Docs fixes are always welcome and rarely need discussion. The documentation sources live in `docs/next/website/src/content/docs/`.

To add a page:

1. Write `docs/next/website/src/content/docs/<page>.mdx` with a `title` and `description` in the frontmatter. Look at a neighbouring page for the house style: sentence case headings, imperative prose, no marketing adjectives.
2. Translate it to `ja/<page>.mdx` and `zh-cn/<page>.mdx`. Every English page needs both, with the same heading outline. Code blocks and command names stay in English.
3. Link it from `index.mdx`, `ja/index.mdx`, and `zh-cn/index.mdx` if users should find it from the landing page.
4. Check parity with `python3 scripts/docs_translation_parity.py --docs-root docs/next/website/src/content/docs`.

Unreleased docs live in `docs/next/`. Do not edit `docs/preview/` or `docs/versions/`: CI and release tooling own those trees. `docs/next/README.md` and `docs/next/README.zh-CN.md` stage root README changes.

### Add support for a new agent kind

Orbix recognizes agents from detection manifests. To add one:

1. Copy the manifest format from `distribution/agent-detection/<agent>.toml` and create `src/detect/manifests/<agent>.toml`. Rules are explicit AND/OR gates over the visible controls in the pane's bottom buffer, never whole-pane text.
2. Capture the real screen with `orbix agent read <pane> --source detection --format text` (add `--format ansi` when styling matters) and check your rule with `orbix agent explain <pane> --json`. Manifests hot-reload: copy the file to `~/.config/orbix/agent-detection/<agent>.toml` and run `orbix server reload-agent-manifests`.
3. Register the agent in `distribution/agent-detection/index.toml` so released clients receive it. `python3 scripts/agent_detection_manifest_check.py --require-all-published` validates the catalog.
4. Add `agents.mdx` (EN, `ja`, `zh-cn`) and, if the agent has lifecycle hooks, the integration assets under `src/integration/`.
5. Test the detection engine with synthetic manifests, not with captured screens of the live CLI.

`distribution/agent-guide.md` explains the model to an agent helping you. The root `AGENTS.md` has the full rules for detection changes.

## Pull requests

### What to expect in review

- **Tests exercise the reported failure.** A bug fix comes with a test that fails without it. Architecture rules (pure render, platform isolation, multiplicative-path performance) are in `AGENTS.md` and enforced by maintenance tests.
- **One problem per pull request.** Keep unrelated cleanup, generated files, and speculative fixes out.
- **Conventional commits.** Use a lowercase conventional commit subject such as `fix: handle pane focus`; preview release notes are generated from them. The `commit-msg` hook checks this.
- **Docs and changelog parity.** User-facing changes update the unreleased docs under `docs/next/` in all three languages. `docs/next/CHANGELOG.md` and the root `CHANGELOG.md` are kept identical by `just release-docs-check` and are curated by maintainers during release preparation, so a normal pull request does not edit them.
- **CI is green.** Run `just ci` before opening and after pushing. Maintainers also run `just check`, which includes Windows cross-compilation on Linux/macOS. Set that up once with `cargo install xwin --locked` and `just setup-windows-cross`; you do not need it for ordinary pull requests.

### Understand your code

Using AI to write code is fine. Submitting code you cannot explain is not: be ready to describe what each change does, how it behaves at the edges, and what the tests prove. Reviewers ask questions to understand and to share context, and you are welcome to push back with a technical reason.

### Commit and title format

Use a lowercase conventional pull request title and commit subject. Allowed types: `feat`, `fix`, `perf`, `docs`, `ci`, `test`, `refactor`, `chore`, `release`.

When the work relates to an issue, put `refs #<issue-number>` in the commit body:

```text
fix: handle pane focus

refs #128
```

Do not use closing keywords such as `fixes`, `closes`, or `resolves`. Orbix closes released issues after the release is published.

Do not add AI co-author lines.

### Architecture rules that keep the codebase fast

These are enforced in review and by `just ui-hot-path-architecture-test`:

- **State is separated from runtime.** `AppState` is pure data. `PaneState` is separate from `PaneRuntime`.
- **Render is pure.** `compute_view()` handles geometry and mutations; `render()` only draws.
- **Platform code is isolated.** OS-specific behavior lives in `src/platform/<os>.rs`; core modules have no `#[cfg(target_os)]`.
- **Work in render, parse, detection, and fanout loops is multiplicative.** If you add work inside a pane-scaled loop, profile with 15 panes and report the scaling delta.
- **The client endpoint contract is frozen.** Do not change published codec fields or enum variants; add a new codec or method name instead.

## What makes a good first contribution

- A typo, a wrong command, or a missing step in the docs, in any language
- A new CLI flag or keybinding that mirrors an existing one
- An agent detection manifest for an agent Orbix does not know yet
- A missing `ja` or `zh-cn` translation or a broken link
- A regression test for a bug you hit
- An issue labelled `good first issue`

When in doubt, open a Discussion or ask on the issue. Someone will point you at the right file.

## Questions

Open a [GitHub Discussion](https://github.com/anubhavg-icpl/orbix/discussions).

## Security

Do not open public issues for vulnerabilities. See [SECURITY.md](SECURITY.md) for private reporting.
