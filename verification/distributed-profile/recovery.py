"""Fenced recovery and authority rollback using independent Profile hosts."""
from concurrent.futures import ThreadPoolExecutor

import lab
from lab import require
from asymmetric import together
from handoff import audit, checkpoint, failed, FRONTS, phase, successor, volume_at
import standard as std


AUTHORITY = "fixture-documents"


def configure(work, journal, witness, name, config):
    if name == "registry":
        return
    bridge = config["bridge"]
    bridge["timeout_ms"] = 6000
    if name == "p1":
        config["plugins"][0]["config"] = dict(
            path=str(work / "volume"), witness=str(witness), authority=AUTHORITY,
            journal=str(journal),
        )
        for client in bridge["directory"]["clients"]:
            if client["id"] in std.WORKERS:
                client.update(handoff=True, recovery=True)
        return
    bridge["pools"][0]["handoff"] = True
    if name == "w3":
        bridge["deadline_clock_skew_ms"] = 1000
    if name != "c4":
        bridge["pools"][0]["recovery"] = AUTHORITY
    for plugin in config["plugins"]:
        if plugin["id"] == "agent":
            plugin["config"] = dict(node=name, journal=str(journal))
            if name == "w1":
                plugin["name"] = "agent-owner"
        elif plugin["id"] == "controller":
            plugin["config"] = str(journal)


def recover(host, old, target, evidence):
    return host.request({"Recover": [old, target, evidence]}, old["key"]["key"])


def mixed_pools(hosts, record):
    front = hosts["c1"]
    links = front.network()["links"]
    pools = {}
    for worker in std.WORKERS:
        pools[worker] = sorted(row["name"] for row in links[worker]["services"]
                               if row["key"] == "bridge.routing")
        require(pools[worker] == ["agents", "other-agents"], pools[worker])
    old_id = std.instance_map(front, 3, who="blue-one")["w2"]
    binding = std.create(front, "w2", old_id, "ordinary", who="blue-one")
    std.check_edit(hosts["c2"], binding, "w2", who="blue-one")
    record("ordinary and recovery pools on the same providers", pools=pools, binding=binding)


def deadline_facts(hosts, ids, record):
    c = hosts["c1"]
    local = c.request({"CallFacts": [ids["w3"], 0]})
    require(local == {"CallFacts": {"execution": "unknown", "termination": "deadline"}}, local)
    # The authenticated remote rejects the wire request before dispatch
    # under its configured conservative skew margin.
    remote = c.request({"CallFacts": [ids["w3"], 450]})
    require(remote == {"CallFacts": {"execution": "not-started", "termination": "rejected"}}, remote)
    record("wait termination and execution evidence distinguished", local=local, remote=remote)


def live_predecessor(hosts, ids, old, journal, record):
    a, b, c, legacy = (hosts[n] for n in FRONTS)
    key = old["key"]["key"]
    gate = journal / "hold"
    gate.write_text(f"w1:{key}")
    try:
        with ThreadPoolExecutor(1) as executor:
            pending = executor.submit(a.request, {"TimedEdit": 600}, key)
            std.until(lambda: (journal / "inside").exists(), bool, "old image entered")
            require(lab.read(journal / "inside") == old, old)
            failed(pending.result(timeout=6), "unknown")
        failed(recover(b, old, ids["w2"], "journal:1"), "denied")
        phase(c, old, "Active")
        failed(recover(legacy, old, ids["w2"], "journal:1"), "unsupported")
        proof = b.request({"RecoveryCheckpoint": [old, [ids["w2"], ids["w3"]]]}, key)["Evidence"]
        failed(recover(c, old, ids["w2"], "journal:999"), "denied")

        choices = {"c2": ids["w2"], "c3": ids["w3"]}
        attempts = together(choices, lambda name: recover(hosts[name], old, choices[name], proof))
        winners = [(name, reply["Binding"]) for name, reply in attempts.items() if "Binding" in reply]
        require(len(winners) == 1, attempts)
        winner, binding = winners[0]
        require(binding == successor(old, choices[winner]), attempts)
        loser, = [reply for name, reply in attempts.items() if name != winner]
        failed(loser, "stale")
        phase(b, binding, "Active")
        target, = [node for node, iid in ids.items() if iid == binding["instance"]]
        std.check_edit(b, binding, target)
        failed(c.request({"Delayed": old}, key), "fenced")
        old_status = hosts["w1"].network()["planned_retirements"]
        require(any(row["instance"] == old["instance"] and row["bound_calls"] == 1
                    for row in old_status), old_status)
    finally:
        gate.unlink(missing_ok=True)
    std.until(hosts["w1"].network, lambda status: all(
        row["instance"] != old["instance"] or row["bound_calls"] == 0
        for row in status["planned_retirements"]), "old invocation actually exited")
    failed(a.request({"Probe": {"Replay": old}}, key), "stale")
    rows = [row for row in audit(journal) if row["binding"]["key"]["key"] == key]
    require([row["writer"] for row in rows] == ["w1", None, target], rows)
    record("live predecessor fenced with an admitted call",
           old=old, current=binding, attempts=attempts, pending=old_status, rows=rows)


def killed_predecessor(hosts, ids, old, journal, record):
    a, b, c = (hosts[name] for name in FRONTS[:3])
    key = old["key"]["key"]
    inside, gate = journal / "inside", journal / "hold"
    inside.unlink(missing_ok=True)
    gate.write_text(f"w1:{key}")
    try:
        with ThreadPoolExecutor(1) as executor:
            pending = executor.submit(a.request, {"TimedEdit": 600}, key)
            std.until(inside.exists, bool, "pre-crash image entered")
            require(lab.read(inside) == old, old)
            failed(pending.result(timeout=6), "unknown")
        failed(b.request({"TimedPrepare": [old, 450]}, key), "unknown")
        phase(c, old, "Draining")
        hosts["w1"].kill()
    finally:
        gate.unlink(missing_ok=True)
    std.view(b, 2)
    phase(b, old, "Draining")
    failed(b.request({"Probe": {"Prepare": old}}, key), "route-unavailable")
    failed(recover(b, old, ids["w2"], "journal:999"), "denied")
    proof = b.request({"RecoveryCheckpoint": [old, [ids["w2"]]]}, key)["Evidence"]
    failed(recover(c, old, ids["w3"], proof), "denied")
    binding = recover(c, old, ids["w2"], proof)["Binding"]
    require(binding == successor(old, ids["w2"]), binding)
    std.check_edit(b, binding, "w2")
    failed(recover(b, old, ids["w3"], proof), "stale")
    rows = [row for row in audit(journal) if row["binding"]["key"]["key"] == key]
    require([row["writer"] for row in rows] == ["w1", None, "w2"], rows)
    record("lost predecessor recovered without Ready", old=old, current=binding, rows=rows)
    return binding


def reject_rollback(hosts, volume, witness, old_image, binding, record):
    p, b = hosts["p1"], hosts["c2"]
    file = volume / "bindings"
    current = file.read_bytes()
    latest = lab.read(witness / "stamp")
    require(lab.read(file)["stamp"] == latest, latest)
    p.stop()
    file.write_bytes(old_image)
    require(lab.read(file)["stamp"]["revision"] < latest["revision"], latest)
    refused = std.reject(p.start, "directory authority continuity is unconfirmed")
    p.kill()
    key = binding["key"]["key"]
    std.until(b.network, lambda status: not status["directory"], "stale authority unavailable")
    failed(b.request({"Probe": "Lookup"}, key), "directory-unavailable")
    require(lab.read(witness / "stamp") == latest, "a rollback modified the witness")
    file.write_bytes(current)
    p.start()
    b.ready("w2")
    phase(b, binding, "Active")
    std.check_edit(b, binding, "w2")
    record("stale directory image refused by independent witness",
           retained=latest, response=refused, binding=binding)


def planned_on_recovery_pool(hosts, ids, record):
    client = hosts["c4"]
    old = std.create(client, "w2", ids["w2"], "planned")
    require(client.request({"Prepare": old}, "planned") == "Prepared", old)
    checkpoint(client, old, 1)
    current = client.request({"Commit": [old, ids["w3"]]}, "planned")["Binding"]
    require(current == successor(old, ids["w3"]), current)
    std.check_edit(client, current, "w3")
    record("planned handoff from a client without recovery capability", old=old, current=current)


def exercise(work, dist, images, report, number):
    steps = []

    def record(step, **detail):
        steps.append(dict(step=step, **detail))
        print(f"{number} | {step}", flush=True)

    journal = volume_at(work)
    witness = work / "witness"
    witness.mkdir()
    hosts = std.prepare(work, dist, images, fronts=FRONTS,
                        configure=lambda name, cfg: configure(work, journal, witness, name, cfg))
    volume = work / "volume"
    initial = dict(authority=AUTHORITY, revision=0)
    lab.write_json(witness / "stamp", initial)
    lab.write_json(volume / "bindings", dict(records=[], sealed=[], stamp=initial))
    try:
        for name in ("registry", "p1", *std.WORKERS, *FRONTS):
            hosts[name].start()
        for name in FRONTS:
            hosts[name].ready(*std.WORKERS)
        mixed_pools(hosts, record)
        ids = std.instance_map(hosts["c1"], 3)
        deadline_facts(hosts, ids, record)
        live = std.create(hosts["c1"], "w1", ids["w1"], "live")
        killed = std.create(hosts["c1"], "w1", ids["w1"], "killed")
        old_image = (volume / "bindings").read_bytes()
        live_predecessor(hosts, ids, live, journal, record)
        binding = killed_predecessor(hosts, ids, killed, journal, record)
        reject_rollback(hosts, volume, witness, old_image, binding, record)
        planned_on_recovery_pool(hosts, ids, record)
        rows = audit(journal)
        record("completed", writes=sum(row["writer"] is not None for row in rows))
        if report:
            lab.write_json(report / f"recovery-{number}.json",
                           dict(host=lab.sha(lab.PROGRAM), sdk=lab.cli("sdk-id"),
                                steps=steps, rows=rows))
    finally:
        for host in hosts.values():
            host.kill()
