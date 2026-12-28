#!/usr/bin/env python3
"""A fake Claude Code for Orbix's tests: headless stream-json mode.

Reads one JSON user message per prompt from stdin and writes Claude-shaped
events to stdout: `system/init` once, then `assistant` text, a `tool_use`, its
`tool_result`, and a `result` with usage and cost per prompt. `--resume` names
the session to continue; `--model` is recorded. Every argv is appended, as
JSON, to `$HOME/orbix-fake-native-args` so a test can see what was passed.

  FAKE_NATIVE_SLOW=1  work (sleep) after the first chunk until stopped
"""
import json
import os
import sys
import time

args = sys.argv[1:]
SLOW = os.environ.get("FAKE_NATIVE_SLOW") == "1"
HOME = os.environ.get("HOME", "/tmp")
ARGS_LOG = os.path.join(HOME, "orbix-fake-native-args")

session_id = "fake-native-%d" % os.getpid()
model = "fake-model"
if "--resume" in args:
    session_id = args[args.index("--resume") + 1]
if "--model" in args:
    model = args[args.index("--model") + 1]

with open(ARGS_LOG, "a", encoding="utf-8") as handle:
    handle.write(json.dumps(args) + "\n")


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


send({"type": "system", "subtype": "init", "session_id": session_id, "model": model})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        text = json.loads(line)["message"]["content"]
    except (ValueError, KeyError):
        continue
    send({"type": "assistant", "session_id": session_id,
          "message": {"role": "assistant", "content": [{"type": "text", "text": "native working on: " + text}]}})
    if SLOW:
        time.sleep(120)
        continue
    send({"type": "assistant", "session_id": session_id,
          "message": {"role": "assistant", "content": [
              {"type": "tool_use", "id": "toolu_%d" % len(text), "name": "Bash",
               "input": {"command": "echo " + text}}]}})
    send({"type": "user", "session_id": session_id,
          "message": {"role": "user", "content": [
              {"type": "tool_result", "tool_use_id": "toolu_%d" % len(text), "content": text}]}})
    send({"type": "result", "subtype": "success", "is_error": False,
          "result": "native done: " + text, "session_id": session_id,
          "usage": {"input_tokens": 120, "output_tokens": 30},
          "total_cost_usd": 0.0123, "modelUsage": {model: {}}})
