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
  session|mail) ;;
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
