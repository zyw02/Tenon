import json
import os
import sys


def run(method, args):
    if method == "shutdown":
        return None
    if method == "describe":
        return ["tool"]
    if method == "tool.list":
        return [{
            "name": "echo",
            "description": "Return the input text with its Python source marker",
            "input_schema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            },
        }]
    if method == "tool.execute":
        if "--crash-on-call" in sys.argv:
            os._exit(17)
        if args["name"] != "echo":
            raise ValueError("unknown tool")
        return {"failed": False, "data": "Python:" + args["arguments"]["text"]}
    raise ValueError("unknown method")


for line in sys.stdin:
    frame = json.loads(line)
    reply = {"v": 1, "id": frame["id"]}
    try:
        reply["value"] = run(frame["method"], frame["args"])
    except (KeyError, TypeError, ValueError) as exc:
        reply["error"] = str(exc)
    print(json.dumps(reply), flush=True)
    if frame["method"] == "shutdown":
        break
