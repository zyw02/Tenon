"""A cross-process ownership transfer on the standard Profile host.

Reuse the CLI harness because a Rust in-process test cannot interrupt just
the encrypted reply path or kill and restart an independent directory. The
plugins, not this driver, implement ownership and application write fencing.
"""
import asyncio
from concurrent.futures import ThreadPoolExecutor
import json
import signal
import subprocess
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
    if not links and "bindings" not in bridge:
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
    return changed["w1"]


def terminate_fixture(host):
    """Clean up a disposable provider with intentionally live bindings."""
    process = host.process
    require(process is not None and process.poll() is None, f"{host.name} already stopped")
    process.send_signal(signal.SIGTERM)
    require(process.wait(timeout=12) == 0, (host.name, process.returncode))
    report = json.loads(process.stdout.readline())
    require(report["state"] == "stopped" and report["pid"] == process.pid
            and not report["selected"] and not report["loaded"], report)
    process.stdout.close()
    host.process = None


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
            blocked = await send(planned_refusal, hosts["w1"], current["w1"],
                                 "seal_unconfirmed", "remove", "agent")
            record("acknowledgement of retirement withheld", response=error, removal=blocked)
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
        fresh = await send(orphaned, hosts, old, active, record)
        await send(phase, b, resumed, "Active")
        await send(std.check_edit, b, blue, "w2", False, "blue-one")
        rows = audit(volume)
        values = [(r["binding"]["key"]["isolation"], r["binding"]["key"]["key"])
                  for r in rows if r["writer"]]
        require(values.count(("tenant", "case")) == 5 and values.count(("tenant-b", "case")) == 4
                and values.count(("tenant", "lost")) == 4 and len(values) == 15, rows)
        record("application ledger", rows=rows, writes=len(values), fences=len(rows) - len(values))
        still_owns_sessions = {current["w2"], resumed["instance"]}
        for n, instance in dict(current, w1=fresh).items():
            if instance in still_owns_sessions:
                await send(terminate_fixture, hosts[n])
            else:
                await send(retire, hosts[n], instance, 0)
                await send(hosts[n].stop)
        for n in ("c2", "c3", "p1", "registry"):
            await send(hosts[n].stop)
        return {n: h.boots for n, h in hosts.items()}
    finally:
        (volume / "hold").unlink(missing_ok=True)
        for h in hosts.values():
            h.kill()
        await net.close()


def cooperative_poll(work, hosts, binding, record, store=None):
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
            def read_records():
                if store is not None:
                    return store.records()
                return [row[1] for row in lab.read(work / "volume/bindings")["records"]]

            records = std.until(read_records, lambda rows: rows == [{"Draining": binding}],
                                "frozen while the old writer is still executing", seconds=1.2)
            require(not edit.done() and not prepare.done(), records)
            in_flight = retire(w, binding["instance"], 0, draining=1, calls=1)
        finally:
            gate.unlink(missing_ok=True)
        edit.result(timeout=5)
        require(prepare.result(timeout=5) == "Prepared", binding)
    phase(a, binding, "Ready")
    record("cooperative edit completed before preparation", inventory=in_flight, records=records)


def builtin_hosts(work, dist, images, application, store):
    """Only the two entry hosts and two workers participate in this run."""
    certs = work / "identity"
    workers = ("w1", "w2")
    names = (*workers, *std.FRONTS)
    subprocess.run(["sh", lab.ROOT / "bridge/verification/identities.sh", certs, *names],
                   check=True, capture_output=True)
    addresses = std.ports(workers, builtin=True)
    shared = None
    if store is None:
        shared = work / "volume"
        shared.mkdir()
        lab.write_json(shared / "bindings", [])
    hosts = {}
    for name in names:
        doc = std.profile(name, addresses, shared, certs, builtin=True, store=store)
        configured(doc, name, application)
        bridge = doc["bridge"]
        bridge["peers"] = [p for p in bridge["peers"] if p["id"] in names]
        bridge["discovery"] = dict(kind="static", nodes=[
            dict(id=n, incarnation=n + "-1", **(dict(address=addresses[n]) if n in workers else {}))
            for n in (workers if name in std.FRONTS else std.FRONTS)])
        hosts[name] = std.Host(work, name, doc, dist, images)
    return hosts


def mounted(work, dist, images, record, *, builtin=False, store=None):
    """The same calls with no directory daemon or handoff RPC to a central host."""
    work.mkdir()
    volume = volume_at(work)
    if builtin:
        hosts = builtin_hosts(work, dist, images, volume, store)
    else:
        hosts = std.prepare(work, dist, images, configure=lambda n, cfg: configured(cfg, n, volume))
    try:
        for n in (hosts if builtin else ("registry", "w1", "w2", "c1", "c2")):
            h = hosts[n].start()
            if builtin:
                expected = {"controller", "ingress"} if n in std.FRONTS else {"agent"}
                require(h.boots[-1]["images"].keys() == expected
                        and h.network()["bindings"] == ("etcd" if store else "shared-file"), h.boots)
        a, b = hosts["c1"], hosts["c2"]
        for h in (a, b):
            h.ready("w1", "w2")
        workers = std.instance_map(a, 2)
        binding = std.create(a, "w1", workers["w1"], "local")
        retire(hosts["w1"], workers["w1"], 1)
        cooperative_poll(work, hosts, binding, record, store)
        checkpoint(a, binding, 2)
        answer = b.request({"Commit": [binding, workers["w2"]]}, "local")
        current = successor(binding, workers["w2"])
        require(answer == {"Binding": current}, answer)
        drained = retire(hosts["w1"], workers["w1"], 0)
        if builtin:
            a.stop()
        pid = hosts["w1"].process.pid
        stopped = hosts["w1"].stop()
        require(stopped["pid"] == pid, stopped)
        if builtin:
            # A fixed inventory still lists the retired worker. B must use
            # the new binding even while its view is explicitly incomplete.
            partial = std.until(lambda: b.request("View")["View"],
                                lambda v: [r["instance"] for r in v["candidates"]] == [workers["w2"]]
                                and v["observation"]["coverage"]["connecting"] == 1,
                                "retired w1 unavailable in the fixed inventory")
            phase(b, current, "Active")
            record("retired worker still listed in static Profile", view=partial)
            b.stop()
            discovery = b.config["bridge"]["discovery"]
            discovery["nodes"] = [n for n in discovery["nodes"] if n["id"] != "w1"]
            b.import_profile(b.config)
            b.start().ready("w2")
        std.view(b, 1)
        std.check_edit(b, current, "w2", who="red-two")
        closer = b if builtin else a
        require(closer.request({"Release": current}, "local") == {"Released": True}, current)
        require(b.request("State", "local") == {"State": "Closed"}, "closed state")
        failed(b.request({"Probe": {"Prepare": current}}, "local"), "closed")
        failed(b.request({"Probe": {"Claim": current["instance"]}}, "local"), "closed")
        rows = audit(volume)
        require([r["value"] for r in rows] == [1, 2, 2, 3], rows)
        if builtin:
            record("Bridge bindings, handoff and terminal close without a directory host",
                   inventory=drained, stopped=stopped, rows=rows)
        else:
            record("separate mounted directory adapters, full retirement and terminal close",
                   inventory=drained, stopped=stopped,
                   nodes=observe(hosts, std.FRONTS, ("w2",), local=True), rows=rows)
        retire(hosts["w2"], current["instance"], 0)
        for n in (("c2", "w2") if builtin else ("c1", "c2", "w2", "registry")):
            hosts[n].stop()
        return {n: h.boots for n, h in hosts.items() if h.boots}
    finally:
        for h in hosts.values():
            h.kill()


def planned_refusal(worker, instance, reason, *command):
    def images(status):
        return [(row["id"], row["inode"], row["serial"], row["quarantine"])
                for row in status["mapped"]]

    previous = worker.status()
    response = std.reject(lambda: worker.command(*command), "planned plugin change blocked")
    require(reason in response and instance in response and "agents" in response, response)
    current = worker.status()
    require(current["pid"] == previous["pid"] and current["selected"] == previous["selected"]
            and images(current) == images(previous)
            and current["bridge"]["handoff_exports"] == previous["bridge"]["handoff_exports"],
            (previous, current))
    return response


def planned_rollout(work, dist, images):
    """Exercise the host's guard on real replacement and removal commands."""
    work.mkdir()
    volume = volume_at(work)

    def configure(name, profile):
        configured(profile, name, volume)
        if name in ("c1", "c2", "w1", "w2"):
            profile["bridge"]["timeout_ms"] = 6000

    hosts = std.prepare(work, dist, images, configure=configure)
    a, b, w = (hosts[n] for n in ("c1", "c2", "w1"))
    try:
        for name in ("registry", "w1", "w2", "c1", "c2"):
            hosts[name].start()
        a.ready("w1", "w2")
        b.ready("w1", "w2")
        workers = std.instance_map(a, 2)
        old = workers["w1"]
        binding = std.create(a, "w1", old, "rollout")
        require(images["agent"] != images["agent-v2"], "replacement image was not rebuilt")
        lab.approve(dist, "agent-v2", images["agent-v2"], False, w.folder, w.name)

        unchanged = w.command("load", "agent")
        require(not unchanged["replaced"] and "revision" not in unchanged, unchanged)
        before = [planned_refusal(w, old, "retirement_required", *command)
                  for command in (("load", "agent-v2"), ("remove", "agent"), ("stop",))]
        phase(a, binding, "Active")
        active = retire(w, old, 1)
        owning = planned_refusal(w, old, "bindings_remain", "load", "agent-v2")
        require(b.request({"Prepare": binding}, "rollout") == "Prepared", binding)
        checkpoint(a, binding, 1)
        current = successor(binding, workers["w2"])
        require(b.request({"Commit": [binding, workers["w2"]]}, "rollout")
                == {"Binding": current}, current)
        empty = retire(w, old, 0)
        replaced = w.command("load", "agent-v2")
        require(replaced["replaced"] and "revision" in replaced, replaced)
        replacement = std.instance_map(b, 2)["w1"]
        require(replacement != old and w.process.pid == replaced["state"]["pid"], replaced)
        fresh = planned_refusal(w, replacement, "retirement_required", "remove", "agent")
        std.check_edit(a, current, "w2")

        # Closing a key leaves an already admitted method free to finish.
        # This gives a separate test of the local gate after directory zero.
        held = std.create(b, "w1", replacement, "held")
        gate = volume / "hold"
        gate.write_text("w1:held")
        with ThreadPoolExecutor(1) as executor:
            try:
                edit = executor.submit(std.check_edit, a, held, "w1")
                std.until(lambda: (volume / "inside").exists(), bool, "old edit entered")
                require(lab.read(volume / "inside") == held, held)
                require(b.request({"Release": held}, "held") == {"Released": True}, held)
                require(b.request("State", "held") == {"State": "Closed"}, held)
                busy = retire(w, replacement, 0, calls=1)
                blocked = planned_refusal(w, replacement, "bound_calls_remain", "remove", "agent")
                require(not edit.done(), busy)
            finally:
                gate.unlink(missing_ok=True)
            edit.result(timeout=5)
        ready = std.until(lambda: w.network()["planned_retirements"],
                          lambda rows: any(row["instance"] == replacement
                                           and row["admission_closed"]
                                           and row["bound_calls"] == 0
                                           and row["reason"] is None for row in rows),
                          "the last invocation releases the closed activation")
        removed = w.command("remove", "agent")
        require(removed["removed"] == "agent" and removed["state"]["pid"] == w.process.pid,
                removed)
        require(std.instance_map(b, 1) == {"w2": current["instance"]}, current)
        require(b.request("State", "held") == {"State": "Closed"}, held)
        rows = audit(volume)
        require([r["value"] for r in rows if r["binding"]["key"] == held["key"]] == [1, 2], rows)
        phase(b, current, "Active")
        terminate_fixture(hosts["w2"])
        for name in ("c1", "c2", "w1", "registry"):
            hosts[name].stop()
        return dict(before=before, owning=owning, fresh=fresh, blocked=blocked,
                    active=active, empty=empty, busy=busy, ready=ready,
                    original=old, replacement=replacement,
                    migrated=current, removed=removed, rows=rows,
                    processes={name: h.boots for name, h in hosts.items() if h.boots})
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
    rollout = planned_rollout(work / "rollout", dist, images)
    print(f"{number} | planned replacement and removal waited for retirement", flush=True)
    record("completed", live=0)
    if report:
        lab.write_json(report / f"handoff-{number}.json",
                       dict(host=lab.sha(lab.PROGRAM), sdk=lab.cli("sdk-id"), images=images,
                            processes=processes, local=local, rollout=rollout, steps=steps))
