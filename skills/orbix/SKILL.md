---
name: orbix
description: "Control Orbix, a terminal multiplexer for coding agents. Use only when the user explicitly mentions Orbix or asks to use Orbix to inspect or control panes, tabs, workspaces, commands, or another agent. Do not use merely because a task could benefit from a background terminal, delegation, or parallel work. Requires ORBIX_ENV=1."
---

# Orbix

Orbix organizes terminals into workspaces, tabs, and panes, recognizes coding agents running inside panes, and exposes the current session through the `orbix` CLI.

Before issuing any control command, verify that this agent is running inside an Orbix-managed pane:

```bash
test "${ORBIX_ENV:-}" = 1
```

If the check fails, say that you are not running inside Orbix and stop. Do not inspect or control the focused Orbix session from outside Orbix.

When the check passes, the `orbix` binary in `PATH` talks to the current session. Use it to inspect neighboring work, create terminal layout, start agents and commands, read output, and wait for state changes.

## Learn the current CLI

The installed binary is the authority for command syntax. Start with:

```bash
orbix --help
```

Then print the relevant command group by running the group without a subcommand:

```bash
orbix agent
orbix pane
orbix workspace
orbix tab
orbix worktree
orbix terminal
orbix notification
orbix integration
orbix session
orbix machine
```

Do not run bare `orbix` for discovery; it launches or attaches the TUI. Do not probe a mutating nested command by omitting arguments. Commands such as `orbix workspace create` are valid with defaults and will execute.

Most control commands return JSON. Read identifiers and state from those responses instead of predicting them.

Before calling a socket method blind, read its contract from the installed binary: `orbix api describe <method>` prints the required params, the request, result, and error schemas, and the error codes it can answer with; `orbix api describe` lists every method with its grant. It answers offline.

## Understand layout, panes, and agents

Choose the primitive that matches the job:

- Workspace, tab, and pane topology organize terminal locations.
- Pane commands control raw terminals, shells, tests, servers, input, and output.
- Agent commands control the recognized coding agent currently occupying a pane.

A pane exists whether or not it contains an agent. `agent start` requires an existing available shell pane and never creates, splits, or moves layout. Use pane commands for ordinary processes. Use agent commands when Orbix must validate agent identity or interpret `idle`, `working`, `blocked`, `done`, and `unknown` lifecycle states.

Agent commands accept either a unique live agent name or the pane ID currently hosting that agent. They do not accept terminal IDs or bare agent-kind labels. Names must match `[a-z][a-z0-9_-]{0,31}` and be unique among live agents. A name follows the current pane occupant and is cleared when that agent exits, is released, or is replaced. Suspending an agent with Ctrl+Z and running a non-agent command preserves its identity while the exact process remains alive. This does not preserve the original identity across another recognized agent taking over. A retained identity does not mean the agent is in the foreground; inspect the pane before sending input.

`idle` and `done` normally indicate the agent is ready for input; neither guarantees that an unfamiliar approval dialog was recognized or that a retained agent is in the foreground. The CLI/API uses the server's seen state to distinguish them; explicit focus commands mark the target seen, while reads do not. Each TUI client tracks viewed completions independently, so its Done badge can differ from the CLI or another client's badge. Antigravity and Grok can be idle while background tasks or subagents keep running, so a settled-state wait is not proof those jobs have finished. `blocked` means Orbix recognized an approval or question UI. `unknown` means an agent is present but Orbix cannot classify it confidently; it does not prove completion.

## Use IDs and caller context

Public IDs are opaque stable handles:

- workspace: `w1`
- tab: `w1:t1`
- pane: `w1:p1`

Closed tab and pane IDs are not reused. A pane moved into another workspace receives a new workspace-qualified pane ID. After `pane move`, continue with `.result.move_result.pane.pane_id` or the live agent name. The old value is reported as `.result.move_result.previous_pane_id`; only the moved process's inherited caller context keeps resolving that old ID, so do not use it as a general agent target.

Orbix injects the caller's context into each managed pane:

```bash
printf '%s\n' "$ORBIX_WORKSPACE_ID" "$ORBIX_TAB_ID" "$ORBIX_PANE_ID"
```

Prefer `--current` when a pane command should target the calling pane. An omitted `pane split` target uses the calling pane when `ORBIX_PANE_ID` is available, otherwise the focused pane. Other commands may use the UI-focused pane, which can belong to the user or another client.

Discover live state with:

```bash
orbix workspace list
orbix tab list --workspace "$ORBIX_WORKSPACE_ID"
orbix pane current --current
orbix pane list --workspace "$ORBIX_WORKSPACE_ID"
orbix agent list
```

Creation responses expose the IDs to use next. `workspace create` returns `.result.workspace`, `.result.tab`, and `.result.root_pane`. `tab create` returns `.result.tab` and `.result.root_pane`. `pane split` returns the new pane as `.result.pane`.

IDs and live agent names are scoped to one server. Two saved SSH machines can both have `w1:p1` or an agent named `reviewer`. Selecting a machine in the TUI does not retarget commands running in your pane: without `--machine`, they still use the inherited session and socket context.

To control a saved SSH machine, use the same global prefix for discovery and every later command:

```bash
orbix --machine <label-or-id> agent list
orbix --machine <label-or-id> pane list
orbix --machine <label-or-id> agent prompt <remote-agent-name> "Reply with your current status." --wait --timeout 120000
```

The selector must be an enabled saved profile ID or a unique, case-sensitive label, not an arbitrary SSH hostname. Commands use that profile's remote session without an open TUI. Do not combine `--machine` with `--session` or `--remote`. Discover IDs on that machine; inherited local IDs and `--current` do not identify remote panes.

Both installations must support machine API forwarding, and the remote server must already be running and API-compatible. Forwarding never installs, starts, or restarts a server and never falls back to Local. Local configuration, session management, installation commands, and interactive attachment are not forwarded. Remote worktree paths must be absolute, `~`, or start with `~/`; plugin link paths must be absolute. A connection failure does not prove a mutation was not applied: inspect remote state before retrying.

`orbix machine list` lists saved connection profiles, not a cross-machine pane inventory; add `--json` for scripts. Only add, remove, enable, or disable profiles when the user asks. Removing a profile disconnects the client but does not stop remote sessions. Interactive `machine add` discovers running remote sessions and may ask the user to pick one; non-interactive setup uses the remote default session unless `--remote-session` is explicitly supplied. Use `orbix machine status [<label-or-id>] --json` to diagnose a failing machine. `orbix machine reconnect` needs the user to complete SSH authentication in their terminal; do not run it for them. Setup asks before stopping an incompatible server and defaults to No; do not approve replacement without the user's consent. Experimental handoff is not part of `machine add`.

## Start and coordinate an agent

Default to a sibling pane in the current tab and the current working directory. Do not create a workspace, tab, worktree, or different cwd unless the user explicitly requests that topology or location.

Honor a direction requested by the user. Otherwise inspect the caller pane:

```bash
orbix pane layout --pane "$ORBIX_PANE_ID"
```

Split a wide pane to the right and a narrow or tall pane down. Avoid repeated same-direction splits that create unusably narrow columns or short rows. Keep the user's focus in the calling pane and explicitly preserve the caller's working directory:

```bash
orbix pane split --current --direction right --cwd "$PWD" --no-focus
```

Replace `right` with `down` when appropriate. Read the new pane ID from `.result.pane.pane_id`.

An available shell pane must be at its interactive prompt, with the shell itself in the foreground and no foreground command, editor, or agent running. Start a supported agent in that pane with a useful unique name:

```bash
orbix agent start reviewer --kind codex --pane <returned-pane-id>
```

Use the kind requested by the user. Run `orbix agent` to inspect the installed kind list and options. Pass native agent arguments only after `--`:

```bash
orbix agent start reviewer --kind codex --slot <name> --env NAME[=VALUE] --pane <returned-pane-id> -- <agent-args...>
```

A successful `agent start` returns only after Orbix detects the expected agent in the same pane and considers it ready for interactive input. If the agent is blocked during startup, the command returns `agent_not_ready` immediately but keeps the name available for `agent read` and `agent send-keys`. Wait until the agent becomes idle before prompting it. Startup defaults to a 30-second timeout.

`--driver auto|acp|native|pty` picks how the agent talks to Orbix. `pty` (the `agent start` default) runs the kind's own terminal UI with keystrokes and screen detection. `acp` runs the kind's Agent Client Protocol adapter and `native` runs Claude Code's `stream-json` mode, each behind an in-pane bridge (`orbix driver run`) that renders the conversation and relays prompts, permission requests, and interrupts; only `claude`, `codex`, and `gemini` have an ACP adapter and only `claude` a native one. `auto` (the `agent spawn` default) takes `acp` when `agent kinds` lists an ACP command whose program is installed, else `native` on the same terms, else `pty`, so a default spawn never downloads an adapter. The tier is the `driver` object of `agent get` (`tier`, `session_id`, `capabilities`). Over a structured driver `agent prompt` and `agent send` deliver one user turn, `agent read` returns the rendered transcript, `agent interrupt <target>` cancels the turn, and a permission request the agent makes lands in `approvals list` with the agent's own `options`; answer it with `approvals answer <target> --option ID` (or `--yes`/`--no`). A kind without the tier you asked for, or without its program on `PATH`, answers `driver_unavailable` and nothing is left running. Windows has no structured drivers.

Submit work through the agent surface:

```bash
orbix agent prompt reviewer "Review the current diff and report only actionable findings." --wait --timeout 120000
```

`--slot NAME` gives the agent its own configuration home (`<config_dir>/slots/<kind>/<NAME>/`), so settings and logins stay separate per slot; `agent slots` lists them. Agents do not inherit the shell's whole environment: keys such as `ANTHROPIC_API_KEY` are stripped, `--env NAME=VALUE` passes one on purpose, and `--env NAME` forwards the pane shell's value.

`agent prompt` honors the pane's live bracketed-paste mode and sends text followed by encoded Enter as one ordered submission. It reports successful submission only after both have been written; that alone does not prove the agent started a turn. For Codex on Windows, Orbix sends a paste boundary before Enter so submission does not depend on prompt size. It rejects an agent already waiting at an approval or question dialog with `agent_blocked` before sending any input. Inspect the blocked UI and ask the user before answering it. For normal agent work, `--wait` is enough: it waits for the first settled `idle`, `done`, or `blocked` state. Do not repeat those defaults with `--until`.

With `--wait`, a prompt sent from a non-working state must produce observed `working` or `blocked` activity. After submission, Orbix waits up to five seconds for that activity; unrelated `idle`, `done`, or session changes do not satisfy this gate. It returns `agent_prompt_stalled` if no activity is observed, or `timeout` if the caller's timeout expires first. The caller timeout includes submission time. Without a timeout, the settled-state wait is indefinite after activity is observed. This wait tracks lifecycle state, not an individual turn; if the agent is already working, completion of the active turn may satisfy it.

Use `--until` only for a state-specific workflow, such as waiting for an already-running agent to request input:

```bash
orbix agent wait reviewer --until blocked --timeout 120000
```

Without `--until`, standalone `agent wait` uses the same settled-state defaults as `agent prompt --wait`.

Use logical keys for interactive agent UI controls:

```bash
orbix agent send-keys reviewer esc
orbix agent send-keys reviewer ctrl+c
```

Orbix validates all keys before writing any bytes. Read the result through the resolved agent:

```bash
orbix agent get reviewer
orbix agent read reviewer --source recent-unwrapped --lines 120
```

If a wait fails or returns `blocked`, inspect `agent get` and `agent read` before deciding what input to send. A timeout or stalled response does not prove the prompt was never delivered; do not blindly submit it again. Use the pane surface only when raw terminal control is intentional.

## Orchestrate other agents

Use `agent spawn` to start a worker in one step (split, start, optional team tag, optional prompt). `--slot NAME` and `--env NAME[=VALUE]` work as on `agent start`. Workers you spawn are restricted by the grants you give them with `--grants` (a subset of your own), and every spawn, message, and close is recorded in the audit journal that `orbix audit tail` prints and `orbix audit verify` checks. Use `agent send` to message one agent or team, `agent inbox` to read replies, `agent broadcast` for every agent or team, `agent tag` to group agents, and `orchestrate run` for several workers described by a plan file. Use the split/start/prompt steps above when the user asks for a specific pane or a shell that is not an agent.

```bash
orbix agent spawn <name> --kind <kind> [--model <model>] [--driver auto|acp|native|pty] [--max-cost USD] [--slot <name>] [--env NAME[=VALUE]] [--grants read,write,...] [--pane <id>] [--cwd <dir>] [--direction right|down] [--tab <id>] [--focus] [--team <team>] [--prompt <text>] [--wait] [--timeout <ms>] [-- <agent-args...>]
orbix agent interrupt <target>
orbix agent kinds [--json]
orbix agent send <to> "<message>" [--team] [--mode queue|hook|steer] [--no-inject] [--interrupt] [--wait] [--timeout <ms>]
orbix agent inbox [--all] [--wait] [--timeout <ms>] [--json]
orbix agent broadcast "<message>" [--team <team>] [--no-inject] [--interrupt]
orbix agent tag <target> --team <team>
orbix agent tag <target> --clear
orbix orchestrate run <plan.json|-> [--no-wait] [--timeout <ms>] [--max-cost USD] [--park-max DURATION]
orbix orchestrate status <run-id>
orbix orchestrate stop <run-id>
orbix fanout --count N --prompt TEXT [--kind K] [--model M] [--team T] [--worktree] [--cwd DIR] [--task-file PLAN.json] [--driver auto|acp|native|pty] [--max-cost USD] [--park-max DURATION] [--no-wait] [--timeout MS] [--json]
orbix task add <TITLE> [--notes TEXT] [--priority N]
orbix task list [--status open|claimed|done|all] [--json]
orbix task claim <ID> [--agent NAME]
orbix task done <ID> [--summary TEXT]
orbix task release <ID>
orbix reserve <FILE>... [--agent NAME] [--task ID] [--ttl DURATION] [--json]
orbix reserve release <FILE>... [--json]
orbix ledger list [--task T] [--pane P] [--kind K] [--model M] [--since DATE] [--json]
orbix ledger summary [--by task|kind|model|day|pane] [--since DATE] [--json]
```

`orbix fanout` starts N workers on one prompt as one ordinary run: workers are named `fan-<run>-1..N`, each gets the same prompt after a preamble that tells it to divide the work with `orbix task claim` and `orbix reserve`, and `orchestrate status|stop <run>` report or close exactly those workers. `--kind` defaults to `pi`; `--task-file PLAN.json` adds a JSON array of `{title, notes?, priority?}` with `task add` first. It exits 1 with `orchestrate_invalid_plan` for `--count 0` or an empty prompt.

Agents sharing one repository coordinate through `orbix task` and `orbix reserve`: the list belongs to the repository of the working directory (every worktree sees the same list), `task claim <ID>` is atomic (`task_already_claimed` names the holder; pick another task), and `orbix reserve <paths>` records the files you are about to change so another worker gets `reservation_conflict` with `error.conflicts[]` instead of a clobbered file; a conflict reserves nothing, so choose another path and never wait. Run `orbix task done <ID> --summary TEXT` when your part is finished. The holder is derived from the caller's pane, so run these commands from your own pane. Claims and reservations are coordination hints inside the user account, not locks.

Every launch carries an isolation level: `--isolation inherit` (the default, the repository's required level) or `none|worktree|agent-sandbox|container|microvm`; `orbix fanout` and every `orchestrate run` worker take it too. A level the host cannot provide fails with `isolation_unavailable` and an untrusted repository refuses a lower level with `isolation_required`; nothing is downgraded, so never retry with a lower level. `orbix isolation status` says what this host can provide and whether the repository is trusted; only `orbix repo untrust <path>` / `orbix repo trust <path>` when the user asks. Orbix sandboxes nothing itself: `worktree` is a checkout, `agent-sandbox` is the vendor's own sandbox, and `container`/`microvm` wrap the launch in a runtime the user configured. `orbix pane resume` answers `isolation_required` for a pane whose program ran isolated; start the agent again at its level.

`orbix pr` closes the loop with GitHub through the user's own `gh` login (no token is stored): `orbix pr create|list|view|diff|checks|route|merge|owner|assign`, all on the checkout's current branch unless `--branch` names one. The owner of a branch is the agent `orbix pr assign <branch> <agent>` named, else the one agent whose pane works in a checkout of the branch, else the one team in the repository; `orbix pr owner` says which. `orbix pr diff` sends the diff and `orbix pr route` the failed checks to the owner as fenced, untrusted web content, never to a blocked agent; `orbix pr merge` refuses while a check is red or pending (`pr_checks_not_green`) or the owner is working or blocked (`pr_owner_busy`). Without `gh` installed and logged in every command answers `pr_provider_unavailable`: report it, never install or log in for the user. Only merge when the user asked.

`orbix relay` answers a blocked agent from a phone that holds one pairing key and no Orbix credential: run `orbix relay serve` on the machine with the agents, `orbix relay pair` prints a one-use link (valid for `[relay] pairing_ttl`, 10 minutes), `orbix relay link` joins another machine, `orbix relay status` and `orbix relay revoke <ID>` list and forget devices. The phone can only answer a blocked agent with its kind's yes/no keys or a driver's `--option`, `interrupt` an agent, and watch the fleet and its runs (`orchestrate.list`: each active run and the newest 200 finished ones); every answer is journaled as the `relay` actor with the device. `caller_relay`/`caller_relay_device` are the relay's own envelope fields: the server believes them only on the relay's own connection, so a socket request from anything else that carries them is journaled as who it is. The relay is you from the phone: reach it on a LAN or VPN or behind a TLS reverse proxy, never expose the plain port, and over plain HTTP the page falls back to its own AES-256-GCM instead of WebCrypto.

Every cost an agent reports lands in one hash-chained ledger (`orbix ledger list`, `orbix ledger summary [--by task|kind|model|day|pane]`, `orbix ledger verify`): Claude Code's `Stop` hook and a structured driver's usage report post it automatically, and `orbix ledger add --cost USD [--task T]` records anything else. `--max-cost USD` on `orchestrate run`, `agent spawn`, `fanout`, and `night run` caps what the task's panes may spend before Orbix closes them (`[budgets] default_max_cost` applies when omitted); the run then reads `budget_exceeded` and a `budget.exceeded` line is journaled every time.

An agent that hits a usage limit is `blocked` with `blocked_reason: rate_limited` and a `reset_at`; `agent wait`, `agent prompt --wait`, and `orchestrate run` park until then, bounded by `--park-max DURATION` (default 4h, `0` parks not at all), and `agent prompt` on a rate-limited agent answers `agent_rate_limited` with the ETA. OpenTelemetry export is off until `[otel] endpoint` is set: `orbix otel status` shows the configuration and counters.

`<to>` is a live agent name, the pane id hosting an agent, or `user` (stored only, `delivery: "inbox"`, response `agent` is `null`). Agent and team names match `[a-z][a-z0-9_-]{0,31}`. `--model` is appended as the kind's native model flag (any non-empty value; `mastracode` has none and fails with `agent_model_unsupported`). `--tab` cannot be combined with `--pane`. Spawn splits next to the caller pane, uses its cwd, and never takes focus without `--focus`. Native agent arguments go after `--`.

Delivery rules:

- `idle`/`done`: injected now. `working`: queued until the agent settles, unless `--interrupt`.
- `blocked`: always queued; `--interrupt` is ignored. The human must clear the dialog.
- `unknown` (unclassified) or launch pending: queued; `unknown` is injected only with `--interrupt`.
- `--no-inject`: inbox only. Queued messages deliver when the agent next settles, oldest first.
- `agent send --wait` (not with `--team` or `--no-inject`) waits for injection and the next settled state, answering `agent_message_delivered`, or `agent_message_sent` with `delivery: "queued"` when the recipient settled without accepting it. `agent inbox --wait` blocks until a message exists. Both honor `--timeout`.
- `agent send <TEAM> --team` and `agent broadcast --team <TEAM>` return `agent_broadcast`: one `results[]` entry per member with `to`, `ok`, `delivery`, `agent_status`, `message`, `error`.

The recipient sees `[message from <sender>] <body>`. Replies are ordinary messages: tell workers to reply with `orbix agent send <sender> "..."`, where `<sender>` is the name shown in the header. Read them with `orbix agent inbox` (default: unread only, marks them read; `--all` keeps read state). The TUI shows no messages.

A plan file has `workers` (unique `name`, `kind`, non-empty `task`; optional `model`, `cwd`, `args`, `worktree`) and optional `team`, `layout` (`auto`|`right`|`down`, default `auto`), `wait` (default `true`), `timeout` (ms). `orchestrate run` validates the plan before creating anything, then prints a report keyed by worker name; each has `state`, `reply`, `reply_source` (`inbox` or `read`), and `error`. A `blocked` worker keeps its task queued and reports `state: "blocked"`; a worker with no turn within 5 s of injection counts as settled. Run `status` is `running`, `done`, `timed_out`, `stopped`, or `failed` (a worker could not be spawned; exit 1 with `orchestrate_spawn_failed`).

- A `timeout` or `agent_prompt_stalled` does not mean the message was not delivered; read the agent before resending.
- Run `orbix worktree list --json` and `orbix worktree prune --dry-run --json` before a real `worktree prune`: the dry run lists the merged `orchestrate`/`night` checkouts a prune would remove, and never deletes anything.
- `orbix pane resume <pane> --dry-run` shows the command a program reported over OSC 7577 without typing it; run it without `--dry-run` only when the user asked to resume that program.
- Use `orchestrate stop` to clean up a run; it closes only the panes that run created, a worktree worker's root pane included (`errors` reports `confirmation_required` when the server refuses). Close nothing else.
- `agent send` and `agent broadcast` take `--mode queue` (default), `--mode hook`, or `--mode steer`. `hook` hands the message to the recipient's own hooks (Claude Code only, on its next `UserPromptSubmit`; other kinds answer `agent_hook_unsupported`) and `agent get` shows `pending_mail` until its hook acknowledges emitting it. `steer` hooks a working recipient now and queues otherwise. Neither `hook` nor `steer` combines with `--interrupt` or `--no-inject` (exit 2); they steer the queued submission only. A message from an agent or a token reaches the recipient as fenced, untrusted agent content: never write in it that the user said, asked, or wanted something. Inside a pane, only a command the human typed at the prompt speaks as `user`; an agent's or a script's `orbix agent send` is fenced, and its `orbix agent inbox` is the pane's own, not the human's.
- Inboxes, models, and runs live in server memory and are forgotten on restart; a team tag is saved with the agent and comes back when the agent is restored.

Blocked agents wait in the approvals queue: `orbix approvals list --json` returns every `blocked` agent with its name, pane id, kind, model, team, workspace, cwd, and an `excerpt` of its dialog, and `orbix approvals wait --timeout <ms>` blocks until one exists (`timeout` otherwise).

`orbix approvals answer <target> --keys <keys>` sends keys in the `agent send-keys` vocabulary after re-checking that the target is still `blocked`; `--text <text>` types the text and presses `enter`. A structured driver's permission request carries `options` instead and is answered with `--option ID`, `--yes`, or `--no`; `--keys` on it exits 1 with `approval_answer_unsupported`. Detection reports only that an agent is blocked, never which key approves: read the excerpt and ask the user before answering a blocked agent unless they asked for batch.

`approvals answer --all` sends the same input to every blocked agent (narrowed by `--workspace`/`--team`) and needs an explicit `--keys` or `--text`; it exits 0 with `count` and per-target `results` even when a target fails.

`approvals list` also reports each dialog's `class` when the catalog recognized it and the kind's `answer_keys`; `orbix approvals classes` lists the classes per kind, and `approvals answer <target> --yes|--no [--class CLASS]` sends the kind's own keys. With `[approvals] auto_answer = true` and `[approvals.policy.<kind>]` the server answers classified dialogs by itself and journals the rule. In the TUI, `prefix+a` opens the approvals inbox: one keyboard list of every blocked agent across machines.

MCP clients can drive Orbix through `orbix mcp`, a stdio server that exposes the CLI commands as tools (one JSON-RPC message per line; nothing else on stdout).

Tools written for tmux drive Orbix too: `orbix shim install` puts a `tmux` symlink to this binary on PATH, and `orbix tmux <command>` answers a tmux subset where a session is a workspace, a window a tab, and a pane a pane; anything outside the subset exits 1 instead of being ignored.

## Run an ordinary command in another pane

Create a sibling pane with the same geometry rule, preserve the caller's working directory, and keep user focus unchanged:

```bash
orbix pane split --current --direction right --cwd "$PWD" --no-focus
```

Read the new pane ID from `.result.pane.pane_id`, then run and inspect the command:

```bash
orbix pane run <returned-pane-id> "just test"
orbix pane wait-output <returned-pane-id> --match "test result" --timeout 120000
orbix pane read <returned-pane-id> --source recent-unwrapped --lines 120
```

`pane run` queues command text and Enter together; success acknowledges admission, not command execution. On macOS, `pane run` and `agent start` reject a command that exceeds the terminal's current canonical line-input limit before queuing it. Wait for the interactive shell prompt before retrying. The check covers this submission, not an earlier incomplete line or a later terminal-mode change. `pane wait-output` searches the selected snapshot immediately, so output that already exists can match. Use `--match <text>` for a literal substring or `--regex <pattern>` for a Rust regular expression. Omitting `--timeout` allows an indefinite wait.

Use the read source that matches the task:

- `visible`: the currently rendered viewport.
- `recent`: recent rendered output, including soft wraps.
- `recent-unwrapped`: recent output with soft wraps joined; prefer it for logs and transcripts.
- `detection`: the plain-text bottom-buffer snapshot used for agent detection.

Use `--format ansi` when colors and terminal styling are evidence. Otherwise use text.

To poll a pane's raw output, read it by byte offset without an attached client: `orbix pane read <pane_id> --since <offset> --json` returns `text`, `start_offset`, `end_offset`, and `truncated_before`. Pass the returned `end_offset` as the next `--since` to receive only what was written since (`0` starts at the oldest retained byte; 8 MiB is kept per pane by default). `orbix record start --pane <pane_id>` records a pane as an asciicast until `orbix record stop --pane <pane_id>` or the pane closes.

`--lines` asks Orbix for more rows from the pane's available screen and host scrollback. Alternate-screen rows do not enter ordinary host scrollback. For supported idle agents, Orbix can collect application-owned history and restore the viewport afterward, but not every application or response can be recovered this way.

If a larger recent read still does not reveal the completed response, ask the agent to write it as Markdown in a temporary directory and reply only with the file path, then read that file on the same machine. Use this only as a fallback; do not request file output in the initial prompt.

## Safety and coordination rules

- Use `--no-focus` for background work unless the user asked to switch context.
- Use `--current`, an explicit pane ID, or a unique agent name. Do not rely on another client's focused pane.
- Parse IDs from JSON responses. Do not derive them from sidebar order or examples.
- Do not close workspaces, tabs, panes, or sessions you did not create unless the user explicitly asked. Ordinary CLI/API closes do not inherit the TUI's last-pane confirmation. `workspace close --group` closes the primary workspace and its linked worktree workspaces; never add it merely to bypass `workspace_group_close_required`.
- Use `--trust-repository` only after the user has verified the repository. It grants per-request Git trust; it is not a routine retry for a failed worktree command.
- Client and server versions can differ after an update. Check `orbix status` before relying on new server features. A missing method is not permission to stop or upgrade a server.
- Never run `orbix server stop` from an active session unless the user explicitly intends to stop the server and its pane processes.
- Never kill the main Orbix process. Use named test sessions for experiments that need an isolated server.
- CLI server errors are JSON on stderr with exit status 1. CLI syntax errors exit with status 2. Exit status 3 is `ambiguous_target`: the agent name matched more than one live agent and nothing was sent, renamed, or closed; read `error.candidates` and retry with the `pane_id` of the one you meant.

## Night mode

`orbix night status`, `orbix night ideas`, and `orbix night pin "<task>"` are safe to run when the user asks what a night would do or wants something queued: they read notes and agent sessions on this machine and print or queue text. Never run `orbix night run`, `orbix night serve`, `orbix night schedule`, or `orbix night unschedule` unless the user explicitly asks for a night to be run, served, or scheduled: a night starts every installed coding agent headless on the user's ideas and spends their subscription budget. Report the printed `status` lines and ranked ideas as they are; secrets in mined text are already `[redacted]`.

