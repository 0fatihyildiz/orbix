# roadmap

Orbix is young: one stable release, a small contributor base, and a lot of surface still to build. This file says where the project is headed, what already works, and what comes next. It is a direction, not a schedule.

## vision

Orbix is the terminal runtime and orchestrator any coding agent can drive. One Rust binary owns the terminals, knows what each agent in each pane is doing, and exposes all of it through a CLI and a socket API that a human, a script, or another agent can call. It runs on Linux, macOS, and Windows, works over plain SSH, and keeps everything local: no account, no hosted service, no vendor chosen for you. Agents stay the ones you already run; Orbix only owns their terminals and carries their messages.

## shipped (v1.0.0)

- **terminal workspace manager** — workspaces, tabs, and panes in a mouse-first TUI with tmux-style prefix keys: [quick start](docs/next/website/src/content/docs/quick-start.mdx), [concepts](docs/next/website/src/content/docs/concepts.mdx)
- **headless server and detach** — a background server keeps terminals running when the client or SSH connection drops, restores the saved layout after a restart, and can resume supported agent sessions: [session state](docs/next/website/src/content/docs/session-state.mdx)
- **agent detection per pane** — every pane is marked `idle`, `working`, or `blocked`, with notifications when an agent finishes or needs you: [agents](docs/next/website/src/content/docs/agents.mdx)
- **agent integrations** — per-agent integrations that report state and resume commands from the agent itself: [integrations](docs/next/website/src/content/docs/integrations.mdx)
- **CLI and socket API** — JSON responses for controlling panes, agents, worktrees, and sessions from scripts and agents, with a published schema: [socket API](docs/next/website/src/content/docs/socket-api.mdx), [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx)
- **built-in skill** — `orbix --skill` prints the release-matched skill that teaches an agent to drive Orbix from inside a pane: [agent skill](docs/next/website/src/content/docs/agent-skill.mdx)
- **worktrees** — `worktree create|open|remove` turns a Git worktree checkout into a grouped workspace: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#worktrees)
- **ssh machines** — saved remote machines in one window, with a combined agent list and `--machine` on most commands: [connecting machines](docs/next/website/src/content/docs/connecting-machines.mdx)
- **desktop app** — `orbix-app`, a native desktop client for the same terminals and agents: [`orbix-app/`](orbix-app/README.md)
- **headless core** — `orbix-core` (`oc`), the runtime without a UI for agents, scripts, and your own apps: [`orbix-core/`](orbix-core/README.md)
- **plugins** — manifest-declared actions, event hooks, and panes installed from a GitHub repository: [plugins](docs/next/website/src/content/docs/plugins.mdx)
- **native Windows** — ConPTY-based support, generally available with documented gaps: [Windows support](docs/next/website/src/content/docs/windows-beta.mdx)

## shipped in the next release

These are on `master` and ship with the next release; preview builds already carry them.

- **agent orchestration** — `agent kinds` with per-kind model flags and `--model` passthrough, one-step `agent spawn`, `agent send|inbox|broadcast` (an agent-to-agent mailbox that delivers only when the recipient has settled and never auto-injects into a `blocked` agent), teams as routing tags, and `orchestrate run|status|stop` for declarative JSON plans with per-worker worktrees and a collected report: [agent orchestration](docs/next/website/src/content/docs/orchestration.mdx)
- **approvals queue** — `orbix approvals list|wait|answer` lists every `blocked` agent with an excerpt of its dialog and answers it with explicit keys or text, one target or `--all`: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#agents)
- **`orbix mcp` server** — a stdio MCP server that exposes the CLI as tools, so any MCP client can drive Orbix instead of typing: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#mcp-server)
- **night mode** — `orbix night status|ideas|run|pin|queue|report|replay|serve|schedule`: quota-aware overnight building that works only from pinned ideas, only on branches, and inside budgets: [night mode](docs/next/website/src/content/docs/night.mdx)
- **trust pack** — `SECURITY.md`, attested and SBOM-carrying releases, and a release-integrity guide: [security](docs/next/website/src/content/docs/security.mdx), [verify a release](docs/next/website/src/content/docs/release-integrity.mdx)
- **per-pane grants and scoped tokens** — every pane carries a grant set (`read`, `write`, `spawn`, `orchestrate`, `manage`), every api method needs exactly one, and `agent spawn --grants` starts a worker with a subset of its caller's grants; `orbix token create|list|revoke` issues scoped bearer tokens sent as `ORBIX_TOKEN`: [security](docs/next/website/src/content/docs/security.mdx)
- **audit journal** — a hash-chained record of every spawn, message, approval, and close, with secrets masked before they are written; `orbix audit tail|status|verify`, and `verify` fails after any single-byte edit
- **identity slots and env allow-list** — `agent start|spawn --slot NAME` gives an agent its own configuration home (`agent slots` lists them), and started agents get an allow-listed environment instead of the pane shell's: keys are stripped, `--env` and the `[agents]` config pass variables on purpose: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#agents)
- **worktree lifecycle** — Orbix records who created each worktree and caps automation checkouts; `worktree list` reports them and `worktree prune [--dry-run]` removes merged `orchestrate`/`night` checkouts only
- **program resume (OSC 7577)** — panes capture the resume command a program reports, and `pane resume [--dry-run] [--trust-program]` types it back once the pane is at its shell prompt: [socket API](docs/next/website/src/content/docs/socket-api.mdx)
- **agent-facing contract** — `orbix api describe <method>` prints a method's grant, required params, request, result, and error schemas from the binary, offline; an ambiguous agent name exits 3 with one `candidates` entry per pane and changes nothing: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#exit-codes-and-targets)
- **durable teams and the tmux shim** — a team tag is saved with the agent and comes back after a restart; `orbix shim install` puts a `tmux` symlink to Orbix on PATH and `orbix tmux` answers the tmux subset (sessions are workspaces, windows are tabs), refusing anything else with exit 1: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#tmux-compatibility)
- **scrollback by bytes, offset capture, recording** — a byte-addressed ring per pane (`[scrollback] max_bytes`), `pane read <pane> --since <offset>` with `end_offset` as the cursor for the next read and no client attached, and `orbix record start|stop|status` writing asciinema v2 casts: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx)
- **input and PTY hardening** — `ctrl+a` as the default prefix inside tmux, `orbix pane mouse <pane> on|off|auto`, a clean reset after a full-screen app dies, and a conformance test that proves the default keymap has no Ctrl-letter, Shift+Enter, or Ctrl+J conflicts
- **published performance numbers** — a performance page refreshed each stable release with the hardware it was measured on; `just bench-publish` writes it from render scaling, API latency, and idle CPU measurements: [performance](docs/next/website/src/content/docs/performance.mdx)
- **approvals inbox and per-kind policy** — `prefix+a` opens one keyboard list of every approval and question across all sessions and machines, answered with one key; `approvals classes` names a dialog's class, `--yes`/`--no` answer with the kind's own keys, and `[approvals.policy.<kind>]` repeats an answer over a class with one ledger line each: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#agents)
- **hook-delivered mail with untrusted-content fencing** — `agent send --mode hook|steer` delivers through the recipient's own hooks (Claude Code; Windows and other kinds answer `agent_hook_unsupported`), marked as untrusted input, with steer-versus-queue choice; only a command typed at a pane's prompt speaks as the human, everything else a pane runs is fenced as an unnamed agent: [security](docs/next/website/src/content/docs/security.mdx)
- **structured drivers** — `agent start|spawn --driver auto|acp|native|pty` negotiates ACP, then the native protocol, then the terminal, and records the tier on the agent; prompts, `agent interrupt`, programmatic approvals (`approvals answer --option`), and session resume run over the bridge. Limits: only Claude Code, Codex, and Gemini have ACP adapters plus Claude's native stream-json, an npx-backed adapter counts only once its package is installed, and Windows has no driver bridge: [agents](docs/next/website/src/content/docs/agents.mdx#structured-drivers)
- **cost ledger, budgets, back-off, OTel export** — `orbix ledger` reads one hash-chained file of what agents reported; `--max-cost` stops a run, an agent, or a night once it is passed and journals `budget.exceeded` every time; a rate-limited agent parks until its `reset_at` with `--park-max`. Limits: amounts are what agents report, not bills; OTel export needs `curl` on the server's `PATH`, is off until `[otel] endpoint` is set, and the Claude `SubagentStop` hook is not registered by the installer: [CLI reference](docs/next/website/src/content/docs/cli-reference.mdx#cost-ledger-and-opentelemetry-export)
- **fan-out, shared task list, file reservations** — `orbix fanout --count N` launches N workers on one prompt as one run that `orchestrate stop` closes exactly; `orbix task` and `orbix reserve` divide the work with atomic claims and conflict reports instead of clobbered files. Limits: claims and reservations are coordination hints inside the user account, not locks: [agent orchestration](docs/next/website/src/content/docs/orchestration.mdx#claims-and-reservations)
- **isolation profiles and repo trust** — every launch carries a level (`--isolation inherit|none|worktree|agent-sandbox|container|microvm`, also on `orchestrate run` workers and `orbix fanout`), a host that cannot provide a level refuses with `isolation_unavailable`, an untrusted repository forces its required level (`orbix repo trust|untrust`), a restored agent resumes at its saved level or not at all, and `orbix pane resume` refuses an isolated pane. Limits: Orbix sandboxes nothing itself — `worktree` is a checkout, `agent-sandbox` is the vendor's sandbox: [isolation](docs/next/website/src/content/docs/isolation.mdx)
- **container and microVM profiles** — `[isolation.container]` wraps a launch in `docker`/`podman` with labels, a mounted repository, and no network by default; `[isolation.microvm]` hands the same arguments to a launcher; a pane close, `orchestrate stop`, a budget stop, or a restart's garbage pass removes the container and journals it. Limits: `docker` or `podman` must be installed and answering, a microVM needs a launcher you supply, and a structured driver cannot run inside a profile: [isolation](docs/next/website/src/content/docs/isolation.mdx)
- **pull request flow** — `orbix pr create|checks|diff|route|merge|owner|assign` reaches GitHub only through the user's own `gh` login, sends a branch's diff and its red checks to the agent that owns the branch as fenced web content (never into a blocked agent), and merges once green with the owner settled. Limits: GitHub only, through `gh`; without it every command that reaches GitHub answers `pr_provider_unavailable` (`pr owner` and `pr assign` read local state and never call `gh`); it hosts nothing and stores no token: [pull requests](docs/next/website/src/content/docs/pull-requests.mdx)
- **relay and mobile approvals** — `orbix relay serve|pair|link|status|revoke` is a self-hosted relay: a phone opens a one-use pairing link, holds one key and no Orbix credential, sees every machine's agents with the blocked ones first and the active and recent runs (`orchestrate.list`), and answers, declines, or interrupts over end-to-end encrypted envelopes; every answer is journaled as the `relay` actor with the device. Limits: the relay is the user on its host, so the encryption protects the path and the phone, not the host; plain HTTP uses the page's own cryptography and still wants a TLS reverse proxy on a LAN or a VPN across the internet; the `relay` journal label is believed only from the relay process on platforms that can name a socket's peer (Windows journals it as the user); a run history is the active runs plus the newest 200 finished ones, in memory for the server's lifetime: [relay and mobile approvals](docs/next/website/src/content/docs/relay.mdx)

## in progress

None of this is released. Names and shapes may change before they ship.

Nothing at the moment.

## next: hardening

Everything the second wave planned has shipped, so no feature work is queued: what follows is hardening of what exists, and every item below is a limit the *shipped* list states. Sizes: **S** small, **M** medium, **L** large. Order is the intended order; items with no dependency on another item can land in parallel.

| item | what it gives you | done when | size |
| --- | --- | --- | --- |
| Windows driver bridge | the structured driver tier on Windows, where there is no bridge today and every agent runs over the terminal | an ACP agent starts with `--driver acp` on Windows and answers prompts and approvals over the bridge | L |
| relay with TLS of its own | WebCrypto and a page that cannot be replaced on the wire without a reverse proxy in front | `orbix relay serve` terminates TLS from a certificate the user gives it | M |
| export without `curl` | OTLP/JSON export on a host that has no `curl` on the server's `PATH` | `orbix otel status` reports `enabled: true` without `curl` installed | S |
| more ACP adapters and the `SubagentStop` hook | the structured driver tier and full cost capture for more agents | one more agent kind drives over ACP, and Claude Code sub-agent costs land in the ledger | M |
| run history across restarts | `orchestrate.list` shows runs from before a server restart, not only the active ones and the newest 200 finished ones in memory | a restart keeps the newest finished runs and their reports | S |
| a real dashboard | a fleet view on a desktop screen, built on the relay's encrypted state rather than a phone page | a browser on a laptop shows the same fleet the phone does, over the same pairing | M |

## non-goals

- **no sandboxing of agents.** Orbix owns terminals, not processes. A worktree is not a sandbox, and Orbix does not pretend it is. Isolation comes from the agent's own sandbox or from the container profiles above.
- **no telemetry by default.** A fresh install makes no outbound calls other than checking for updates. Exporting usage data will always be something you turn on.
- **no hosted service required.** Everything works against a local or SSH-reachable machine. The relay is self-hosted.
- **no vendor lock-in.** Orbix does not wrap or replace agents, stores nothing in a proprietary format, and integrates through open protocols rather than a private one.
- **not a wrapper around someone else's automation.** Night mode builds only from ideas you pinned, and it never commits to your primary checkout.
- **no dates.** This roadmap has no deadlines on purpose. Items move when they are ready.

## how to influence the roadmap

- Open a [Discussion](https://github.com/anubhavg-icpl/orbix/discussions) for ideas, use cases, and changes of direction. This is where roadmap items start.
- File an [Issue](https://github.com/anubhavg-icpl/orbix/issues) for reproducible bugs. Bugs skip the queue.
- Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. Features need a discussion and maintainer approval first.

A good proposal states the problem and why it matters, names the agents and OSes it affects, says what "working" looks like in one sentence, and notes what it should *not* do. Proposals that fit a non-goal above will be declined politely.

---

this roadmap is a living document, updated with each release.
