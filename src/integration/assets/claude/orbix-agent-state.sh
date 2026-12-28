#!/bin/sh
# installed by orbix
# managed by orbix; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# ORBIX_INTEGRATION_ID=claude
# ORBIX_INTEGRATION_VERSION=12

set -eu

action="${1:-}"
hook_input_file="$(mktemp "${TMPDIR:-/tmp}/orbix-claude-hook.XXXXXX")" || exit 0
trap 'rm -f "$hook_input_file"' EXIT HUP INT TERM
cat >"$hook_input_file" 2>/dev/null || true

case "$action" in
  session|mail|cost) ;;
  *) exit 0 ;;
esac

[ "${ORBIX_ENV:-}" = "1" ] || exit 0
[ -n "${ORBIX_SOCKET_PATH:-}" ] || exit 0
[ -n "${ORBIX_PANE_ID:-}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

ORBIX_ACTION="$action" ORBIX_HOOK_INPUT_FILE="$hook_input_file" python3 - <<'PY'
import json
import os
import random
import socket
import sys
import time

source = "orbix:claude"
action = os.environ.get("ORBIX_ACTION", "")
pane_id = os.environ.get("ORBIX_PANE_ID")
socket_path = os.environ.get("ORBIX_SOCKET_PATH")
hook_input_file = os.environ.get("ORBIX_HOOK_INPUT_FILE")

if not pane_id or not socket_path:
    raise SystemExit(0)

hook_input = {}
if hook_input_file:
    try:
        with open(hook_input_file, encoding="utf-8") as handle:
            content = handle.read()
        if content.strip():
            hook_input = json.loads(content)
    except Exception:
        hook_input = {}

if "CURSOR_VERSION" in os.environ or "cursor_version" in hook_input:
    raise SystemExit(0)
hook_event_name = str(hook_input.get("hook_event_name") or "")
if action == "mail":
    # Take the mail spooled for this pane and hand it to the agent as fenced,
    # untrusted context. The server moves the spool aside and keeps it until this
    # script acknowledges after printing, so a run that dies in between hands the
    # same mail out again next time instead of losing it.
    def mail_request(params):
        request = {
            "id": f"{source}:mail:{int(time.time() * 1000)}",
            "method": "agent.mail_take",
            "params": params,
            "caller_pane_id": pane_id,
        }
        try:
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.settimeout(5.0)
            client.connect(socket_path)
            client.sendall((json.dumps(request) + "\n").encode())
            data = b""
            while b"\n" not in data:
                chunk = client.recv(65536)
                if not chunk:
                    break
                data += chunk
            client.close()
            return json.loads(data.decode()) if data else {}
        except Exception:
            return {}
    messages = (mail_request({}).get("result") or {}).get("messages") or []
    if not messages:
        raise SystemExit(0)
    context = "\n\n".join(str(message.get("fenced_text") or "") for message in messages)
    print(json.dumps({
        "hookSpecificOutput": {
            "hookEventName": hook_event_name or "UserPromptSubmit",
            "additionalContext": context,
        }
    }))
    sys.stdout.flush()
    mail_request({"ack": True})
    raise SystemExit(0)
if action == "cost":
    # Claude Code's Stop and SubagentStop payloads carry `transcript_path` (and
    # `agent_transcript_path` for a subagent) and `model`, but no cost or usage
    # totals (https://code.claude.com/docs/en/hooks#stop-input). The session's
    # cost so far is therefore summed from the transcript's assistant entries,
    # which carry `costUSD` and `message.usage`; a payload that does carry
    # `total_cost_usd` and `usage` wins. Orbix records the delta over the
    # session's previous report, so a cumulative total is what it wants.
    # https://code.claude.com/docs/en/hooks#stop-input
    if hook_event_name not in ("Stop", "SubagentStop"):
        raise SystemExit(0)
    transcript_path = hook_input.get(
        "agent_transcript_path" if hook_event_name == "SubagentStop" else "transcript_path"
    )
    cost_usd = 0.0
    tokens_in = 0
    tokens_out = 0
    seen_message_ids = set()
    try:
        if isinstance(transcript_path, str) and transcript_path:
            with open(transcript_path, encoding="utf-8") as handle:
                for line in handle:
                    try:
                        record = json.loads(line)
                    except Exception:
                        continue
                    if not isinstance(record, dict) or record.get("type") != "assistant":
                        continue
                    message = record.get("message") or {}
                    message_id = message.get("id")
                    # One assistant message is written once per content block;
                    # its cost and usage count once.
                    if message_id and message_id in seen_message_ids:
                        continue
                    if message_id:
                        seen_message_ids.add(message_id)
                    usage = message.get("usage") or {}
                    tokens_in += sum(int(usage.get(key) or 0) for key in (
                        "input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"))
                    tokens_out += int(usage.get("output_tokens") or 0)
                    cost_usd += float(record.get("costUSD") or 0)
    except Exception:
        pass
    total = hook_input.get("total_cost_usd")
    if isinstance(total, (int, float)) and not isinstance(total, bool):
        cost_usd = float(total)
    usage = hook_input.get("usage")
    if isinstance(usage, dict) and usage:
        tokens_in = sum(int(usage.get(key) or 0) for key in (
            "input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"))
        tokens_out = int(usage.get("output_tokens") or 0)
    if cost_usd <= 0 and tokens_in == 0 and tokens_out == 0:
        raise SystemExit(0)
    session_id = hook_input.get("agent_id") if hook_event_name == "SubagentStop" else None
    session_id = session_id or hook_input.get("session_id")
    if not isinstance(session_id, str) or not session_id:
        raise SystemExit(0)
    cost_text = f"{cost_usd:.6f}".rstrip("0").rstrip(".") or "0"
    params = {
        "pane_id": pane_id,
        "source": source,
        "agent": "claude",
        "session_cost_usd": cost_text,
        "tokens_in": tokens_in,
        "tokens_out": tokens_out,
        "agent_session_id": session_id,
    }
    model = hook_input.get("model")
    if isinstance(model, str) and model:
        params["model"] = model
    request = {"id": request_id, "method": "pane.report_agent", "params": params}
    try:
        client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        client.settimeout(0.5)
        client.connect(socket_path)
        client.sendall((json.dumps(request) + "\n").encode())
        try:
            client.recv(4096)
        except Exception:
            pass
        client.close()
    except Exception:
        pass
    raise SystemExit(0)
if hook_event_name != "SessionStart":
    raise SystemExit(0)
is_subagent = bool(hook_input.get("agent_id"))
if is_subagent:
    raise SystemExit(0)
request_id = f"{source}:{int(time.time() * 1000)}:{random.randrange(1_000_000):06d}"
report_seq = time.time_ns()
session_id = hook_input.get("session_id")
agent_session_id = session_id if isinstance(session_id, str) and session_id else None
transcript_path = hook_input.get("transcript_path")
agent_session_path = transcript_path if isinstance(transcript_path, str) and transcript_path else None
session_start_source = hook_input.get("source") if hook_event_name == "SessionStart" else None
if not isinstance(session_start_source, str) or not session_start_source:
    session_start_source = None
if agent_session_id:
    params = {
        "pane_id": pane_id,
        "source": source,
        "agent": "claude",
        "seq": report_seq,
        "agent_session_id": agent_session_id,
    }
    if agent_session_path:
        params["agent_session_path"] = agent_session_path
    if session_start_source:
        params["session_start_source"] = session_start_source
    request = {
        "id": request_id,
        "method": "pane.report_agent_session",
        "params": params,
    }
else:
    raise SystemExit(0)

try:
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    client.settimeout(0.5)
    client.connect(socket_path)
    client.sendall((json.dumps(request) + "\n").encode())
    try:
        client.recv(4096)
    except Exception:
        pass
    client.close()
except Exception:
    pass
PY
