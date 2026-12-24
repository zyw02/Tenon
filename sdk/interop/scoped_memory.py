"""Run the optional reader with independently built, late-bound memory plugins."""
import json
from pathlib import Path
import select
import subprocess
import tempfile

import lab
from late_memory import fingerprint


class Session:
    def __init__(self, root):
        self.root = root
        self.images = root / "plugins"
        self.profile = "scope"
        self.rows = {}
        lab.write_profile(self.images, [], self.profile)
        self.fixed = {p: fingerprint(p) for p in (lab.PROGRAM, lab.ABI, lab.SDK)}

    def __enter__(self):
        self.host = subprocess.Popen([lab.PROGRAM, self.images, "--profile", self.profile],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     text=True, env=lab.ENV)
        try:
            state = self.send()
            lab.require(not state["mapped"] and not state["selected"], state)
            lab.require(not self.send("services")["services"], "unexpected service")
            print(f"PID {self.host.pid} | no active plugin or service")
        except BaseException:
            self.close()
            raise
        return self

    def send(self, line="", error=None):
        if line:
            print(line, file=self.host.stdin, flush=True)
        lab.require(select.select([self.host.stdout], [], [], 15)[0], "timeout: " + line)
        text = self.host.stdout.readline()
        lab.require(text, "host exited during " + line)
        row = json.loads(text)
        lab.require(error in row.get("error", "") if error else "error" not in row, (line, row))
        state = row.get("state", row)
        if "pid" in state:
            lab.require(state["pid"] == self.host.pid and not state["children"], state)
            lab.require(not any(m["quarantine"] for m in state["mapped"]), state)
        return row

    def install(self, name, source, *, shared=True, config=None, discover=None):
        dist = self.root / "build" / name
        digest = lab.build(name, source, dist)
        spec = lab.read(dist / (name + ".decl.json"))["description"]
        identifier = spec["name"]
        row = dict(id=identifier, name=name, disabled=True)
        if config is not None:
            row["config"] = config
        if discover:
            row["discover"] = discover
        self.rows[identifier] = row
        lab.write_profile(self.images, list(self.rows.values()), self.profile)
        # Reviewed fixtures from this source tree only.
        lab.approve(dist, name, digest, shared, self.images, self.profile)
        image = self.images / (name + ".so")
        self.fixed[image] = fingerprint(image)

    def identity(self, name):
        images = self.send("status")["mapped"]
        item, = [m for m in images if m["id"] == name]
        return item["serial"], item["inode"]

    def close(self):
        if self.host.poll() is None:
            self.host.kill()
        self.host.wait(timeout=10)
        self.host.stdin.close()
        self.host.stdout.close()

    def __exit__(self, kind, *exc):
        try:
            if kind is None:
                lab.require(not self.send("stop")["mapped"], "a library is still mapped")
                lab.require(self.host.wait(timeout=10) == 0, "host did not stop cleanly")
                for path, before in self.fixed.items():
                    lab.require(fingerprint(path) == before, f"unexpected rebuild: {path}")
        finally:
            self.close()


def run(root):
    lab.require(lab.check_sdk()["contract"] is None and not lab.CONTRACT.exists(),
                "prepare the host with lab.py prepare --minimal")
    with Session(root) as app:
        app.install("reader", lab.HERE / "basic/scoped_reader.rs")
        app.send("load reader")
        original = app.identity("reader")
        def read(expected):
            value = app.send('call reader run "project"')["result"]
            lab.require(value == expected, (value, expected))
            lab.require(app.identity("reader") == original, "parent reader restarted")
            print(f"reader {original[0]} | {value}")
        read("basic")
        app.install("memory", lab.HERE / "basic/memory.rs")
        app.send("load memory")
        read("AIOS")
        app.send("remove memory")
        read("basic")
        app.send("load memory")
        read("AIOS")
        lab.require(not app.send("load memory")["replaced"], "repeated installation")
        app.send("remove reader")
        lab.require(app.send('call memory search "project"')["result"] == "AIOS", "provider withdrawn")
    print("Optional recall Hook followed memory availability. Host, SDK and reader unchanged.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
