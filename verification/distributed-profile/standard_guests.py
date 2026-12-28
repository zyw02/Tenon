"""Run the same operator CLI on separate Linux kernels over virtual Ethernet.

The serial console carries CLI arguments and JSON responses only. Guests do
not have a host interface, shared filesystem or credentials of another node.
"""
import asyncio
import base64
import json
from pathlib import Path
import shutil
import subprocess as sp
import time

from guests import ADDRESSES, Guests
import lab
from lab import require
from standard import FRONTS, Host, complete_view, profile, route_ready


class Cluster(Guests):
    replicas = ADDRESSES

    def deploy(self, tree, name):
        # lab.PROGRAM and its linked libraries are installed by guests.initrd.
        (tree / "test").rename(tree / "runtime/kernel")
        shutil.copytree(self.folder / name, tree / "plugins")
        return [
            "export LD_LIBRARY_PATH=/runtime PLUGIN_SDK_HOME=/runtime",
            f"run() {{ /runtime/kernel \"$@\" --plugins /plugins --profile {name}; }}",
            "run serve </dev/null >/tmp/serve.log &",
            "pid=$!",
            "while ! test -s /tmp/serve.log; do kill -0 $pid || poweroff -f; sleep 0.1; done",
            "cat /tmp/serve.log",
            f"echo '@\"{self.address(None, name)}\"'",
            # IFS read keeps the last (compact JSON) argument intact. Never
            # evaluate console input as shell code, even in a private guest.
            "while read -r verb service method payload; do",
            '  case "$verb" in',
            '    call) set -- call "$service" "$method" "$payload" ;;',
            '    stop|status) set -- "$verb" ;;',
            '    *) exit 2 ;;',
            "  esac",
            '  if run "$@" >/tmp/reply 2>&1; then',
            r"""    printf '@%s\n' "$(cat /tmp/reply)" """,
            "  else",
            r"""    printf '@{"failed":"%s"}\n' "$(base64 /tmp/reply | tr -d '\n')" """,
            "  fi",
            '  test "$verb" != stop || break',
            "done",
            # Keep PID 1 alive until the driver has consumed the stop reply
            # and the host's real exit status. QEMU may otherwise discard
            # the final UART bytes on poweroff, or an errexit hide a failure.
            'code=0',
            'wait "$pid" || code=$?',
            r"""printf '@{"exit":%s,"last":"%s"}\n' "$code" "$(tail -n1 /tmp/serve.log | base64 | tr -d '\n')" """,
            'read -r ack && test "$ack" = poweroff',
        ]

    async def cli(self, node, *args, failure=None):
        proc = self.nodes[node]
        proc.stdin.write((" ".join(args) + "\n").encode())
        await proc.stdin.drain()
        result = await asyncio.wait_for(self.receive(node), 25)
        if "failed" in result:
            reason = base64.b64decode(result["failed"]).decode().strip()
            require(failure and failure in reason, (node, reason, args))
            return reason
        require(not failure, ("unexpected success", node, args, result))
        return result

    async def request(self, name, op, key="doc", who="red-one", failure=None):
        payload = json.dumps([who, key, op], separators=(",", ":"))
        reply = await self.cli(name, "call", "fixture.ingress", "submit", payload, failure=failure)
        return reply if failure else reply["result"]

    async def start(self, name):
        await super().start(name)
        state = await self.cli(name, "status")
        require(state["children_scan_ok"] is True and state["children"] == [] and state["threads"], state)
        self.record("sampled", node=name, pid=state["pid"], children_scan_ok=state["children_scan_ok"],
                    children=state["children"], threads=len(state["threads"]))

    async def status(self, name, *peers, count=None, directory=True, absent=None):
        deadline = time.monotonic() + 45
        while True:
            state = await self.cli(name, "status")
            info = state["bridge"]
            require(info["id"] == name and state["children_scan_ok"] is True and state["children"] == []
                    and {m["inode"] for m in state["mapped"]} == set(state["proc_inodes"])
                    and not any(m["quarantine"] for m in state["mapped"]), state)
            if (info["directory"] == directory and info["source"]["state"] == "applied"
                    and all(route_ready(info, n, ("agents", "other-agents") if name in FRONTS else ())
                            for n in peers)
                    and absent not in info["links"]
                    and (count is None or len(state["mapped"]) == count)):
                return info
            require(time.monotonic() < deadline, (name, info))
            await asyncio.sleep(.2)

    async def candidates(self, node, count, initial=None):
        # A live service advertisement does not promise a successful probe
        # within the 500 ms sampling window. Repeat only read-only views.
        deadline = time.monotonic() + 12
        observations = []
        view = initial
        while True:
            if view is None:
                view = (await self.request(node, "View"))["View"]
            rows = view["candidates"]
            observations.append(dict(revision=view["revision"], candidates=len(rows),
                                     unconfirmed=view["unconfirmed"]))
            require(len(rows) <= count and len({r["instance"] for r in rows}) == len(rows), view)
            if complete_view(view, count):
                self.record("confirmed", node=node, expected=count, observations=observations)
                return rows
            require(time.monotonic() < deadline, (node, count, observations, view))
            view = None
            await asyncio.sleep(.2)

    async def shutdown(self, name):
        result = await self.cli(name, "stop")
        require(result["state"] == "stopped" and not result["loaded"]
                and not result["selected"], result)
        status = await asyncio.wait_for(self.receive(name), 25)
        last = base64.b64decode(status["last"], validate=True).decode().strip()
        require(status["exit"] == 0 and json.loads(last) == result, (name, status["exit"], last, result))
        proc = self.nodes[name]
        proc.stdin.write(b"poweroff\n")
        await proc.stdin.drain()
        require(await asyncio.wait_for(proc.wait(), 25) == 0, "guest shutdown")
        self.record("stopped", node=name, code=status["exit"], result=result)
        await self.kill(name)


async def exercise(work, dist, images, report):
    details = []
    begin = time.monotonic()

    def record(stage, **values):
        elapsed = round(time.monotonic() - begin, 3)
        print(f"guest | {elapsed:.2f}s | {stage} {values.get('node', '')}", flush=True)
        details.append(dict(step=stage, elapsed=elapsed, **values))

    certs = work / "identities"
    sp.run(["sh", lab.ROOT / "bridge/verification/identities.sh", certs, *ADDRESSES],
           check=True, capture_output=True)
    volume = work / "volume"
    volume.mkdir()
    lab.write_json(volume / "bindings", [])
    env = dict(LD_LIBRARY_PATH=str(lab.HOME), PROFILE_CERTS=str(certs))
    cluster = Cluster(lab.PROGRAM, env, work, record)
    addresses = {n: cluster.address(None, n) for n in ("p1", "w1", "w2", "registry")}
    for n in ADDRESSES:
        config = profile(n, addresses, Path("/state"), Path("/certs"))
        if n != "registry":
            config["bridge"]["timeout_ms"] = 3800
            if n == "p1":
                directory = config["bridge"]["directory"]
                directory["clients"] = [p for p in directory["clients"] if p["id"] in ADDRESSES]
            else:
                config["bridge"]["peers"] = [
                    p for p in config["bridge"]["peers"] if p["id"] in ADDRESSES]
        Host(work, n, config, dist, images)
    await cluster.prepare()
    try:
        for pair in (("registry", "p1"), ("w1", "c1")):
            await asyncio.gather(*(cluster.start(n) for n in pair))
        await cluster.status("w1", "c1", count=2)
        ready = await cluster.status("c1", "w1", count=3)
        require(ready["probes"] == 0, ready)
        call = cluster.request
        # The service is advertised. Suppress just its first probe response
        # at the Ethernet switch to exercise a partial view deterministically.
        with cluster.cut(("w1", "c1")):
            partial = (await call("c1", "View"))["View"]
            require(not partial["candidates"] and partial["unconfirmed"] == 1, partial)
        require(await call("c1", "Lookup") == {"Owner": None}, "probe created a binding")
        first, = await cluster.candidates("c1", 1, partial)
        recovered = await cluster.status("c1", "w1", count=3)
        require(recovered["failed"] >= 1 and recovered["probes"] >= 2, recovered)
        record("probe recovered", node="c1", probes=recovered["probes"], failed=recovered["failed"])
        old = first["instance"]
        binding = (await call("c1", {"Claim": old}))["Binding"]
        require(await call("c1", {"Edit": True}) == {"Edit": ["w1", binding, "author"]}, binding)
        record("created", node="c1", binding=binding)
        await asyncio.gather(cluster.start("w2"), cluster.start("c2"))
        await cluster.status("w2", "c1", "c2", count=2)
        before = await cluster.status("c2", "w1", "w2", count=3)
        require(before["probes"] == 0, before)
        reply = await call("c2", {"Edit": False}, who="red-two")
        require(reply == {"Edit": ["w1", binding, "reviewer"]}, reply)
        after = await cluster.status("c2", "w1", "w2")
        require(after["probes"] == 1, after)
        record("continued on original owner", node="c2", before=before["probes"],
               probes=after["probes"], reply=reply)
        members = await cluster.candidates("c2", 2)
        other, = [row["instance"] for row in members if row["instance"] != old]
        require(await call("c2", {"Location": other}) == {"Location": "w2"}, members)
        second = (await call("c2", {"Claim": other}, key="second"))["Binding"]
        require(await call("c1", {"Edit": True}, key="second") ==
                {"Edit": ["w2", second, "author"]}, second)
        await cluster.kill("c1")
        require(await call("c2", {"Edit": False}) == {"Edit": ["w1", binding, "author"]}, binding)
        await cluster.kill("p1")
        await cluster.status("c2", "w1", "w2", directory=False)
        await call("c2", "Lookup", failure="Unavailable")
        await cluster.start("p1")
        for n in ("w1", "w2", "c2"):
            await cluster.status(n)
        require(await call("c2", "Lookup") == {"Owner": binding}, "lost binding after VM power loss")
        record("directory volume recovered", node="p1")
        await cluster.kill("w2")
        await cluster.status("c2", "w1", absent="w2")
        await call("c2", {"Edit": False}, "second", failure="Unavailable")
        await cluster.start("w2")
        await cluster.status("w2", "c2")
        await cluster.status("c2", "w1", "w2")
        restored = await cluster.candidates("c2", 2)
        new, = [c["instance"] for c in restored if c["instance"] != old]
        require(new != other, "reboot reused an instance ID")
        await call("c2", {"Edit": False}, "second", failure="Unavailable")
        require(await call("c2", {"Edits": new}) == {"Count": 0}, "stale write delivered")
        require(await call("c2", {"Edit": False}) == {"Edit": ["w1", binding, "author"]}, binding)
        record("clean incarnation after VM loss", node="w2", old=other, current=new)
        for n in ("c2", "w2", "w1", "p1", "registry"):
            await cluster.shutdown(n)
        require(len(cluster.seen_boots) == 8, "missing distinct kernels")
        record("completed", unique_boots=len(cluster.seen_boots), live=len(cluster.nodes))
        if report:
            lab.write_json(report / "standard-guests.json", dict(host=lab.sha(lab.PROGRAM),
                           sdk=lab.cli("sdk-id"), images=images, steps=details))
    finally:
        await cluster.close()
