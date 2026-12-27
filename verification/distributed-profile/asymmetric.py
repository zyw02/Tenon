"""Scale business plugins independently, including on unchanged kernel processes.

A node can have a live discovery plugin without an active caller or provider.
Count the loaded images and inspect the actual service from every active caller.
"""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import lab
from lab import require
import standard as std

ENTRIES = ("c1", "c2", "c3", "c4", "c5")
SPARE = "c6"
AUTHORS = {"red-one": "author", "red-two": "reviewer", "blue-one": "other-editor"}


def together(names, operation):
    gate = Barrier(len(names), timeout=10)

    def invoke(name):
        gate.wait()
        return operation(name)

    with ThreadPoolExecutor(len(names)) as pool:
        return dict(zip(names, pool.map(invoke, names), strict=True))


def observe(nodes, controllers, agents, *, local=False):
    """Read the operator view and live mappings. Never infer a role from a PID."""
    current = {}
    for name, h in nodes.items():
        if h.process is None:
            continue
        s = h.status()
        mapped = {m["id"]: m["serial"] for m in s["mapped"] if m["quarantine"] is None}
        require(s["pid"] == h.process.pid and len(mapped) == len(s["mapped"])
                and {m["inode"] for m in s["mapped"]} == set(s["proc_inodes"])
                and s["children_scan_ok"] and s["children"] == [], s)
        for role, expected in (("controller", controllers), ("agent", agents)):
            require((role in mapped) == (role in s["selected"]) == (name in expected), s)
        if name not in ("registry", "p1"):
            require("inventory" in mapped and s["bridge"]["source"]["state"] == "applied", s)
        current[name] = dict(pid=s["pid"], images=mapped)
        if name in controllers:
            current[name]["links"] = {
                n: dict(epoch=link["epoch"], ready=link["ready"],
                        pools=sorted(r["name"] for r in link["services"] if r["key"] == "bridge.routing"))
                for n, link in s["bridge"]["links"].items() if n in std.WORKERS
            }
    required = set(controllers) | set(agents)
    if local:
        require("p1" not in current and all("store" in current[n]["images"] for n in required),
                current)
    else:
        required.add("p1")
    require(set(current) >= required | {"registry"}, current)
    return current


def mixed(nodes, active, workers, sessions):
    """Dispatch from all entries together, alternating tenants on the same keys."""
    reader = nodes[active[0]]

    def counts():
        return {name: std.count(reader, worker) for name, worker in workers.items()}

    def submit(name):
        h = nodes[name]
        replies = []
        for i in range(2 * len(sessions)):
            owner, binding, who = sessions[(active.index(name) + i) % len(sessions)]
            key = binding["key"]["key"]
            reply = h.request({"Edit": False}, key, who)["Edit"]
            require(reply == [owner, binding, AUTHORS[who]], reply)
            replies.append(reply)
            wrong = "red-two" if who == "blue-one" else "blue-one"
            std.reject(lambda: h.request({"Replay": binding}, key, wrong), "affinity: Denied")
        return replies

    before = counts()
    receipts = together(active, submit)
    after = counts()
    totals = Counter(r[0] for batch in receipts.values() for r in batch)
    require(all(after[n] == before[n] + totals[n] for n in workers), (before, totals, after))
    return dict(before=before, after=after, receipts=receipts, denied=totals.total())


def exercise(work, dist, images, report, number):
    nodes = std.prepare(work, dist, images, fronts=(*ENTRIES, SPARE))
    stages, refusals = [], []

    def start(names):
        together(names, lambda n: nodes[n].start())

    def switch(names, op, role):
        together(names, lambda n: nodes[n].command(op, role))

    def stage(label, callers, workers, sessions=()):
        def inspect(name):
            h = nodes[name]
            h.ready(*workers)
            return std.instance_map(h, len(workers))

        views = together(callers, inspect) if callers else {}
        require(all(v == workers for v in views.values()), views)
        hosts = observe(nodes, callers, workers)
        traffic = mixed(nodes, callers, workers, sessions) if sessions else None
        stages.append(dict(stage=label, hosts=hosts, views=views, traffic=traffic))
        print(number, label, len(callers), "controllers", len(workers), "agents",
              len(hosts), "hosts", flush=True)

    def cold(callers):
        def first(name):
            h = nodes[name]
            first = h.ready(*live)["probes"]
            std.check_edit(h, red, "w1", who="red-two")
            one = h.network()["probes"]
            std.check_edit(h, red, "w1", who="red-two")
            obs = [first, one, h.network()["probes"]]
            require(obs == [0, 1, 1], obs)
            return obs

        return together(callers, first)

    try:
        start(("registry", "p1", "w1", "c1"))
        a = nodes["c1"]
        a.ready("w1")
        live = std.instance_map(a, 1)
        red = std.create(a, "w1", live["w1"], "origin")
        blue_id = std.instance_map(a, 1, who="blue-one")["w1"]
        blue = std.create(a, "w1", blue_id, "origin", "blue-one")
        stable = [("w1", red, "red-one"), ("w1", blue, "blue-one"), ("w1", red, "red-two")]
        stage("created", ("c1",), live)
        start(ENTRIES[1:])
        probes = cold(ENTRIES[1:])
        require(std.count(a, live["w1"]) == 2 + 2 * len(probes), "cold call accounting")
        stage("more callers", ENTRIES, live, stable)

        start(("w2", "w3"))
        together(ENTRIES, lambda n: nodes[n].ready(*std.WORKERS))
        live = std.instance_map(a, 3)
        require(live["w1"] == red["instance"], live)
        targets = {n: live[std.WORKERS[i % 3]] for i, n in enumerate(ENTRIES)}
        race = together(ENTRIES, lambda n: nodes[n].request({"Claim": targets[n]}, "race")["Binding"])
        winner = race["c1"]
        require(all(b == winner for b in race.values()) and winner["instance"] in targets.values(), race)
        left = std.create(a, "w2", live["w2"], "shared")
        other = std.instance_map(a, 3, who="blue-one")
        right = std.create(a, "w3", other["w3"], "shared", "blue-one")
        shared = stable + [("w2", left, "red-two"), ("w3", right, "blue-one")]
        stage("more providers", ENTRIES, live, shared)

        # Keep all ten kernel processes, discovery and TLS in place. Only
        # the selected plugin images change. The creator is among those removed.
        switch(ENTRIES[:-1], "remove", "controller")
        for name in ENTRIES[:-1]:
            std.reject(lambda: nodes[name].request("View"), "service unavailable")
        stage("only one caller", ("c5",), live, shared)
        active = ("c2", "c3", "c4", "c5")
        switch(active[:-1], "load", "controller")
        stage("callers restored", active, live, shared)
        switch(("w2", "w3"), "remove", "agent")
        first = live
        live = {"w1": first["w1"]}
        stage("only one provider", active, live, stable)

        def reject_stale(h, workers, obsolete):
            before = {w: std.count(h, i) for w, i in workers.items()}
            errors = []
            for old, who in obsolete:
                key = old["key"]["key"]
                require(h.request("Lookup", key, who)["Owner"] == old, "binding silently changed")
                error = std.reject(lambda: h.request({"Edit": False}, key, who), "routing: Unavailable")
                errors.append(dict(binding=old, error=error))
            after = {w: std.count(h, i) for w, i in workers.items()}
            require(before == after, (before, after))
            refusals.append(dict(caller=h.name, before=before, after=after, rejected=errors))

        retired = [(left, "red-two"), (right, "blue-one")]

        b = nodes["c5"]
        reject_stale(b, live, retired)
        switch(("w2", "w3"), "load", "agent")
        live = std.instance_map(b, 3)
        require(live["w1"] == first["w1"] and all(live[w] != first[w] for w in ("w2", "w3")), live)
        reject_stale(b, live, retired)
        stage("providers restored", active, live, stable)
        fixed = stages[2:]
        for name, initial in fixed[0]["hosts"].items():
            for item in fixed[1:]:
                host = item["hosts"][name]
                require(host["pid"] == initial["pid"] and
                        host["images"].get("inventory") == initial["images"].get("inventory"), host)
        # The remaining entry keeps its same connections even while two
        # exports disappear. Inspect remote advertisements independently.
        for item in fixed:
            links = item["hosts"]["c5"]["links"]
            for worker in std.WORKERS:
                link = links[worker]
                expected = ["agents", "other-agents"] if worker in item["views"]["c5"] else []
                require(link["ready"] and link["pools"] == expected and
                        link["epoch"] == fixed[0]["hosts"]["c5"]["links"][worker]["epoch"], link)
        for name, role in [("c2", "controller"), ("c3", "controller"), ("c4", "controller"),
                           ("w2", "agent"), ("w3", "agent")]:
            require(fixed[0]["hosts"][name]["images"][role] !=
                    fixed[-1]["hosts"][name]["images"][role], name)

        # Remove every old entry process, then start one with no cache or
        # prior list. Its first application request must use the original owner.
        together(ENTRIES, lambda n: nodes[n].stop())
        std.until(lambda: nodes["registry"].call("fixture.leases", "observed"),
                  lambda leases: set(leases) == set(std.WORKERS), "old entry lease expiry")
        stage("no callers", (), live)
        c = nodes[SPARE].start()
        probes.update(cold((SPARE,)))
        reject_stale(c, live, retired)
        require(all(std.count(c, live[w]) == 0 for w in ("w2", "w3")), "stale write delivered")
        stage("new caller", (SPARE,), live, stable)
        switch(std.WORKERS, "remove", "agent")
        stage("no providers", (SPARE,), {})
        reject_stale(c, {}, [(red, "red-two")])
        nodes["w1"].command("load", "agent")
        fresh = std.instance_map(c, 1)
        require(fresh["w1"] != live["w1"], fresh)
        reject_stale(c, fresh, [(red, "red-two")])
        require(std.count(c, fresh["w1"]) == 0, "new instance inherited an old session")
        latest = std.create(c, "w1", fresh["w1"], "fresh")
        stage("fresh provider", (SPARE,), fresh, [("w1", latest, "red-one")])
        for name in (SPARE, *std.WORKERS, "p1", "registry"):
            nodes[name].stop()
        if report:
            lab.write_json(report / f"asymmetric-{number}.json",
                           dict(host=lab.sha(lab.PROGRAM), sdk=lab.cli("sdk-id"), images=images,
                                stages=stages, probes=probes, claims=race, targets=targets,
                                refusals=refusals, live=sum(h.process is not None for h in nodes.values())))
    finally:
        for h in nodes.values():
            h.kill()
