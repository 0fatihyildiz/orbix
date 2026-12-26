# Changelog

## Unreleased

### Added
- **Agent orchestration**: a lead agent can start workers with `orbix agent spawn <name> --kind <kind> --model <model> [--team <team>] [--prompt <text>]`, select a model from `orbix agent kinds`, exchange messages through per-agent inboxes (`orbix agent send`, `agent inbox`, `agent broadcast`, `agent tag --team`), and run a declarative plan with `orbix orchestrate run|status|stop`. Messages are injected only when the recipient is settled and are never auto-injected into a `blocked` agent.
- **Night mode (`orbix night`)**: spend leftover coding-agent budget on your own ideas while you sleep. Mines notes, agent sessions, repositories, and GitHub issues for ideas with secrets redacted, lets an agent pick and grill work into `SPEC.md`, then runs every installed coding agent headless in parallel within its usage limits, handing a task over through `NOTES.md` when an agent hits its limit, and writes a morning `REPORT.md` with a `events.jsonl` log. `status`, `ideas`, `pin`, `queue`, `run`, `report`, `replay`, `serve` (127.0.0.1 only), and `schedule`/`unschedule`, configured through the `[night]` table.
- **Security and trust pack**: a rewritten `SECURITY.md` with private vulnerability reporting and a threat model, a [Security](https://github.com/anubhavg-icpl/orbix/blob/master/docs/next/website/src/content/docs/security.mdx) docs page, a [Contributor Covenant code of conduct](CODE_OF_CONDUCT.md), and a [verify a release](https://github.com/anubhavg-icpl/orbix/blob/master/docs/next/website/src/content/docs/release-integrity.mdx) guide. Release builds now attach build-provenance attestations and a CycloneDX SBOM to each artifact.
- **MCP server (`orbix mcp`)**: serves the Orbix CLI as tools to any MCP client over stdio (one JSON-RPC message per line, no network listener). Tool calls run one at a time against the session selected by `ORBIX_SESSION` and `ORBIX_SOCKET_PATH`, or against a saved machine with `orbix --machine <label> mcp`.
- **Approvals queue (`orbix approvals`)**: `approvals list`, `approvals wait --timeout <ms>`, and `approvals answer <target> --keys <keys>|--text <text>` (or `--all`, narrowed by `--workspace`/`--team`) list every `blocked` agent with an excerpt of its dialog and answer it from one place. There is no default answer: detection reports only that an agent is blocked.
- **Roadmap**: a published `ROADMAP.md` that records what shipped in v1.0.0, what is in progress, and the next waves.

### Changed
- **Contributing guide**: rewritten around a quick start, how to add a new agent kind or a translated docs page, and what to expect in review.

## [1.0.0] - 2026-12-25

Initial stable release of **Orbix** — terminal workspace runtime and native GPUI desktop environment for AI coding agents.

### Added
- **Terminal agent workspace runtime (`orbix`)**: persistent server/client multiplexer powered by `libghostty-vt` with workspace, tab, BSP split, and popup pane management, mouse-first TUI controls, Kitty graphics pass-through, and JSON CLI/socket automation.
- **Agent state detection and hooks**: decoupled bottom-buffer screen detection and lifecycle integration hooks for coding agents (`working`, `blocked`, `idle`), sub-agent blocker tracking, and instant blocked-pane jump navigation.
- **Bloodhound Red brand and theme system**: visceral Bloodhound Red (`bloodhound` / `bloodhound-light`) default themes across the TUI, native desktop app, icons, macOS DMG installer, Windows resources, and Unix installer, plus the 1080p60 Cinetic Studio launch film (`assets/orbix-launch.mp4`).
- **Native GPUI desktop app (`orbix-app`) & remote mesh (`orbix-core`)**: scriptable QuickJS mod runtime, multi-machine SSH/relay terminal sessions, worktree management, file and git diff panels, and first-class `.blood` / `blood` / `bgrep` program recognition.
- **Blood (`anomalyco/blood`) verification & native plugin (`orbix.blood`)**: formal exhaustive BFS state-machine verification and shrinking property tests in `blood/orbix-verify/`, plus the native zero-GC `plugins/orbix-blood/` workflow plugin (`triage`, `focus-blocked`, `scan-logs`, `pulse`, and `worktree.created` event journaling).
