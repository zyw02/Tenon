"""Black-box scenario for the released kernel CLI on an isolated loopback network.

The existing embedded driver cannot start, kill or inspect the standalone
executable. This driver supplies deployment inputs and faults. All artifact
and host operations go through kernel, never through a second host API.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from copy import deepcopy
import asyncio
import json
from pathlib import Path
from secrets import token_hex
import select
from threading import Barrier, Event
import socket
import subprocess as sp
import time

import lab
from lab import require

SOURCES = Path(__file__).resolve().parent / "fixtures"
FRONTS = ("c1", "c2")
WORKERS = ("w1", "w2", "w3")
CLIENTS = (*FRONTS, *WORKERS)
NODES = ("registry", "p1", *CLIENTS)
EXECUTION = dict(blockingWorkers=2, queueCapacity=12, queueBytes=262144, timeoutMs=3000)
IMAGES = ("registry", "inventory", "controller", "agent", "ingress", "store")


def build(dist):
    sources = {name: SOURCES / f"{name}.rs" for name in (*IMAGES, "reader")}
    sources["site-provider"] = lab.ROOT / "sdk/interop/tests/site_provider.rs"
    sources["agent-v2"] = SOURCES / "agent.rs"
    return {name: lab.build(name, src, dist) for name, src in sources.items()}


def ports(workers=WORKERS, *, builtin=False):
    # Profiles carry host:port strings. UDP and TCP can share the same number,
    # which would make a registry look like a preconfigured worker endpoint.
    with ExitStack() as stack:
        def reserve(kind):
            s = stack.enter_context(socket.socket(socket.AF_INET, kind))
            s.bind(("127.0.0.1", 0))
            return "127.0.0.1:" + str(s.getsockname()[1])

        registry = None if builtin else reserve(socket.SOCK_DGRAM)
        result = {} if builtin else {"registry": registry}
        for name in (workers if builtin else ("p1", *workers)):
            endpoint = reserve(socket.SOCK_STREAM)
            # Keep the colliding TCP socket bound until every choice is made.
            if endpoint == registry:
                endpoint = reserve(socket.SOCK_STREAM)
            result[name] = endpoint
    return result


def row(name, **settings):
    return dict(id=name, name=name, **settings)


def profile(name, addresses, volume, identities, *, fronts=FRONTS, builtin=False, store=None):
    if name == "registry":
        return [row("registry", config=addresses[name])]

    def cert(file):
        return str(identities / name / (file + ".der"))

    def peer(node):
        return dict(id=node, certificate=cert(node))

    bridge = dict(id=name, scope="lab", timeout_ms=1800,
                  tls=dict(ca=cert("ca"), certificate=cert(name), key=cert(name + ".key")))
    if name == "p1":
        bridge["directory"] = dict(kind="serve", plugin="store", listen=addresses[name],
                                   clients=[peer(n) for n in (*fronts, *WORKERS)])
        return dict(plugins=[row("store", config=str(volume))], bridge=bridge, execution=EXECUTION)

    front = name in fronts
    if builtin:
        # The binding backend is deployment configuration, independent of the plugins.
        if store is not None:
            require(volume is None, "network storage cannot use a binding file")
            bridge["bindings"] = store.profile(identities / name)
        else:
            bridge["bindings"] = dict(kind="shared-file", path=str(volume.resolve()))
        plugins = []
    else:
        # Workload identity survives a plugin reload. A replacement workload
        # receives a new incarnation even when the node name is reused.
        source = dict(registry=addresses["registry"], id=name, incarnation=token_hex(12),
                      role="front" if front else "worker", address=addresses.get(name))
        scheduling = dict(maxInFlight=3, queueCapacity=32, queueBytes=1048576, timeoutMs=3000,
                          replicas=dict(min=1, max=1), scaling="fixed")
        plugins = [row("inventory", config=source, scheduling=scheduling)]
        bridge["source"] = "inventory"
        bridge["directory"] = dict(kind="connect", **peer("p1"), server="p1.test",
                                   address=addresses["p1"])
    permission = dict(callers=["controller"]) if front else dict(provider="agent")
    pools = {"agents": "tenant", "other-agents": "tenant-b"}
    bridge["pools"] = [
        dict(name=pool, namespace=tenant, service="fixture.document", issuer="fixture",
             target="documents", methods=["edit", "edits", "location"], **permission)
        for pool, tenant in pools.items()
    ]
    if front:
        plugins.extend([row("controller", discover=["fixture.*"]), row("ingress")])
        bridge["peers"] = [dict(**peer(n), server=n + ".test", imports=list(pools),
                                retain_bound_calls=True) for n in WORKERS]
        bridge["issuers"] = [dict(plugin="ingress", service="fixture.ingress", issuer="fixture")]
        require(all(addresses[n] not in json.dumps((bridge, plugins)) for n in WORKERS if n in addresses),
                "an ingress profile must not know a worker's address")
    else:
        plugins.append(row("agent", config=name))
        bridge["listen"] = addresses[name]
        bridge["peers"] = [dict(**peer(n), exports=list(pools), retain_bound_calls=True)
                           for n in fronts]
    config = dict(plugins=plugins, bridge=bridge)
    if builtin:
        config["execution"] = EXECUTION
    return config


def until(read, ready, description, seconds=12):
    """Only read-only observations may be retried. Never repeat a write."""
    deadline = time.monotonic() + seconds
    while True:
        value = read()
        if ready(value):
            return value
        if time.monotonic() >= deadline:
            raise RuntimeError(f"timeout waiting for {description}: {value}")
        time.sleep(.04)


def route_ready(info, node, imports):
    link = info["links"].get(node, {})
    announced = {s["name"] for s in link.get("services", []) if s["key"] == "bridge.routing"}
    return link.get("ready") and announced == set(imports)


def observed_member(observer, peer, *, draining=False):
    """Check this workload's grant. Other peers may advance the same source revision."""
    incarnation = peer.config["plugins"][0]["config"]["incarnation"]
    link = until(lambda: observer.network()["links"].get(peer.name, {}),
                 lambda row: row.get("ready") and row.get("incarnation") == incarnation
                 and row.get("draining") is draining,
                 f"{observer.name} to apply {peer.name} incarnation {incarnation}")
    return {key: link[key] for key in ("incarnation", "epoch", "draining")}


class Host:
    def __init__(self, work, name, config, dist, images):
        self.name = name
        self.folder = work / name
        self.folder.mkdir()
        self.flags = ["--profile", name, "--plugins", self.folder]
        self.config = config
        self.process = None
        self.boots = []
        self.import_profile(config)
        rows = config["plugins"] if isinstance(config, dict) else config
        self.expected = {r["id"]: r["name"] for r in rows if not r.get("disabled")}
        for package in self.expected.values():
            digest = images[package]
            lab.cli("check", package, "--sha256", digest, "--dist", dist, *self.flags)
            lab.approve(dist, package, digest, False, self.folder, name)

    def import_profile(self, config):
        path = self.folder.parent / (self.name + ".json")
        lab.write_json(path, config)
        text = lab.cli("profile", self.name, "--file", path, "--plugins", self.folder)
        require(json.loads(text) == config, "profile round trip")

    def command(self, *args):
        require(self.process and self.process.poll() is None, f"{self.name} exited")
        return json.loads(lab.cli(*args, *self.flags))

    def status(self):
        return self.command("status")

    def network(self):
        return self.status()["bridge"]

    def ready(self, *peers):
        bridge = self.config["bridge"]
        grants = {p["id"]: p for p in bridge.get("peers", [])}
        group = bridge.get("peer_group", {})

        def connected(info):
            return (info["directory"] and info["source"]["state"] == "applied"
                    and all(route_ready(info, n, grants.get(n, group).get("imports", []))
                            for n in peers))
        return until(self.network, connected, f"{self.name} links to {peers}")

    def call(self, service, method, *params):
        payload = None if not params else params[0] if len(params) == 1 else params
        return self.command("call", service, method, json.dumps(payload))["result"]

    def request(self, op, key="doc", who="red-one"):
        return self.call("fixture.ingress", "submit", who, key, op)

    def source(self, mode):
        return self.call("fixture.source", "set", mode)

    def start(self):
        require(self.process is None, f"already running {self.name}")
        bridge = self.config.get("bridge", {}) if isinstance(self.config, dict) else {}
        cwd = self.folder if bridge.get("bindings", {}).get("kind") == "etcd" else None
        with (self.folder / "stderr").open("a") as errors:
            p = self.process = sp.Popen([lab.PROGRAM, "serve", *self.flags], stdout=sp.PIPE,
                                        stdin=sp.DEVNULL, stderr=errors, text=True, cwd=cwd)
        require(select.select([p.stdout], [], [], 15)[0], f"{self.name} failed to start")
        line = p.stdout.readline()
        if not line:
            raise RuntimeError(f"{self.name} startup: " + (self.folder / "stderr").read_text())
        first = json.loads(line)
        require(first["pid"] == p.pid and first["state"] == "started"
                and first["selected"] == sorted(self.expected), first)
        require(Path(f"/proc/{p.pid}/exe").samefile(lab.PROGRAM), "wrong executable")
        status = self.status()
        live = {r["id"]: r["inode"] for r in status["mapped"] if not r["quarantine"]}
        require(status["pid"] == p.pid and status["children_scan_ok"] is True
                and status["children"] == [] and status["threads"] and status["selected"] == self.expected
                and live.keys() == self.expected.keys()
                and set(live.values()) == set(status["proc_inodes"])
                and len(live) == len(status["mapped"]), status)
        self.boots.append(dict(pid=p.pid, images=live, children_scan_ok=status["children_scan_ok"],
                               children=status["children"], threads=len(status["threads"])))
        return self

    def stop(self):
        reply = self.command("stop")
        p = self.process
        require(p.wait(timeout=12) == 0 and reply["state"] == "stopped"
                and not reply["selected"] and not reply["loaded"], reply)
        p.stdout.close()
        self.process = None
        return reply

    def kill(self):
        p = self.process
        if p is not None:
            if p.poll() is None:
                p.kill()
            p.wait(timeout=10)
            p.stdout.close()
            self.process = None


def prepare(work, dist, images, *, fronts=FRONTS, configure=None):
    identities = work / "identities"
    clients = (*fronts, *WORKERS)
    sp.run(["sh", lab.ROOT / "bridge/verification/identities.sh", identities, "p1", *clients],
           check=True, capture_output=True)
    volume = work / "volume"
    volume.mkdir()
    lab.write_json(volume / "bindings", [])
    addresses = ports()
    def config(name):
        document = profile(name, addresses, volume, identities, fronts=fronts)
        if configure:
            configure(name, document)
        return document

    return {n: Host(work, n, config(n), dist, images)
            for n in ("registry", "p1", *clients)}


def reject(action, *reasons):
    try:
        result = action()
    except RuntimeError as err:
        error = str(err).strip()
        require(any(reason in error for reason in reasons), error)
        return error
    raise RuntimeError(f"expected {reasons}, got success: {result}")


def complete_view(snapshot, count, draining=0):
    rows = snapshot["candidates"]
    coverage = (snapshot.get("observation") or {}).get("coverage", {})
    return (not snapshot["unconfirmed"] and len(rows) == count
            and not any(coverage.values())
            and sum(c["draining"] for c in rows) == draining)


def view(host, count, draining=0, who="red-one"):
    return until(lambda: host.request("View", who=who)["View"],
                 lambda s: complete_view(s, count, draining),
                 f"{count} candidates, {draining} draining on {host.name}")


def instance_map(host, size, who="red-one"):
    candidates = view(host, size, who=who)["candidates"]
    instances = [row["instance"] for row in candidates]
    result = {host.request({"Location": i}, who=who)["Location"]: i for i in instances}
    require(len(set(instances)) == len(result) == size, result)
    return result


def count(host, instance, who="red-one"):
    return host.request({"Edits": instance}, who=who)["Count"]


def check_edit(host, binding, node, create=False, who="red-one"):
    subject = {"red-one": "author", "red-two": "reviewer", "blue-one": "other-editor"}[who]
    key = binding["key"]["key"]
    answer = host.request({"Edit": create}, key, who)
    require(answer == {"Edit": [node, binding, subject]}, answer)


def create(host, node, instance, key="doc", who="red-one"):
    binding = host.request({"Claim": instance}, key, who)["Binding"]
    require(binding["key"]["key"] == key and binding["instance"] == instance, binding)
    check_edit(host, binding, node, True, who)
    return binding


def profile_checks(host, record):
    rejections = []

    def bad(edit, reason, structural=True):
        config = deepcopy(host.config)
        edit(config["bridge"])
        if structural:
            reject(lambda: host.import_profile(config), reason)
        else:
            host.import_profile(config)
            result = sp.run([lab.PROGRAM, "serve", *host.flags], text=True, capture_output=True,
                            timeout=10)
            require(result.returncode > 0 and reason in result.stderr and not result.stdout,
                    (result.returncode, result.stdout, result.stderr))
            host.import_profile(host.config)
        rejections.append(reason)

    for beat, idle in ((0, 4000), (500, 500), (2000, 500), (1, 86_400_001)):
        bad(lambda b: b.update(liveness=dict(heartbeat_ms=beat, idle_ms=idle)),
            "invalid bridge limits")
    for invalid in (dict(idle_ms=5000), dict(heartbeat_ms=250, idle_ms=5000, timeout_ms=50)):
        bad(lambda b: b.update(liveness=invalid), "kernel:")
    bad(lambda b: b.update(source="missing"), "undefined profile component")
    bad(lambda b: b["peers"].append(b["peers"][0]), "repeated bridge peer")
    bad(lambda b: b["peers"][0].update(exports=["agents"]), "pool directions")
    # One pool can mix local and remote instances. Check the image's
    # declared service when assigning its local provider.
    bad(lambda b: b["pools"][0].update(provider="controller"), "missing approved export fixture.document", False)
    bad(lambda b: b["pools"][0].update(handoff=True, target=None), "invalid routing pool")
    bad(lambda b: b["pools"][0].update(handoff=True, issuer=None), "invalid routing pool")
    bad(lambda b: b.update(directory=None), "invalid routing pool")
    bad(lambda b: b["pools"][0].update(provider="controller", callers=[], watch_interval_ms=100),
        "invalid routing pool")
    for ms in (0, 99, 1001):
        bad(lambda b: b["pools"][0].update(watch_interval_ms=ms), "invalid routing pool")
    bad(lambda b: b["peers"][0].update(certificate=b["tls"]["certificate"]),
        "one TLS leaf", False)
    bad(lambda b: b["pools"][0].update(target=None), "strongly bound methods", False)
    bad(lambda b: b["pools"][0].update(methods=["missing"]), "undeclared route method", False)
    bad(lambda b: b["issuers"][0].update(plugin="controller"), "own service", False)
    bad(lambda b: b.update(peer_group=dict(pins="pins", capacity=2, server_suffix="test")), "invalid peer group")
    for invalid in (dict(blockingWorkers=0), dict(queueBytes=0), dict(timeoutMs=0)):
        changed = deepcopy(host.config)
        changed["execution"] = dict(EXECUTION, **invalid)
        reject(lambda: host.import_profile(changed), "kernel:")
        rejections.append("execution")
    record("invalid profiles rejected", cases=len(rejections), checked=rejections)


def classify(host, operation, expected, key="doc"):
    response = host.request({"Probe": operation}, key)
    kind, message = response["Failure"]
    require(kind == expected and bool(message), response)
    return message


def authorizations(a, w1, old, red, record):
    before = count(a, old)
    require(a.request("Scope") == {"Visible": ["fixture.ingress", "fixture.source"]},
            "ambient discovery crossed a reserved name")
    reject(lambda: w1.call("fixture.document", "edit", True), "affinity: Denied")
    reject(lambda: a.request({"Direct": old}), "affinity: Denied")
    reject(lambda: a.request("UndeclaredPool"), "undeclared routed dependency")
    reject(lambda: a.request("View", who="expired"), "affinity: Denied")
    reject(lambda: a.request("View", who="bad-issuer"), "affinity: Denied")
    reject(lambda: a.request("View", who="invalid"), "invalid fixture credential")
    reject(lambda: a.call("fixture.controller", "dispatch", "doc", "Forge"), "affinity: Denied")
    reject(lambda: a.request("Forge"), "affinity: Denied")
    reject(lambda: a.request({"Replay": red}, who="blue-one"), "affinity: Denied")
    reject(lambda: a.request({"Replay": red}, key="wrong"), "affinity: Denied")
    reject(lambda: a.request({"Replay": dict(red, generation=2)}),
           "affinity: Stale", "affinity: Denied")
    classify(a, {"Direct": old}, "denied")
    classify(a, {"Replay": dict(red, generation=red["generation"]+1)}, "stale")
    classify(a, {"Deadline": old}, "deadline")
    classify(a, {"Watch": view(a, 1)}, "deadline")
    mimic = a.request("Mimic")
    require(mimic == {"Failure": ["other", "remote execution outcome unknown"]}, mimic)
    timing = a.network()["timing"]
    require(timing == dict(timeout_ms=1800, handshake_ms=1800, heartbeat_ms=450, idle_ms=5400),
            "a Profile without explicit link timing changed behavior")
    record("typed failures inside images", denied=1, stale=1, deadline=2, mimic=mimic, timing=timing)
    require(count(a, old) == before, "a denied write reached the provider")
    changed = deepcopy(a.config)
    changed["bridge"]["scope"] = "other"
    a.import_profile(changed)
    reject(lambda: a.command("load", "controller"), "bridge configuration changed")
    changed = dict(a.config, execution=EXECUTION)
    a.import_profile(changed)
    reject(lambda: a.command("load", "controller"), "execution budget changed")
    a.import_profile(a.config)
    require(a.request("Lookup")["Owner"] == red, "failed import changed existing grants")
    record("authorization and isolation", negative_cases=13, unintended_writes=0)


def scale_out(hosts, a, old, red, record):
    before = count(a, old)
    active, done = Event(), Event()

    def stream():
        sent = 0
        while not done.is_set() or sent < 12:
            check_edit(a, red, "w1")
            sent += 1
            active.set()
            require(sent < 1200, "expansion stalled")
        return sent

    with ThreadPoolExecutor(3) as pool:
        writes = pool.submit(stream)
        try:
            require(active.wait(timeout=5), "traffic did not start")
            w2 = pool.submit(hosts["w2"].start)
            b = pool.submit(hosts["c2"].start).result()
            w2.result().ready("c1", "c2")
            initial = b.ready("w1", "w2")
            require(initial["probes"] == 0 and initial["source"]["plugin"] == "inventory", initial)
            # No enumeration or location hints are given to this new client.
            check_edit(b, red, "w1", who="red-two")
            cold = b.network()
            require(cold["probes"] == 1, cold)
            check_edit(b, red, "w1", who="red-two")
            warm = b.network()
            require(warm["probes"] == 1 and warm["hits"] > cold["hits"], warm)
        finally:
            done.set()
        sent = writes.result()
    require(count(b, old) == before + sent + 2, "lost or duplicated edit during expansion")
    current = instance_map(a, 2)
    require(current["w1"] == old and instance_map(b, 2) == current, "replicas disagree")
    record("cold entry and continued traffic", original=red, workers=current,
           probes=[initial["probes"], cold["probes"], warm["probes"]],
           expected=sent+2, executed=count(b, old)-before, member_revision=initial["revision"])
    return b, current


def race_claim(a, b, current):
    start = Barrier(2)

    def race(host, candidate):
        start.wait(5)
        return host.request({"Claim": candidate}, key="race")["Binding"]

    with ThreadPoolExecutor(2) as pool:
        left = pool.submit(race, a, current["w1"])
        right = pool.submit(race, b, current["w2"])
        winner = left.result()
        require(winner == right.result() and winner["instance"] in current.values(), winner)
    return winner


def compete(a, b, current, red, record):
    winner = race_claim(a, b, current)
    require(a.request({"Release": winner}, "race") == {"Released": True}, "release")
    reject(lambda: b.request({"Claim": current["w2"]}, "race"), "affinity: Closed")
    classify(b, {"Claim": current["w2"]}, "closed", "race")
    blue_id = instance_map(b, 2, who="blue-one")["w2"]
    blue = create(b, "w2", blue_id, who="blue-one")
    require(blue["key"]["key"] == red["key"]["key"]
            and blue["key"]["isolation"] != red["key"]["isolation"], blue)
    check_edit(a, blue, "w2", who="blue-one")
    check_edit(b, red, "w1")
    record("first claim race, tombstone, same key across tenants", winner=winner, other=blue)
    return blue


def discovery_faults(a, b, red, record):
    before = count(a, red["instance"])
    for mode in ("bad", "offline", "omit:w1"):
        a.source(mode)
        if mode.startswith("omit"):
            until(a.network, lambda s: "w1" not in s["links"], "withdraw one worker")
            require(set(instance_map(a, 1)) == {"w2"}, "removed endpoint visible")
        else:
            until(a.network, lambda s: s["source"]["state"] == "rejected", mode)
            view(a, 0)
        reject(lambda: a.request({"Edit": False}), "routing: Unavailable")
        a.source("")
        a.ready("w1", "w2")
    stats = a.call("fixture.source", "stats")
    require(all(x > 0 for x in stats), stats)
    previous = a.network()["revision"]
    a.command("remove", "inventory")
    until(a.network, lambda s: s["source"]["state"] == "waiting", "source removal")
    view(a, 0)
    reject(lambda: a.request({"Edit": False}), "routing: Unavailable")
    classify(a, {"Replay": red}, "route-unavailable")
    require(count(b, red["instance"]) == before, "withdrawal performed a write")
    a.command("load", "inventory")
    fresh = a.ready("w1", "w2")
    require(fresh["revision"] > previous and fresh["source"]["plugin"] == "inventory", fresh)
    check_edit(a, red, "w1")
    record("source invalid, offline, partial, removed and reloaded", events=stats[1],
           full_reads=stats[0], wakeups=stats[2], before=previous, after=fresh["revision"])


def lose_directory(hosts, red, record):
    a, b, store = (hosts[n] for n in ("c1", "c2", "p1"))
    old = red["instance"]
    before = count(a, old)
    store.kill()
    for h in (a, b, hosts["w1"], hosts["w2"]):
        until(h.network, lambda s: not s["directory"], "directory withdrawal")
    reject(lambda: b.request("Lookup"), "affinity: Unavailable")
    classify(b, "Lookup", "directory-unavailable")
    reject(lambda: a.request({"Replay": red}), "routing: Unavailable", "affinity: Unavailable")
    reject(lambda: b.request({"Claim": old}, "during-outage"), "Unavailable")
    store.start()
    for h in (a, b, hosts["w1"], hosts["w2"]):
        h.ready()
    require(b.request("Lookup") == {"Owner": red}, "lost binding on directory restart")
    require(a.request("Lookup", "during-outage") == {"Owner": None}, "phantom claim")
    require(count(b, old) == before, "unexpected edit during outage")
    check_edit(b, red, "w1")
    record("directory restart", retained=True, outage_executions=0)


def watch_change(host, baseline, count, change):
    """Follow actual notifications until ready, without polling a second API."""
    def state(view):
        return (view["unconfirmed"], (view.get("observation") or {}).get("coverage"),
                [(c["instance"], c["draining"]) for c in view["candidates"]])

    def follow():
        end = time.monotonic() + 8
        history = [baseline]
        while time.monotonic() < end:
            previous = history[-1]
            current = host.request({"Watch": previous})["View"]
            resync = (current.get("observation") or {}).get("resynced")
            require(current["revision"] > previous["revision"]
                    and (resync or state(current) != state(previous)),
                    (previous, current))
            history.append(current)
            if complete_view(current, count):
                return history
        raise RuntimeError(f"membership did not converge: {history}")

    # Keep the observation independent of the change. Only operate on the
    # other host while watching, without polling status or listing here.
    with ThreadPoolExecutor(1) as pool:
        pending = pool.submit(follow)
        change()
        return pending.result()


def lifecycle(hosts, dist, images, current, red, blue, record):
    a, b, w1, w2, w3 = (hosts[n] for n in ("c1", "c2", "w1", "w2", "w3"))
    old = red["instance"]
    growth = watch_change(a, view(a, 2), 3, lambda: w3.start().ready("c1", "c2"))
    a.ready(*WORKERS)
    b.ready(*WORKERS)
    expanded = instance_map(a, 3)
    require({c["instance"] for c in growth[-1]["candidates"]} == set(expanded.values()), growth)
    require(all(expanded[n] == i for n, i in current.items()), "expansion changed identities")
    third = create(a, "w3", expanded["w3"], "third")
    check_edit(b, third, "w3")
    leases = hosts["registry"].call("fixture.leases", "observed")
    require(set(leases) == set(CLIENTS), leases)

    prior = observed_member(b, w2)
    w1.source("drain")
    for h in (a, b):
        observed_member(h, w1, draining=True)
        draining = view(h, 3, draining=1)
        require([c["instance"] for c in draining["candidates"] if c["draining"]] == [old], draining)
        reject(lambda: h.request({"Claim": old}, "drain"), "routing: Draining")
        classify(h, {"Claim": old}, "draining", "drain")
        reject(lambda: h.request({"Location": old}), "routing: Draining")
        check_edit(h, red, "w1")
    w1.source("")
    observed_member(b, w1)
    view(b, 3)
    record("independent scale out, drain", observed=leases, old_owner=old, new=third["instance"],
           watch=growth)

    # Remove an entry while another entry keeps the original binding.
    a.kill()
    check_edit(b, red, "w1")
    # Graceful scale-in must not move a session to the last remaining member.
    w3.stop()
    require(instance_map(b, 2) == current, "wrong survivors")
    reject(lambda: b.request({"Edit": False}, "third"), "routing: Unavailable")
    check_edit(b, blue, "w2", who="blue-one")
    until(lambda: hosts["registry"].call("fixture.leases", "observed"),
          lambda live: set(live) == {"c2", "w1", "w2"}, "expiry of both leases")

    # SIGKILL skips cleanup. Restart with the same node ID and certificate
    # but at a different port. Only the provider's profile knows the new port.
    before = count(b, old)
    w2.kill()
    until(b.network, lambda s: "w2" not in s["links"], "killed worker to expire")
    require(instance_map(b, 1) == {"w1": old}, "stale lease")
    reject(lambda: b.request({"Edit": False}, who="blue-one"), "routing: Unavailable")
    addresses = ports()
    address = next(addr for node, addr in addresses.items()
                   if node in WORKERS and addr != w2.config["bridge"]["listen"])
    w2.config["bridge"]["listen"] = address
    w2.config["plugins"][0]["config"].update(address=address, incarnation=token_hex(12))
    w2.import_profile(w2.config)
    w2.start().ready("c2")
    b.ready("w2")
    active = observed_member(b, w2)
    observed_member(w2, b)
    require(prior["incarnation"] != active["incarnation"] and prior["epoch"] != active["epoch"],
            (prior, active))
    moved = instance_map(b, 2)
    require(moved["w1"] == old and moved["w2"] != current["w2"], moved)
    reject(lambda: b.request({"Edit": False}, who="blue-one"), "routing: Unavailable")
    require(count(b, old) == before and count(b, moved["w2"]) == 0, "old key redirected")
    check_edit(b, red, "w1")
    record("scale in, hard kill, address change", prior=current["w2"], new=moved["w2"],
           links=[prior, active], unintended_writes=0)

    w2_id = moved["w2"]
    fresh = create(b, "w2", w2_id, "fresh")
    unchanged = w2.command("load", "agent")
    require(not unchanged["replaced"] and "revision" not in unchanged, unchanged)
    check_edit(b, fresh, "w2")
    require(images["agent"] != images["agent-v2"], "replacement image was not rebuilt")
    lab.approve(dist, "agent-v2", images["agent-v2"], False, w2.folder, "w2")
    swap = w2.command("load", "agent-v2")
    require(swap["replaced"] and len(swap["state"]["mapped"]) == 2
            and swap["state"]["unmapped"] >= 1, swap)
    next_id = instance_map(b, 2)["w2"]
    require(next_id != w2_id, "a different binary inherited a live instance ID")
    reject(lambda: b.request({"Edit": False}, "fresh"), "routing: Unavailable")
    require(count(b, next_id) == 0, "write reached replacement")
    link = b.network()["links"]["w2"]
    withdrawal = watch_change(b, view(b, 2), 1, lambda: w2.command("remove", "agent"))
    require(withdrawal[-1]["candidates"][0]["instance"] == old, withdrawal)
    require(instance_map(b, 1) == {"w1": old}, "withdrawal not visible")
    reload = watch_change(b, withdrawal[-1], 2, lambda: w2.command("load", "agent"))
    restored = instance_map(b, 2)["w2"]
    require({c["instance"] for c in reload[-1]["candidates"]} == {old, restored}, reload)
    current_link = b.network()["links"]["w2"]
    require(link["ready"] and current_link["ready"] and link["epoch"] == current_link["epoch"],
            (link, current_link))
    require(len({restored, next_id, w2_id, current["w2"]}) == 4, "instance ABA")
    reject(lambda: b.request({"Edit": False}, "fresh"), "routing: Unavailable")
    require(count(b, restored) == 0, "stale call reached restored service")
    create(b, "w2", restored, "restored")
    b.command("remove", "controller")
    reject(lambda: b.request("View"), "service unavailable")
    b.command("load", "controller")
    check_edit(b, red, "w1")
    record("replacement, withdrawal and reload", ids=[w2_id, next_id, restored],
           old_calls_delivered=0, original_session_preserved=True,
           withdrawal=withdrawal, reload=reload, epochs=[link["epoch"], current_link["epoch"]])
    typed_reload(b, w2, red, record)


def typed_reload(entry, worker, surviving, record):
    """A configuration is part of the selection, even for a legacy text reader."""
    def serial(host, plugin):
        mapped = host.status()["mapped"]
        live, = [row for row in mapped if row["id"] == plugin]
        require(live["quarantine"] is None, live)
        return live["serial"]

    def change(host, plugin, **settings):
        profile = deepcopy(host.config)
        slot, = [row for row in profile["plugins"] if row["id"] == plugin]
        slot.pop("config", None)
        slot.update(settings)
        before = serial(host, plugin)
        host.import_profile(profile)
        result = host.command("load", plugin)
        after = serial(host, plugin)
        require(result["replaced"] and before != after, (result, before, after))
        same = host.command("load", plugin)
        require(not same["replaced"] and serial(host, plugin) == after, same)
        return after

    # Both values yield "123" through config_text(). Only the typed artifact
    # can tell the two intents apart. Never route a stale binding to the new one.
    first = change(worker, "agent", config="123")
    old = instance_map(entry, 2)["123"]
    bound = create(entry, "123", old, "typed")
    require(not worker.command("load", "agent")["replaced"], "spurious reactivation")
    check_edit(entry, bound, "123")
    second = change(worker, "agent", config=123)
    current = instance_map(entry, 2)
    require(old != current["123"] and current["w1"] == surviving["instance"], current)
    reject(lambda: entry.request({"Edit": False}, "typed"), "routing: Unavailable")
    executions = count(entry, current["123"])
    require(executions == 0, "prior binding reached a new configuration")

    # Switch between explicit null and omission on the other side of the link.
    # The first session still belongs to the unmodified service instance.
    explicit = change(entry, "controller", config=None)
    check_edit(entry, surviving, "w1")
    omitted = change(entry, "controller")
    check_edit(entry, surviving, "w1")

    # The source expects a JSON object. Quoting that exact object used to
    # produce identical legacy text. Reject the string without retiring the
    # active source, losing its links or publishing the failed candidate.
    wrong = deepcopy(entry.config)
    source, = [row for row in wrong["plugins"] if row["id"] == "inventory"]
    source["config"] = json.dumps(source["config"], sort_keys=True, separators=(",", ":"))
    previous = serial(entry, "inventory")
    epoch = entry.network()["links"]["w1"]["epoch"]
    entry.import_profile(wrong)
    reject(lambda: entry.command("load", "inventory"), "invalid plugin configuration")
    entry.import_profile(entry.config)
    restored = entry.command("load", "inventory")
    active = serial(entry, "inventory")
    require(not restored["replaced"] and previous == active, restored)
    check_edit(entry, surviving, "w1")
    link = entry.network()["links"]["w1"]
    require(link["ready"] and epoch == link["epoch"], link)
    record("typed profile reload", worker_serials=[first, second], entry_serials=[explicit, omitted],
           source_serials=[previous, active], link_epochs=[epoch, link["epoch"]],
           prior=old, current=current["123"], retained=current["w1"], stale_executions=executions)


async def partitions(hosts, work, record):
    """Pause encrypted bytes in *one* direction, with endpoints still alive."""
    from links import DiscoveryReplies, Loopback

    class Faults(Loopback):
        replicas = ("p1", "w1", "c1")

    net = Faults(None, {}, work, record)
    a, w, p, registry = (hosts[n] for n in ("c1", "w1", "p1", "registry"))
    await net.prepare()
    udp = DiscoveryReplies(registry.config[0]["config"])
    try:
        net.destinations["p1"] = int(p.config["bridge"]["directory"]["listen"].split(":")[-1])
        net.destinations["w1"] = int(w.config["bridge"]["listen"].split(":")[-1])
        for h in (a, w):
            spec = deepcopy(h.config)
            spec["bridge"]["directory"]["address"] = net.address(h.name, "p1")
            if h is w:
                spec["plugins"][0]["config"]["address"] = net.address("c1", "w1")
            else:
                spec["plugins"][0]["config"]["registry"] = await udp.start()
                spec["bridge"]["pools"][0]["watch_interval_ms"] = 100
            h.import_profile(spec)
        for h in (registry, p, w, a):
            await asyncio.to_thread(h.start)
        await asyncio.to_thread(w.ready, "c1")
        await asyncio.to_thread(a.ready, "w1")
        iid = (await asyncio.to_thread(instance_map, a, 1))["w1"]
        wire = await asyncio.to_thread(create, a, "w1", iid, "wire")
        counter = await asyncio.to_thread(count, a, iid)
        baseline = await asyncio.to_thread(a.network)
        reads = await asyncio.to_thread(a.call, "fixture.source", "stats")
        udp.loss = 1
        async with asyncio.timeout(6):
            while not udp.dropped:
                await asyncio.sleep(.01)
            observed = udp.forwarded
            while udp.forwarded == observed:
                await asyncio.sleep(.01)
        recovered = await asyncio.to_thread(a.ready, "w1")
        after = await asyncio.to_thread(a.call, "fixture.source", "stats")
        require(udp.dropped == 1 and reads[0] == after[0]
                and recovered["revision"] == baseline["revision"]
                and recovered["links"]["w1"]["epoch"] == baseline["links"]["w1"]["epoch"],
                ("one lost discovery reply interrupted a live service", reads, after, baseline, recovered))
        await asyncio.to_thread(check_edit, a, wire, "w1")
        counter += 1
        record("single lost discovery response", dropped=udp.dropped, full_reads=[reads[0], after[0]],
               epochs=[s["links"]["w1"]["epoch"] for s in (baseline, recovered)])

        # First observe a successful watch refresh, *then* stop only the
        # reply path. The authenticated link and discovery source stay live.
        # A missed probe is neither an empty list nor a change of owner.
        send = asyncio.to_thread
        before = await send(view, a, 1)
        initial = await send(a.network)
        async with asyncio.TaskGroup() as group:
            pending = group.create_task(send(a.request, {"Watch": before}))
            forwarded = await net.round_trip("c1", "w1")
            await asyncio.sleep(.03)
            require(not pending.done(), "watch returned before any loss")
            with net.cut(("w1", "c1")):
                start = time.monotonic_ns()
                partial = (await pending)["View"]
                delay = (time.monotonic_ns() - start) // 1000
                live = await send(a.network)
                require(not partial["candidates"] and partial["unconfirmed"] == 1
                        and live["probes"] >= initial["probes"] + 2
                        and live["failed"] == initial["failed"] + 1
                        and live["deferred"] == initial["deferred"]
                        and live["source"]["state"] == "applied"
                        and live["links"]["w1"]["epoch"] == baseline["links"]["w1"]["epoch"]
                        and live["links"]["w1"]["ready"], (partial, initial, live, forwarded))
                require(await send(a.request, "Lookup", "wire") == {"Owner": wire}, wire)
        full = (await send(a.request, {"Watch": partial}))["View"]
        require(complete_view(full, 1) and full["candidates"][0]["instance"] == iid
                and before["revision"] < partial["revision"] < full["revision"]
                and await send(count, a, iid) == counter, full)
        record("silent provider and recovery", watch_interval_ms=100, notice_us=delay,
               unconfirmed=partial["unconfirmed"], instance=iid, unintended_writes=0,
               forwarded=forwarded, probes=live["probes"] - initial["probes"],
               failed=live["failed"] - initial["failed"], deferred=live["deferred"] - initial["deferred"],
               revisions=[v["revision"] for v in (before, partial, full)])

        # Losing all replies must still withdraw the route while the
        # independently reachable binding directory retains its owner.
        udp.loss = -1
        rejected = await asyncio.to_thread(until, a.network,
            lambda s: s["source"]["state"] == "rejected" and "w1" not in s["links"], "silent registry")
        require(rejected["directory"] and
                await asyncio.to_thread(a.request, "Lookup", "wire") == {"Owner": wire}, rejected)
        await asyncio.to_thread(reject, lambda: a.request({"Edit": False}, "wire"), "Unavailable")
        udp.loss = 0
        restored = await asyncio.to_thread(a.ready, "w1")
        require(restored["revision"] > rejected["revision"] > recovered["revision"]
                and await asyncio.to_thread(count, a, iid) == counter, restored)
        await asyncio.to_thread(check_edit, a, wire, "w1")
        counter += 1
        record("discovery silence and relist", dropped=udp.dropped-1, unintended_writes=0,
               revisions=[s["revision"] for s in (recovered, rejected, restored)])
        for pair, effect in [(("w1", "c1"), 1), (("c1", "w1"), 0), (("p1", "c1"), 0)]:
            with net.cut(pair):
                if effect:
                    error = await asyncio.to_thread(classify, a, {"Replay": wire}, "unknown", "wire")
                else:
                    error = await asyncio.to_thread(reject, lambda: a.request({"Edit": False}, "wire"),
                                                    "outcome unknown", "Unavailable")
            await asyncio.to_thread(a.ready, "w1")
            # A blocked request may arrive *after* a timeout. Inspect the
            # provider instead of guessing from the client's return value.
            observed = await asyncio.to_thread(count, a, iid)
            if pair == ("c1", "w1"):
                require(observed in (counter, counter + 1), "repeated request")
            else:
                require(observed == counter + effect, (pair, observed, counter))
            record("one-way interruption", pair=pair, outcome=error, executions=observed-counter)
            await asyncio.to_thread(check_edit, a, wire, "w1")
            counter = observed + 1
            require(await asyncio.to_thread(count, a, iid) == counter, "late duplicate")
        # Lose a *write* receipt between the binding authority and the
        # provider. The caller may reconcile by key, never by blind retry.
        with net.cut(("p1", "w1")):
            error = await asyncio.to_thread(classify, a, {"Claim": iid}, "unknown", "commit-gap")
        winner = (await asyncio.to_thread(a.request, "Lookup", "commit-gap"))["Owner"]
        require(winner and winner["instance"] == iid, "missing committed claim")
        await asyncio.to_thread(check_edit, a, winner, "w1", True)
        record("lost claim receipt reconciled by key", outcome=error, winner=winner)
        for h in (a, w, p, registry):
            await asyncio.to_thread(h.stop)
    finally:
        udp.close()
        await net.close()


def labels(work, dist, images, record):
    # Exercise the stock site-provider without a binding store or identity
    # issuer, with the same host, network, discovery and ctx implementations.
    certs = work / "identities"
    addresses = ports()
    root = work / "labels"
    root.mkdir()
    hosts = {}
    for n in ("registry", "c1", "w1", "w2"):
        config = profile(n, addresses, None, certs)
        if n != "registry":
            network = config["bridge"]
            del network["directory"]
            network.pop("issuers", None)
            network.update(timeout_ms=12000, liveness=dict(heartbeat_ms=500, idle_ms=4000))
            front = n == "c1"
            permission = dict(callers=["reader"]) if front else dict(provider="site-provider")
            network["pools"] = [dict(name="labels", namespace="site", service="site.labels",
                                     methods=["lookup"], **permission)]
            for peer in network["peers"]:
                peer["imports" if front else "exports"] = ["labels"]
            config["plugins"][1:] = [row("reader") if front else row("site-provider", config=n)]
        hosts[n] = Host(root, n, config, dist, images)
    try:
        c = hosts["c1"]
        for n in ("registry", "c1", "w1", "w2"):
            hosts[n].start()
        def read():
            return c.call("site.reader", "read", 45)

        first = until(read, lambda v: v == ["w1-45", "w2-45"], "both label providers")
        before = until(lambda: c.call("site.reader", "view"), lambda v: complete_view(v, 2),
                       "complete stateless label snapshot")
        require(before["observation"]["origin"], before)
        hosts["w1"].stop()
        until(c.network, lambda s: not s["links"].get("w1", {}).get("ready"), "scale in")
        after = c.call("site.reader", "watch", before)
        require(after["observation"]["resynced"] and after["revision"] > before["revision"]
                and len(after["candidates"]) == 1
                and after["candidates"][0]["instance"] in {v["instance"] for v in before["candidates"]},
                (before, after))
        require(read() == ["w2-45"], "a withdrawn site provider remained visible")
        require(not c.network()["directory"], "unexpected directory")
        timing = c.network()["timing"]
        require(timing == dict(heartbeat_ms=500, idle_ms=4000, timeout_ms=12000, handshake_ms=12000),
                "link timing overwrote application deadlines")
        require(hosts["w2"].network()["timing"] == timing, "asymmetric link timing")
        for n in ("c1", "w2", "registry"):
            hosts[n].stop()
        record("site.labels without affinity or identity", expanded=first, survivor="w2-45",
               timing=timing, before=before, after=after)
    finally:
        for h in hosts.values():
            h.kill()


def group(work, dist, images, record):
    """No list of future node names, static store peers or endpoint addresses."""
    root = work / "group"
    root.mkdir()
    identities = root / "identity"
    volume = root / "volume"
    volume.mkdir()
    lab.write_json(volume / "bindings", [])
    pods = {n: n + token_hex(5) for n in ("c1", "c2", "w1", "w2")}
    tokens = {n: token_hex(10) for n in pods}
    sp.run(["sh", lab.ROOT / "bridge/verification/identities.sh", identities, *pods.values()],
           check=True, capture_output=True)
    addresses = ports()
    registry = Host(root, "registry", profile("registry", addresses, volume, identities), dist, images)
    nodes, trust = {}, {}

    for name, pod in pods.items():
        settings = profile(name, addresses, volume, identities)
        network = settings["bridge"]
        network["id"] = pod
        network["directory"] = dict(kind="local", plugin="store")
        settings["execution"] = EXECUTION
        for purpose, file in {"ca": "ca", "key": pod + ".key", "certificate": pod}.items():
            network["tls"][purpose] = str(identities / pod / (file + ".der"))
        grant = network.pop("peers")[0]
        pins = root / (name + "-trust")
        pins.mkdir()
        trust[name] = pins
        group = {k: v for k, v in grant.items() if k in ("imports", "exports", "retain_bound_calls")}
        network["peer_group"] = dict(**group, pins=str(pins), capacity=8)
        network["timeout_ms"] = 8000
        settings["plugins"][0]["scheduling"]["timeoutMs"] = 8000
        if name in FRONTS:
            network["peer_group"]["server_suffix"] = "test"
        settings["plugins"][0]["config"].update(id=pod, incarnation=tokens[name])
        settings["plugins"].append(row("store", config="mount:" + str(volume)))
        require(all(other not in json.dumps(settings) for other in pods.values() if pod != other),
                "profiles must not predeclare other nodes")
        nodes[name] = Host(root, name, settings, dist, images)

    def pin(dst, src, cert=None, incarnation=None):
        trusted = pods[cert or src]
        name = f"{pods[src]}.{incarnation or tokens[src]}.der"
        path = trust[dst] / name
        tmp = path.with_suffix(".staging")
        tmp.write_bytes((identities / trusted / (trusted + ".der")).read_bytes())
        tmp.replace(path)
        return path

    a, b, w, other = (nodes[n] for n in ("c1", "c2", "w1", "w2"))
    try:
        registry.start()
        a.start()
        w.start()
        until(lambda: registry.call("fixture.leases", "observed"),
              lambda names: set(names) == {pods["c1"], pods["w1"]}, "untrusted nodes listed")
        pin("w1", "c1")
        w_network = until(w.network, lambda s: pods["c1"] in s["links"], "pin appeared")
        pin("c1", "w1", incarnation="stale")
        view(a, 0)
        pin("c1", "w1", cert="w2")
        wrong = until(a.network, lambda s: pods["w1"] in s["links"], "wrong certificate")
        require(not wrong["links"][pods["w1"]]["ready"], "unapproved TLS session")
        unready = a.request("View")["View"]
        require(unready["candidates"] == [] and unready["unconfirmed"] == 0
                and unready["observation"]["coverage"] == dict(connecting=1, unanswered=0, deferred=0),
                unready)
        reject(lambda: a.request({"Location": "unconfirmed-legacy-instance"}), "routing: Unavailable")
        original_pin = pin("c1", "w1")
        initial = a.ready(pods["w1"])
        require(initial["source"]["revision"] == wrong["source"]["revision"]
                and initial["revision"] > wrong["revision"], (initial, wrong))
        old = instance_map(a, 1)["w1"]
        red = create(a, "w1", old)
        a.source("long-poll")
        pending = until(lambda: a.call("fixture.source", "pending"), lambda v: v is not None,
                        "long-running discovery call")
        original_pin.unlink()
        removed = until(a.network, lambda s: pods["w1"] not in s["links"], "pin removal")
        require(removed["source"]["revision"] == initial["source"]["revision"]
                and removed["source"]["state"] == "applied"
                and a.call("fixture.source", "pending") == pending, removed)
        reject(lambda: a.request({"Edit": False}), "routing: Unavailable")
        pin("c1", "w1")
        a.ready(pods["w1"])
        require(a.call("fixture.source", "pending") == pending, "trust check cancelled source wait")
        a.source("")
        require(count(a, old) == 1, "withdrawn route was used")
        check_edit(a, red, "w1")

        for front, provider in (("c1", "w2"), ("c2", "w1"), ("c2", "w2")):
            pin(front, provider)
            pin(provider, front)
        other.start()
        b.start()
        b.ready(pods["w1"], pods["w2"])
        check_edit(b, red, "w1", who="red-two")
        require(instance_map(a, 2) == instance_map(b, 2), "dynamic peers disagree")
        w.command("remove", "store")
        reject(lambda: b.request({"Replay": red}), "Unavailable")
        w.command("load", "store")
        check_edit(b, red, "w1")
        w.command("remove", "inventory")
        until(w.network, lambda s: s["source"]["state"] == "waiting", "source withdrawal")
        w.command("load", "inventory")
        w.ready(pods["c1"], pods["c2"])
        b.ready(pods["w1"])
        check_edit(b, red, "w1")
        limits = {k: h.status()["execution"] for k, h in nodes.items()}
        for key, stats in limits.items():
            require(stats["blockingWorkers"] == 2 and stats["queueCapacity"] == 12
                    and stats["peak"] <= 2 and stats["rejected"] == stats["active"] == stats["queued"] == 0,
                    stats)
        require(all(limits[k]["peak"] > 0 for k in ("c1", "c2", "w1")), limits)
        record("unlisted node names and local directory adapters", nodes=pods, execution=limits,
               first_revision=w_network["revision"], before=wrong["revision"],
               trusted=initial["revision"], removed=removed["revision"],
               unready=unready, same_pending_call=pending, owner=red)
        for h in (a, b, other, w, registry):
            h.stop()
    finally:
        for h in (registry, *nodes.values()):
            h.kill()


def exercise(work, dist, images, report, number):
    started = time.monotonic()
    steps = []

    def record(name, **details):
        elapsed = round(time.monotonic() - started, 3)
        steps.append(dict(step=name, elapsed=elapsed, **details))
        print(f"{number} | {elapsed:.3f}s | {name}", flush=True)

    hosts = prepare(work, dist, images)
    try:
        profile_checks(hosts["c1"], record)
        for name in ("registry", "p1", "w1", "c1"):
            hosts[name].start()
        a = hosts["c1"]
        a.ready("w1")
        hosts["w1"].ready("c1")
        old = instance_map(a, 1)["w1"]
        red = create(a, "w1", old)
        authorizations(a, hosts["w1"], old, red, record)
        b, current = scale_out(hosts, a, old, red, record)
        cursor, expected = view(a, len(current)), view(b, len(current))
        refreshed = b.request({"Watch": cursor})["View"]
        require(refreshed["observation"]["resynced"]
                and cursor["observation"]["origin"] != refreshed["observation"]["origin"]
                == expected["observation"]["origin"]
                and refreshed["revision"] == expected["revision"]
                and {v["instance"] for v in refreshed["candidates"]} == set(current.values()),
                (cursor, expected, refreshed))
        blue = compete(a, b, current, red, record)
        discovery_faults(a, b, red, record)
        lose_directory(hosts, red, record)
        lifecycle(hosts, dist, images, current, red, blue, record)
        for name in ("c2", "w1", "w2", "p1", "registry"):
            hosts[name].stop()
        asyncio.run(partitions(hosts, work, record))
        labels(work, dist, images, record)
        group(work, dist, images, record)
        record("completed", live=0)
        if report:
            lab.write_json(report / f"standard-{number}.json",
                           dict(host=lab.sha(lab.PROGRAM), sdk=lab.cli("sdk-id"), images=images,
                                processes={n: h.boots for n, h in hosts.items()}, steps=steps))
    finally:
        for h in hosts.values():
            h.kill()
