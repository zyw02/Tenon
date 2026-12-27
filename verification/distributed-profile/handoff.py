"""A cross-process ownership transfer on the standard Profile host.

Reuse the CLI harness because a Rust in-process test cannot interrupt just
the encrypted reply path or kill and restart an independent directory. The
plugins, not this driver, implement ownership and application write fencing.
"""
import asyncio
from concurrent.futures import ThreadPoolExecutor
import time

import lab
from lab import require
from asymmetric import observe, together
from links import Loopback
import standard as std

FRONTS = ("c1", "c2", "c3", "c4")


class DirectoryLinks(Loopback):
    replicas = ("p1", "w1", "w2")


def configured(config, name, volume, links=None):
    if name == "registry":
        return
    bridge = config["bridge"]
    if name == "p1":
        for client in bridge["directory"]["clients"]:
            if client["id"] in std.WORKERS:
                client["handoff"] = True
        if links:
            links.destinations[name] = int(bridge["directory"]["listen"].split(":")[-1])
        return
    if links and name in ("w1", "w2"):
        bridge["directory"]["address"] = links.address(name, "p1")
    if not links:
        bridge["directory"] = dict(kind="local", plugin="store")
        config["execution"] = std.EXECUTION
        config["plugins"].append(std.row("store", config="mount:" + str(volume.parent / "volume")))
    if name != "c4":
        bridge["pools"][0]["handoff"] = True
    for plugin in config["plugins"]:
        if plugin["id"] == "agent":
            plugin["config"] = dict(node=name, journal=str(volume))
            if links and name == "w1":
                plugin["name"] = "agent-owner"
        if plugin["id"] == "controller":
            plugin["config"] = str(volume)


def failed(result, kind):
    require(isinstance(result, dict) and result.get("Failure", [None])[0] == kind, (kind, result))
    return result


def phase(host, binding, expected):
    actual = host.request("State", binding["key"]["key"])
    require(actual == {"State": {expected: binding}}, (host.name, expected, binding, actual))
    return actual["State"]


def successor(b, instance):
    return dict(b, instance=instance, generation=b["generation"] + 1)


def retire(host, instance, active, draining=0, ready=0, calls=0):
    status = host.command("retire", "agents", instance)
    expected = dict(instance=instance, active=active, draining=draining, ready=ready)
    require(status == dict(pool="agents", retirement=expected, bound_calls=calls), status)
    return status


def checkpoint(c, old, count):
    key = old["key"]["key"]
    phase(c, old, "Ready")
    result = c.request({"Checkpoint": old}, key)
    require(result == {"Count": count}, result)
    failed(c.request({"Delayed": old}, key), "fenced")
    return result


def audit(volume):
    # Independent of the application adapter. No write may cross a fence,
    # lose an edit, change the key or appear on an unexpected activation.
    values = {}
    epochs = {}
    owners = {}
    rows = lab.read(volume / "edits")
    for row in rows:
        b = row["binding"]
        key = tuple(sorted(b["key"].items()))
        prior, generation = values.get(key, 0), epochs.get(key, 1)
        require(b["generation"] == generation and owners.get(key, b) == b, row)
        if row["writer"] is None:
            require(prior and row["value"] == prior and row["generation"] == generation + 1, row)
            owners.pop(key, None)
        else:
            require(row["value"] == prior + 1 and row["generation"] == generation
                    and row["writer"] in std.WORKERS, row)
            owners[key] = b
        epochs[key], values[key] = row["generation"], row["value"]
    return rows


def setup(hosts, record):
    for n in ("registry", "p1", "w1", "w2", "c1"):
        hosts[n].start()
    a, b, c, ungranted = (hosts[n] for n in FRONTS)
    for w in ("w1", "w2"):
        hosts[w].ready("c1")
    a.ready("w1", "w2")
    start = std.instance_map(a, 2)
    old = start["w1"]
    first = std.create(a, "w1", old, "case")
    second = std.create(a, "w1", old, "lost")
    blue = std.create(a, "w2", std.instance_map(a, 2, "blue-one")["w2"], "case", "blue-one")
    record("one entry and two providers", bindings=[first, second, blue],
           nodes=observe(hosts, ("c1",), ("w1", "w2")))
    for n in ("w3", "c2", "c3", "c4"):
        hosts[n].start()
    for n in (*FRONTS, *std.WORKERS):
        hosts[n].ready(*(std.WORKERS if n in FRONTS else FRONTS))
    current = std.instance_map(b, 3)
    require(all(current[n] == iid for n, iid in start.items()), current)
    std.check_edit(b, first, "w1", who="red-two")
    std.check_edit(c, blue, "w2", who="blue-one")
    failed(ungranted.request({"Probe": {"Prepare": first}}, "case"), "unsupported")
    failed(c.request({"Probe": {"Prepare": first}}, "case", "blue-one"), "denied")
    failed(c.request({"Probe": {"Prepare": dict(first, generation=2)}}, "case"), "stale")
    failed(c.request({"Probe": {"Prepare": dict(first, key=dict(first["key"], target="other"))}},
                     "case"), "denied")
    phase(a, first, "Active")
    record("four entries and three providers", ids=current,
           nodes=observe(hosts, FRONTS, std.WORKERS))
    w = hosts["w1"]
    require(w.network()["handoff_exports"] == {"agents": [old]}, w.network())
    std.reject(lambda: w.command("retire", "agents", current["w2"]), "Stale")
    return current, first, second, blue


def confirm_retirement(hosts, old, second, work, record):
    a, b, c, ungranted = (hosts[n] for n in FRONTS)
    w = hosts["w1"]
    require(old in lab.read(work / "volume/bindings")["sealed"], "lost receipt did not commit")
    for h in (a, b, c, ungranted):
        view = std.view(h, 3, draining=1)
        require([r["instance"] for r in view["candidates"] if r["draining"]] == [old], view)
    failed(c.request({"Probe": {"Claim": old}}, "new"), "draining")
    w.ready("c1", "c2", "c3")
    initial = retire(w, old, 2)
    std.check_edit(b, second, "w1")
    phase(a, second, "Active")
    record("sealed activation still serves its existing keys", inventory=initial)


def blocked_poll(hosts, current, first, blue, volume, record):
    a, b, c = (hosts[n] for n in FRONTS[:3])
    gate = volume / "hold"
    gate.write_text("w1:case")
    try:
        with ThreadPoolExecutor(1) as executor:
            pending = executor.submit(a.request, {"TimedEdit": 500}, "case")
            std.until(lambda: (volume / "inside").exists(), bool, "old poll entered")
            require(lab.read(volume / "inside") == first, first)
            lost = failed(pending.result(timeout=5), "unknown")
        # Abandon a prepare as well. Cancelling the RPC does not release
        # the old worker's synchronous poll or restore Active.
        prep = failed(b.request({"TimedPrepare": [first, 450]}, "case"), "unknown")
        state = phase(c, first, "Draining")
        in_flight = retire(hosts["w1"], current["w1"], 1, draining=1, calls=1)
        failed(c.request({"Probe": "Lookup"}, "case"),
               "in-transition")
        failed(c.request({"Probe": {"Commit": [first, current["w2"]]}}, "case"), "stale")
        require(c.request({"Release": first}, "case") == {"Released": False}, "close won after freeze")
        std.check_edit(c, blue, "w2", who="blue-one")
        record("cancelled waiter still owns a live image poll", edit=lost, prepare=prep,
               state=state, inventory=in_flight)
    finally:
        gate.unlink(missing_ok=True)
    std.until(lambda: lab.read(volume / "edits"),
              lambda rows: sum(r["binding"] == first for r in rows) == 3, "old write completed")
    require(c.request({"Prepare": first}, "case") == "Prepared", "resume interrupted preparation")
    failed(b.request({"Probe": "Lookup"}, "case"),
           "in-transition")
    std.reject(lambda: a.request({"Commit": [first, current["w2"]]}, "case"), "checkpoint missing")
    checkpoint(c, first, 3)
    record("application checkpoint and external fence", binding=first,
           inventory=retire(hosts["w1"], current["w1"], 1, ready=1),
           rows=audit(volume))


def recover_and_compete(hosts, current, first, work, record):
    p, w, a, b, c = (hosts[n] for n in ("p1", "w1", "c1", "c2", "c3"))
    old = current["w1"]
    require(old in lab.read(work / "volume/bindings")["sealed"], "unpersisted seal")
    p.kill()
    for h in (a, b, c, w):
        std.until(h.network, lambda s: not s["directory"], "directory lost")
    failed(b.request({"Probe": "Lookup"}, "case"), "directory-unavailable")
    std.reject(lambda: w.command("retire", "agents", old), "authority unavailable", "unconfirmed")
    p.start()
    for h in (a, b, c, w, hosts["w2"], hosts["w3"]):
        h.ready()
    phase(a, first, "Ready")
    failed(b.request({"Probe": {"Commit": [first, old]}}, "case"), "draining")
    assignment = {"c2": current["w2"], "c3": current["w3"]}
    attempts = together(assignment, lambda n: hosts[n].request({"Commit": [first, assignment[n]]}, "case"))
    winners = [(n, r["Binding"]) for n, r in attempts.items() if "Binding" in r]
    require(len(winners) == 1, attempts)
    who, winner = winners[0]
    require(winner == successor(first, assignment[who]), attempts)
    loser, = [result for name, result in attempts.items() if name != who]
    failed(loser, "stale")
    node, = [name for name, iid in current.items() if iid == winner["instance"]]
    for entry in FRONTS:
        phase(hosts[entry], winner, "Active")
    failed(a.request({"Probe": {"Replay": first}}, "case"), "stale")
    failed(b.request({"Probe": {"Prepare": first}}, "case"), "stale")
    require(c.request({"Release": first}, "case") == {"Released": False}, "old close succeeded")
    std.check_edit(a, winner, node, who="red-two")
    record("one successor after directory restart", attempts=attempts, node=node, winner=winner,
           inventory=retire(w, old, 1))
    # Same physical instance may explicitly resume. ABA must still fail.
    require(a.request({"Prepare": winner}, "case") == "Prepared", "resume")
    checkpoint(b, winner, 4)
    resumed = c.request({"Commit": [winner, winner["instance"]]}, "case")["Binding"]
    require(resumed == successor(winner, winner["instance"]), resumed)
    failed(b.request({"Probe": {"Replay": winner}}, "case"), "stale")
    failed(c.request({"Probe": {"Commit": [winner, current["w3"]]}}, "case"), "stale")
    std.check_edit(a, resumed, node)
    record("resume on the same activation uses a fresh generation", old=winner, resumed=resumed)
    return resumed


def lose_old(hosts, current, second, record):
    a, b, c = (hosts[n] for n in FRONTS[:3])
    state = phase(b, second, "Draining")
    failed(b.request({"Probe": {"Commit": [second, current["w2"]]}}, "lost"), "stale")
    hosts["w1"].ready("c2")
    require(c.request({"Prepare": second}, "lost") == "Prepared", "resume after missing freeze response")
    checkpoint(a, second, 2)
    inventory = retire(hosts["w1"], current["w1"], 0, ready=1)
    hosts["w1"].kill()
    for h in (a, b, c):
        std.view(h, 2)
        phase(h, second, "Ready")
    record("old process killed after quiescence", previous=state, inventory=inventory,
           nodes=observe(hosts, FRONTS, ("w2", "w3")))


def recovered_commit(hosts, current, second, record):
    a, b, c = (hosts[n] for n in FRONTS[:3])
    actual = successor(second, current["w2"])
    phase(a, actual, "Active")
    hosts["w2"].ready("c2")
    std.check_edit(c, actual, "w2")
    failed(b.request({"Delayed": second}, "lost"), "fenced")
    failed(c.request({"Probe": {"Commit": [second, current["w3"]]}}, "lost"), "stale")
    record("reconciled without replay after a lost commit response", winner=actual)
    # Surviving front takes over the request with a different caller identity.
    hosts["c1"].stop()
    hosts["c4"].stop()
    std.check_edit(b, actual, "w2", who="red-two")
    hosts["w1"].start().ready("c2", "c3")
    b.ready(*std.WORKERS)
    c.ready(*std.WORKERS)
    changed = std.instance_map(b, 3)
    require(changed["w1"] != current["w1"] and
            all(changed[n] == current[n] for n in ("w2", "w3")), changed)
    std.reject(lambda: hosts["w1"].command("retire", "agents", current["w1"]), "Stale")
    old = std.create(b, "w1", changed["w1"], "stranded")
    active = std.create(c, "w1", changed["w1"], "offline")
    record("new activation rejects old operator command", ids=changed,
           nodes=observe(hosts, ("c2", "c3"), std.WORKERS))
    return old, active


def orphaned(hosts, old, active, record):
    b, c, w = (hosts[n] for n in ("c2", "c3", "w1"))
    std.view(b, 2)
    std.view(c, 2)
    w.start().ready("c2", "c3")
    b.ready(*std.WORKERS)
    c.ready(*std.WORKERS)
    changed = std.instance_map(b, 3)
    require(changed["w1"] != old["instance"], changed)
    phase(c, old, "Draining")
    phase(b, active, "Active")
    failed(c.request({"Probe": {"Prepare": old}}, "stranded"), "route-unavailable")
    failed(c.request({"Probe": {"Commit": [old, changed["w1"]]}}, "stranded"), "stale")
    failed(c.request({"Probe": {"Replay": active}}, "offline"), "route-unavailable")
    require(b.request({"Claim": changed["w1"]}, "offline") == {"Binding": active}, active)
    require(std.count(b, changed["w1"]) == 0, "old request ran on a replacement")
    record("same name never substitutes for the lost activation", new=changed["w1"],
           awaiting_quiescence=phase(c, old, "Draining"), unavailable=phase(b, active, "Active"))


def volume_at(work):
    volume = work / "application"
    volume.mkdir()
    lab.write_json(volume / "edits", [])
    return volume


async def remote(work, dist, images, record):
    volume = volume_at(work)
    net = DirectoryLinks(None, {}, work, record)
    await net.prepare()
    hosts = {}
    send = asyncio.to_thread
    try:
        hosts = std.prepare(work, dist, images, fronts=FRONTS,
                            configure=lambda n, cfg: configured(cfg, n, volume, net))
        current, first, second, blue = await send(setup, hosts, record)
        with net.cut(("p1", "w1")):
            error = await send(std.reject, lambda: hosts["w1"].command(
                "retire", "agents", current["w1"]), "retirement seal unconfirmed")
            record("acknowledgement of retirement withheld", response=error)
        await send(confirm_retirement, hosts, current["w1"], second, work, record)
        await send(blocked_poll, hosts, current, first, blue, volume, record)
        resumed = await send(recover_and_compete, hosts, current, first, work, record)
        a, b = hosts["c1"], hosts["c2"]
        with net.cut(("p1", "w1")):
            missing = failed(await send(a.request, {"TimedPrepare": [second, 500]}, "lost"), "unknown")
            record("acknowledgement of freeze withheld", response=missing,
                   state=await send(phase, b, second, "Draining"))
        await send(lose_old, hosts, current, second, record)
        with net.cut(("p1", "w2")):
            missing = failed(await send(a.request, {"Commit": [second, current["w2"]]}, "lost"), "unknown")
            record("acknowledgement of activation withheld", response=missing,
                   state=await send(phase, b, successor(second, current["w2"]), "Active"))
        old, active = await send(recovered_commit, hosts, current, second, record)
        with net.cut(("p1", "w1")):
            failed(await send(b.request, {"TimedPrepare": [old, 500]}, "stranded"), "unknown")
            await send(phase, hosts["c3"], old, "Draining")
            await send(hosts["w1"].kill)
        await send(orphaned, hosts, old, active, record)
        await send(phase, b, resumed, "Active")
        await send(std.check_edit, b, blue, "w2", False, "blue-one")
        rows = audit(volume)
        values = [(r["binding"]["key"]["isolation"], r["binding"]["key"]["key"])
                  for r in rows if r["writer"]]
        require(values.count(("tenant", "case")) == 5 and values.count(("tenant-b", "case")) == 4
                and values.count(("tenant", "lost")) == 4 and len(values) == 15, rows)
        record("application ledger", rows=rows, writes=len(values), fences=len(rows) - len(values))
        for n in ("c2", "c3", *std.WORKERS, "p1", "registry"):
            await send(hosts[n].stop)
        return {n: h.boots for n, h in hosts.items()}
    finally:
        (volume / "hold").unlink(missing_ok=True)
        for h in hosts.values():
            h.kill()
        await net.close()


def cooperative_poll(work, hosts, binding, record):
    """Exercise the normal, yielding image path with two live callers.

    Read the persisted phase directly here so the observer cannot race for
    a mounted store lock with a write. Never poll an operation that writes.
    """
    a, b, w = (hosts[n] for n in ("c1", "c2", "w1"))
    volume = work / "application"
    gate = volume / "hold"
    gate.write_text("w1:local")
    with ThreadPoolExecutor(2) as executor:
        try:
            edit = executor.submit(std.check_edit, a, binding, "w1")
            std.until(lambda: (volume / "inside").exists(), bool, "yielding poll entered")
            require(lab.read(volume / "inside") == binding, binding)
            prepare = executor.submit(b.request, {"Prepare": binding}, "local")
            records = std.until(lambda: lab.read(work / "volume/bindings")["records"],
                                lambda rows: rows == [[binding["key"], {"Draining": binding}]],
                                "frozen while the old writer is still executing", seconds=1.2)
            require(not edit.done() and not prepare.done(), records)
            in_flight = retire(w, binding["instance"], 0, draining=1, calls=1)
        finally:
            gate.unlink(missing_ok=True)
        edit.result(timeout=5)
        require(prepare.result(timeout=5) == "Prepared", binding)
    phase(a, binding, "Ready")
    record("cooperative edit completed before preparation", inventory=in_flight, records=records)


def mounted(work, dist, images, record):
    """The same calls with no directory daemon or handoff RPC to a central host."""
    work.mkdir()
    volume = volume_at(work)
    hosts = std.prepare(work, dist, images, configure=lambda n, cfg: configured(cfg, n, volume))
    try:
        for n in ("registry", "w1", "w2", "c1", "c2"):
            hosts[n].start()
        a, b = hosts["c1"], hosts["c2"]
        for h in (a, b):
            h.ready("w1", "w2")
        workers = std.instance_map(a, 2)
        binding = std.create(a, "w1", workers["w1"], "local")
        retire(hosts["w1"], workers["w1"], 1)
        cooperative_poll(work, hosts, binding, record)
        checkpoint(a, binding, 2)
        answer = b.request({"Commit": [binding, workers["w2"]]}, "local")
        current = successor(binding, workers["w2"])
        require(answer == {"Binding": current}, answer)
        drained = retire(hosts["w1"], workers["w1"], 0)
        hosts["w1"].stop()
        std.view(b, 1)
        std.check_edit(b, current, "w2", who="red-two")
        require(a.request({"Release": current}, "local") == {"Released": True}, current)
        require(b.request("State", "local") == {"State": "Closed"}, "closed state")
        failed(b.request({"Probe": {"Prepare": current}}, "local"), "closed")
        failed(b.request({"Probe": {"Claim": current["instance"]}}, "local"), "closed")
        rows = audit(volume)
        require([r["value"] for r in rows] == [1, 2, 2, 3], rows)
        record("separate mounted directory adapters, full retirement and terminal close",
               inventory=drained, nodes=observe(hosts, std.FRONTS, ("w2",), local=True), rows=rows)
        for n in ("c1", "c2", "w2", "registry"):
            hosts[n].stop()
        return {n: h.boots for n, h in hosts.items() if h.boots}
    finally:
        for h in hosts.values():
            h.kill()


def exercise(work, dist, images, report, number):
    start = time.monotonic_ns()
    steps = []

    def record(step, **detail):
        elapsed = (time.monotonic_ns() - start) // 1_000_000
        steps.append(dict(step=step, ms=elapsed, **detail))
        print(f"{number} | {elapsed} ms | {step}", flush=True)

    processes = asyncio.run(remote(work, dist, images, record))
    local = mounted(work / "local", dist, images, record)
    record("completed", live=0)
    if report:
        lab.write_json(report / f"handoff-{number}.json",
                       dict(host=lab.sha(lab.PROGRAM), sdk=lab.cli("sdk-id"), images=images,
                            processes=processes, local=local, steps=steps))
