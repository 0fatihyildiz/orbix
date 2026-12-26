# Security policy

## Supported versions

Orbix is released as a single stable line from this repository. Security fixes ship in the next stable release and in the next preview build cut from `master` afterwards.

| Version | Supported |
| --- | --- |
| Latest stable release (`v1.0.0` and later) | yes |
| Preview builds (`preview-*` tags) | fixes land in the next preview; no backport |
| Older stable releases | no; upgrade to the latest stable |

## Reporting a vulnerability

Report privately at **https://github.com/anubhavg-icpl/orbix/security/advisories/new**. Please do not open a public issue.

Include the affected version and platform, the steps to reproduce, and the impact you observed. A proof of concept is welcome. Encrypt it or attach it only if it would damage someone by accident.

Response targets:

- acknowledgement within **3 business days**
- a fix or a published advisory within **30 days** of confirmation

If a fix needs more time, the maintainer will say so on the advisory and agree on a disclosure date with you. Coordinated disclosure is the default; you will be credited in the release notes unless you prefer otherwise.

## Scope

In scope:

- Orbix at the repository root: the `orbix` server, CLI, TUI, and socket API
- `orbix-core`, `orbix-app`, and the bundled plugins and integrations in this repository
- The release pipeline (`.github/workflows`), `distribution/*.json`, and the published artifacts
- The documentation, when incorrect instructions lead to an insecure setup

Out of scope:

- What a coding agent does with the permissions you give it. Orbix runs your agent; it does not sandbox it.
- Vulnerabilities in dependencies with no Orbix-specific exposure. Report those upstream; a report here is still welcome when it affects Orbix users.
- Social engineering, phishing, or compromised user accounts.
- Reports that require unrestricted access to the user's own account or files.

## Threat model

Orbix's security boundary is the operating-system user account. Everything that runs as that user is inside it. Within that boundary, these properties hold and are checked by the code:

### The API socket is keystroke access

The local socket API can send input to every pane, including panes running an agent with approval prompts. A client that can open the socket can type into your terminals.

- On Linux and macOS the API socket is created with mode `0600` immediately after bind, and the server removes it on shutdown only if the file is still its own.
- On Windows the named pipe gets a DACL at creation that grants access to the current user only, plus a mandatory integrity label that denies lower-integrity clients. An elevated server therefore rejects unelevated clients unless you opt in with `orbix server --allow-unelevated-clients` or `server.allow_unelevated_clients`.
- `ORBIX_SOCKET_PATH` can move the socket; it does not relax the permissions.

Never run one Orbix server for multiple users. Each user should run their own server, as with `tmux` or `ssh`.

### Prompts and agent input are untrusted text

Agents read repositories, notes, web pages, and messages from other agents. Any of those can carry instructions that an agent mistakes for its operator's. Orbix does not inspect prompt text.

- `agent.prompt` and `agent.prompt --wait` refuse to send to an agent whose state is `blocked`, returning `agent_blocked`, because a prompt then would land on an approval dialog. Other input paths such as `agent.send_keys` do not check agent state.
- Agent state is an observation, not an authorization. A misread `idle` does not mean the agent is waiting for you; inspect the pane before you send more.
- Treat text an agent produces, and text that reaches an agent through another agent, as content, not commands.

### Repository trust is explicit

Git refuses to operate in a repository owned by another user. Orbix honors that: the `orbix worktree` commands reject such a repository until you pass `--trust-repository`, which trusts the resolved path for that one command only. Orbix never edits your Git configuration. Pass the flag only after you have verified the repository.

### Plugins are trusted code

A plugin's build and runtime commands run as your user, inherit your environment, and can call the full Orbix CLI. Orbix validates the manifest and previews the commands before an interactive install, but does not review or sandbox plugin code. Install plugins only from authors you trust, and pin `--ref`.

### Orbix does not sandbox agents

Permission and approval flags (`--dangerously-skip-credentials`, sandbox profiles, auto-approve settings) belong to each agent and are passed through unchanged. Orbix adds no sandbox around a pane. If you need isolation, run the agent inside a VM or container, or use a host-visible sandbox wrapper; `ORBIX_AGENT` can label that wrapper so detection still works. See [VMs and sandbox wrappers](https://github.com/anubhavg-icpl/orbix/blob/master/docs/next/website/src/content/docs/agents.mdx).

### Network and data leaving the machine

The `orbix` runtime:

- Has no telemetry and no analytics endpoint.
- Checks GitHub for new releases in the background (disable with `update.version_check = false`) and notifies you in the app; it installs nothing until you run `orbix update` or `orbix channel set`. Those read `distribution/latest.json` or `distribution/preview.json` from this repository's `master` branch and download the chosen asset from GitHub Releases, verifying the `sha256` published in the same manifest. The checksum detects a damaged download; it is not an independent signature.
- Fetches updated agent detection manifests from GitHub periodically. Disable it with `[update] manifest_check = false`.

`orbix-app` adds opt-in endpoints. None has a default:

- `ORBIX_RELEASES_URL` enables update checks. Without it, the app never checks or downloads.
- `ORBIX_TELEMETRY_URL` enables sending usage reports. Without it, nothing is sent. `DO_NOT_TRACK=1`, `ORBIX_TELEMETRY=0`, and CI environments disable collection.
- `ORBIX_FEEDBACK_URL` enables the feedback form. Without it, the form opens but cannot send.

Mods in `orbix-app` are trusted JavaScript with your user's access, not sandboxed extensions. See `orbix-app/docs/security.md`.

### Release artifacts

Stable builds run only on `v*` tag pushes by repository admins, on protected tags, into immutable releases. Each build produces a SLSA build-provenance attestation and a CycloneDX SBOM alongside the artifact. Verify a release with the [release integrity guide](https://github.com/anubhavg-icpl/orbix/blob/master/docs/next/website/src/content/docs/release-integrity.mdx).
