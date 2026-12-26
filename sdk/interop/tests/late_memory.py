"""Start empty, then compile a provider and a typed reader in separate directories."""
import json
from pathlib import Path
import select
import shutil
import subprocess
import tempfile

import lab


def fingerprint(path):
    info = path.stat()
    return lab.sha(path), info.st_ino, info.st_mtime_ns


def run(root):
    lab.require(lab.check_sdk()["contract"] is None and not lab.CONTRACT.exists(),
                "prepare this test host with kernel prepare")
    plugins = root / "plugins"
    profile = "empty"
    rows = []
    lab.write_profile(plugins, rows, profile)
    frozen = {p: fingerprint(p) for p in (lab.PROGRAM, lab.ABI, lab.SDK)}

    def install(name):
        # Each author receives only the contract and their own implementation.
        team = root / name
        team.mkdir()
        for file in ("memory_api.rs", name + ".rs"):
            shutil.copyfile(lab.HERE / "basic" / file, team / file)
        rows.append({"id": name, "name": name, "disabled": True})
        lab.write_profile(plugins, rows, profile)
        digest = lab.build(name, team / (name + ".rs"), team)
        # Approval here covers only the reviewed fixtures in this test.
        lab.approve(team, name, digest, True, plugins, profile)
        image = plugins / (name + ".so")
        frozen[image] = fingerprint(image)

    with subprocess.Popen([lab.PROGRAM, plugins, "--profile", profile],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True, env=lab.ENV) as host:
        def send(line="", error=None):
            if line:
                print(line, file=host.stdin, flush=True)
            lab.require(select.select([host.stdout], [], [], 15)[0], f"timeout: {line}")
            row = json.loads(host.stdout.readline())
            lab.require(error in row.get("error", "") if error else "error" not in row, (line, row))
            state = row.get("state", row)
            if "pid" in state:
                lab.require(state["pid"] == host.pid and state["children_complete"] and state["children"] == [], state)
            return row

        def services():
            return sorted(s["key"] for s in send("services")["services"])

        try:
            start = send()
            lab.require(not start["mapped"] and not start["selected"] and not services(), start)
            print(f"PID {host.pid} | no application contracts, plugins or services")
            install("memory")
            provider, = send("load memory")["state"]["mapped"]
            lab.require(services() == ["memory"], "missing provider")
            print("memory loaded | reader not yet built")
            install("reader")
            manifest = send("manifest reader")
            lab.require(manifest["inject"] == ["memory"], manifest)
            active = send("load reader")["state"]["mapped"]
            current, = [m for m in active if m["id"] == "memory"]
            lab.require(services() == ["memory", "reader"] and not current["quarantine"]
                        and current["serial"] == provider["serial"]
                        and current["inode"] == provider["inode"], active)
            query = 'call reader run "project"'
            lab.require(send(query)["result"] == "AIOS", "typed lookup failed")
            lab.require(send('call reader run "release"')["result"] == "1.0", "wrong record")
            print("reader -> ctx.memory().search(query) | project = AIOS, release = 1.0")
            send("remove memory")
            lab.require(not services(), "required consumer was not suspended")
            send(query, "service unavailable")
            send("load memory")
            lab.require(send(query)["result"] == "AIOS", "reader did not recover")
            lab.require(not send("stop")["mapped"], "a library is still mapped")
            lab.require(host.wait(10) == 0, "host did not stop cleanly")
            for path, before in frozen.items():
                lab.require(fingerprint(path) == before, f"unexpected rebuild: {path}")
            print("provider withdrawn and restored | same host, SDK and plugin binaries")
        finally:
            if host.poll() is None:
                host.kill()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
