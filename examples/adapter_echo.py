#!/usr/bin/env python3
"""A small sbot action adapter. Stdout is for replies; log to stderr."""

import json
import sys

TEXT = {"text": {"type": "string"}}
ACTIONS = [
    {"name": "echo", "summary": "Return the supplied params.", "params": TEXT,
     "returns": "The same JSON object.", "reach": "internal",
     "examples": ['{"text":"hello"}']},
    # No policy attributes: sbot treats this as external_write and requires owner intent.
    {"name": "shout", "summary": "Uppercase text.", "params": TEXT},
]


def handle(request):
    # Describe is the first request and advertises the actions and their parameter names.
    if request["method"] == "describe":
        if request.get("protocol") != 1:
            raise ValueError("unsupported protocol version; expected 1")
        return {"protocol": 1, "actions": ACTIONS}
    # Call uses the short action name, not the configured namespace.
    if request["method"] != "call":
        raise ValueError(f"unknown method: {request['method']!r}")
    action, params = request["action"], request["params"]
    if action == "echo":
        return params
    if action == "shout":
        text = params.get("text")
        if not isinstance(text, str):
            raise ValueError("shout requires a string text parameter")
        return text.upper()
    raise ValueError(f"unknown action: {action!r}")


# Read UTF-8 JSON lines; reply with the same id and flush each line so sbot can continue.
for line in sys.stdin.buffer:
    request = json.loads(line.decode("utf-8"))
    reply = {"id": request["id"]}
    try:
        reply["result"] = handle(request)
    except ValueError as error:
        reply["error"] = {"message": str(error)}
    print(json.dumps(reply), flush=True)
