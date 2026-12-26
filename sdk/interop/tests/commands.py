"""Drive one public CLI through a live replacement, with an empty target PATH."""
import json
from pathlib import Path
import select
import subprocess
import tempfile

import lab


def exercise(work):
    images = work / "plugins"
    environment = {"PATH": "", "LANG": "C.UTF-8"}
    cmd = [lab.PROGRAM]
    profile = ["--plugins", images, "--profile", "commands"]

    def invoke(*args, expected=None, runtime=True):
        result = subprocess.run([*cmd, *args, *(profile if runtime else [])], env=environment,
                                cwd=work, text=True, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=25)
        if expected:
            lab.require(result.returncode != 0 and expected in result.stderr, (args, result))
        else:
            lab.require(result.returncode == 0, (args, result))
        return result.stdout

    def send(*args):
        return json.loads(invoke(*args))

    demo = lab.ROOT / "examples/dynamic-assembly"
    manifest = demo / "profile.json"
    data = json.loads(invoke("profile", "commands", "--file", manifest, "--plugins", images, runtime=False))
    lab.require(data == lab.read(manifest), data)
    invalid = work / "invalid.json"
    lab.write_json(invalid, data + data)
    invoke("profile", "commands", "--file", invalid, "--plugins", images, runtime=False, expected="duplicate")
    invoke("profile", "../bad", "--file", manifest, "--plugins", images, runtime=False, expected="invalid")
    invoke("status", expected="no running")
    invoke("install", "welcome", expected="--sha256")
    invoke("load", "../welcome", expected="invalid")
    invoke("status", "--profile", "other", expected="invalid")
    invoke("build", "../bad", runtime=False, expected="invalid")
    invoke("prepare", "--examples", "--minimal", runtime=False, expected="invalid")
    invoke("unknown", runtime=False, expected="unknown command")
    lab.require(invoke("sdk-id", runtime=False).strip() == lab.cli("sdk-id"), "inconsistent SDK lookup")

    # No shell, Python, Cargo, objcopy or dynamic library search override.
    with subprocess.Popen([*cmd, "serve", *profile], cwd=work, env=environment,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as host:
        try:
            lab.require(select.select([host.stdout], [], [], 15)[0], "kernel serve did not start")
            first = json.loads(host.stdout.readline())
            lab.require(first["pid"] == host.pid and first["loaded"] == 0, first)
            invoke("serve", expected="cannot serve")
            concurrent = subprocess.run([*cmd, "prepare"], cwd=work, text=True,
                                        env=dict(environment, PLUGIN_SDK_HOME=str(lab.HOME)),
                                        capture_output=True, timeout=10)
            lab.require(concurrent.returncode and "busy" in concurrent.stderr, concurrent)
            invoke("status", "--plugins", images, "--profile", "other", runtime=False, expected="no running")
            stable = []
            for name, source in [
                ("welcome", demo / "welcome.rs"),
                ("greeting-v1", demo.parent / "greeting-plugin/src/lib.rs"),
                ("greeting-v2", demo / "greeting_v2.rs"),
            ]:
                # Development and target paths are separate. Only the reviewed
                # in-tree fixtures may be automatically approved here.
                dist = work / "dist"
                digest = lab.build(name, source, dist)
                args = [name, "--sha256", digest, "--dist", dist]
                invoke("check", *args)
                lab.require(not (images / f"{name}.so").exists(), "check installed a plugin")
                invoke("install", *args)
                lab.require(name not in send("status")["selected"].values(), "install activated code")
                lab.require(send("manifest", name)["package"] == name, name)
                reply = send("load", name)
                state = send("status")
                lab.require(state["pid"] == host.pid and state["children_complete"] and state["children"] == [], state)
                if name == "welcome":
                    lab.require(send("services")["services"] == [], state)
                else:
                    caller, = [m for m in state["mapped"] if m["id"] == "welcome"]
                    stable.append((caller["inode"], caller["serial"]))
                    result = send("call", "welcome", "render", '"Ada  Lovelace"')
                    expected = "Hello, Ada  Lovelace!" if name == "greeting-v1" else "你好，Ada  Lovelace！"
                    lab.require(result["result"] == expected, result)
                    lab.require(reply["replaced"] == (name == "greeting-v2"), reply)
            lab.require(stable[0] == stable[1], stable)
            send("load", "greeting-v1")
            lab.require(send("call", "welcome", "render", '"Ada"')["result"] == "Hello, Ada!", "rollback")
            send("remove", "greeting")
            lab.require(not send("services")["services"], "withdrawal")
            send("load", "greeting-v2")
            lab.require(send("call", "welcome", "render", '"Ada"')["result"] == "你好，Ada！", "restore")
            stopped = send("stop")
            lab.require(stopped["loaded"] == 0 and stopped["state"] == "stopped", stopped)
            lab.require(host.wait(timeout=10) == 0 and json.loads(host.stdout.readline()) == stopped, stopped)
            invoke("status", expected="no running")
            print(f"kernel PID {host.pid} | live CLI and rollback | stable caller {stable[0]} | no target tools")
        finally:
            if host.poll() is None:
                host.kill()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="kernel cli 测试 ") as tmp:
        exercise(Path(tmp))
