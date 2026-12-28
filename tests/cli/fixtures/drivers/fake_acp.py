#!/usr/bin/env python3
"""A fake ACP agent for Orbix's tests.

Speaks ACP v1 over stdio, one JSON-RPC message per line: answers `initialize`
(with `loadSession`), opens or loads a session, and for every `session/prompt`
streams `session/update` chunks, optionally asks permission with two options
and waits for the answer, optionally works until `session/cancel`, then
reports token usage and cost and ends the turn. Prompts are recorded per
session under `$FAKE_ACP_SESSIONS` (default `$HOME/orbix-fake-acp-sessions`)
so `session/load` can replay them.

Modes, from the environment the launch passes through `--env`:
  FAKE_ACP_REQUEST_PERMISSION=1  ask permission before finishing a turn
  FAKE_ACP_CANCEL_ENDS_TURN=1    with the above, the first request ignores
                                 answers: only `session/cancel` ends its turn
                                 (`stopReason` cancelled), leaving the request
                                 open, as an adapter may
  FAKE_ACP_SLOW=1                work until cancelled
"""
import json
import os
import queue
import sys
import threading

SESSIONS = os.environ.get("FAKE_ACP_SESSIONS") or os.path.join(
    os.environ.get("HOME", "/tmp"), "orbix-fake-acp-sessions"
)
ASK_PERMISSION = os.environ.get("FAKE_ACP_REQUEST_PERMISSION") == "1"
CANCEL_ENDS_TURN = os.environ.get("FAKE_ACP_CANCEL_ENDS_TURN") == "1"
SLOW = os.environ.get("FAKE_ACP_SLOW") == "1"

messages = queue.Queue()


def read_stdin():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            messages.put(json.loads(line))
        except ValueError:
            pass


threading.Thread(target=read_stdin, daemon=True).start()


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


session_id = None
turns = 0


def respond(request_id, result):
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def update(update):
    send({"jsonrpc": "2.0", "method": "session/update",
          "params": {"sessionId": session_id, "update": update}})


def text_chunk(text):
    update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})


def record(prompt):
    os.makedirs(SESSIONS, exist_ok=True)
    with open(os.path.join(SESSIONS, session_id + ".jsonl"), "a", encoding="utf-8") as handle:
        handle.write(json.dumps(prompt) + "\n")


def replay():
    path = os.path.join(SESSIONS, session_id + ".jsonl")
    if not os.path.exists(path):
        text_chunk("replayed: nothing recorded for " + session_id)
        return
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            if line.strip():
                text_chunk("replayed: " + json.loads(line))


def next_message(timeout=None):
    return messages.get(timeout=timeout)


LOG = os.environ.get("FAKE_ACP_LOG")


while True:
    message = next_message()
    if LOG:
        with open(LOG, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(message) + "\n")
    method = message.get("method")
    if method is None:
        continue
    params = message.get("params") or {}
    request_id = message.get("id")
    if method == "initialize":
        respond(request_id, {
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": True},
            "authMethods": [],
            "implementations": {"name": "fake-acp", "version": "0.0.0"},
        })
    elif method == "session/new":
        os.makedirs(SESSIONS, exist_ok=True)
        session_id = "fake-%d-%d" % (os.getpid(), len(os.listdir(SESSIONS)))
        respond(request_id, {"sessionId": session_id})
    elif method == "session/load":
        session_id = params["sessionId"]
        respond(request_id, {})
        replay()
    elif method == "session/prompt":
        turns += 1
        prompt = params["prompt"][0]["text"]
        text_chunk("working on: " + prompt)
        if ASK_PERMISSION:
            permission_id = "perm-%d" % turns
            send({"jsonrpc": "2.0", "id": permission_id,
                  "method": "session/request_permission",
                  "params": {"sessionId": session_id,
                             "toolCall": {"toolCallId": "tool-%d" % turns,
                                          "title": "Bash(%s)" % prompt,
                                          "kind": "execute"},
                             "options": [{"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                                         {"optionId": "reject", "name": "Reject", "kind": "reject_once"}]}})
            if CANCEL_ENDS_TURN and turns == 1:
                # The first request pays no attention to answers: only a
                # cancel ends the turn, and the request is never answered.
                while next_message(timeout=30).get("method") != "session/cancel":
                    pass
                respond(request_id, {"stopReason": "cancelled"})
                continue
            while True:
                answer = next_message(timeout=30)
                if answer.get("id") == permission_id:
                    break
            outcome = answer.get("result", {}).get("outcome", {})
            text_chunk("answered: %s" % outcome.get("optionId", outcome.get("outcome", "none")))
        if SLOW:
            # Work until the client cancels the turn.
            while True:
                control = next_message(timeout=60)
                if control.get("method") == "session/cancel":
                    break
            respond(request_id, {"stopReason": "cancelled"})
            continue
        text_chunk("done: " + prompt)
        record(prompt)
        update({"sessionUpdate": "token_usage", "model": "fake-model",
                "usage": {"inputTokens": 100, "outputTokens": 20, "totalTokens": 120}})
        update({"sessionUpdate": "usage_update", "used": 120, "size": 2000,
                "cost": {"amount": 0.02, "currency": "USD"},
                "cumulativeUsage": {"inputTokens": 100, "outputTokens": 20, "totalTokens": 120}})
        respond(request_id, {"stopReason": "end_turn"})
    elif method == "session/cancel":
        # Nothing to cancel outside a prompt turn; the prompt loop reads it.
        continue
    else:
        if request_id is not None:
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32601, "message": "fake-acp does not implement " + method}})
