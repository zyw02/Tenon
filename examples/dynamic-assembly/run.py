"""Prepare the local examples and replay commands on the regular plugin-host."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
GREETING = HERE.parent / "greeting-plugin" / "src" / "lib.rs"


def demonstrate(work, interactive):
    # Keep this demonstration separate from installed SDKs and user profiles.
    os.environ["PLUGIN_SDK_HOME"] = str(work / "runtime")
    sys.path.insert(0, str(HERE.parents[1] / "sdk" / "interop"))
    import lab

    lab.prepare(minimal=True)
    lab.write_profile(lab.IMAGES, lab.read(HERE / "profile.json"), "demo")
    # Approve only the three local teaching fixtures in this disposable profile.
    for name, source in (("welcome", HERE / "welcome.rs"), ("greeting-v1", GREETING),
                         ("greeting-v2", HERE / "greeting_v2.rs")):
        digest = lab.build(name, source, work)
        lab.approve(work, name, digest, False, lab.IMAGES, "demo")

    console = [lab.PROGRAM, "--console", lab.IMAGES, "--profile", "demo"]
    if interactive:
        subprocess.run(console, env=lab.ENV, check=True)
        return

    commands = (HERE / "commands.txt").read_text(encoding="utf-8")
    raw = subprocess.check_output(console, env=lab.ENV, input=commands, encoding="utf-8", timeout=45)
    start, *replies = map(json.loads, raw.splitlines())
    lab.require(not start["mapped"] and len(replies) == len(commands.splitlines()), raw)
    print(f"plugin-host pid={start['pid']}")
    answers, clients = [], []
    for command, reply in zip(commands.splitlines(), replies):
        lab.require("error" not in reply, reply)
        state = reply.get("state", reply)
        if "pid" in state:
            lab.require(state["pid"] == start["pid"] and not state["children"], state)
        if command.startswith("call "):
            answers.append(reply["result"])
            print(f"{command}  ->  {reply['result']}")
        elif command.startswith("load greeting"):
            client, = [p for p in state["mapped"] if p["id"] == "welcome"]
            clients.append((client["serial"], client["inode"]))
            print(f"{command}  ->  welcome instance {client['serial']}")
        elif command == "services":
            lab.require(not reply["services"], reply)
            print("services  ->  []")
        else:
            print(command)
    lab.require(answers == ["Hello, Ada!", "你好，Ada！", "Hello, Ada!"], answers)
    lab.require(clients[0] == clients[1], "replacement restarted the caller")
    lab.require(not replies[-1]["mapped"] and not replies[-1]["bytes"], replies[-1])
    print("PASS: same host, caller retained during replacement, no remaining plugin mappings.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interactive", action="store_true", help="type commands instead of replaying commands.txt")
    with tempfile.TemporaryDirectory(prefix="greeting-example-") as folder:
        demonstrate(Path(folder), parser.parse_args().interactive)
