"""Test worker for verifying a transitive dependency shared by a tool and a Hook."""

import json
import os
from pathlib import Path
import sys
from time import sleep

from shared import version


role, log = sys.argv[1:]
pid = os.getpid()


def record(method):
    with Path(log).open("a") as stream:
        print(role, version, pid, method, file=stream)


for line in sys.stdin:
    message = json.loads(line)
    method = message["method"]
    if method == "describe":
        record(method)
        if version == "slow":
            folder = Path(log).parent
            (folder / "starting").touch()
            for _ in range(600):
                if (folder / "ready").exists():
                    break
                sleep(0.01)
        value = ["around_tool" if role == "hook" else "tool"]
        if version == "broken" and role == "hook":
            value = ["tool"]
        if version == "bad":
            value = ["loop"]
    elif method == "tool.list":
        value = [{"name": role, "description": "Report a shared module",
                  "input_schema": {"type": "object"}}]
    elif method == "tool.execute":
        if version == "crash":
            os._exit(17)
        value = {"failed": False, "data": f"{version} {pid}"}
    elif method == "hook.around_tool":
        print(json.dumps({"v": 1, "id": message["id"], "callback": 1,
                          "method": "hook.next", "args": None}), flush=True)
        value = json.loads(sys.stdin.readline())["value"]
        value["data"] = f"{version} {pid} " + value["data"]
    elif method == "shutdown":
        record(method)
        value = None
    else:
        raise ValueError(method)
    print(json.dumps({"v": 1, "id": message["id"], "value": value}), flush=True)
    if method == "shutdown":
        break
