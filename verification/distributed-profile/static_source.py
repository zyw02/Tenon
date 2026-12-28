"""Exercise the kit's fixed inventory through real kernel commands.

The embedded driver cannot observe a prepared SDK or an independently
restarted process. This module only provisions hosts and checks results.
"""
from contextlib import contextmanager
from copy import deepcopy
import socket
import ssl
import subprocess

import lab
from lab import require
import standard as std

SOURCE = "discovery-static"


def build_source(dist):
    # Explicit selection ignores same-named files in the working directory.
    lab.cli("build", SOURCE, "--standard", "--dist", dist)
    image, _ = lab.package_files(dist, SOURCE)
    digest = lab.sha(image)
    require(lab.package_manifest(dist, SOURCE)["dylib"]["sha256"] == digest, SOURCE)
    std.reject(lambda: lab.cli("build", "absent", "--standard", "--dist", dist),
               "not in this SDK")
    std.reject(lambda: lab.cli("build", SOURCE, "--standard", "--src", "absent"),
               "cannot be combined")
    return digest


def build(dist, *, plugin=False):
    files = {name: std.SOURCES / f"{name}.rs" for name in ("controller", "agent", "ingress", "reader")}
    if plugin:
        files["store"] = std.SOURCES / "store.rs"
    files["site-provider"] = lab.ROOT / "sdk/interop/tests/site_provider.rs"
    images = {name: lab.build(name, path, dist) for name, path in files.items()}
    if plugin:
        images[SOURCE] = build_source(dist)
    return images


def check_wss_listener(work, identities, address):
    client = identities / "c1"
    cert = work / "probe-cert.pem"
    key = work / "probe-key.pem"
    cert.write_text(ssl.DER_cert_to_PEM_cert((client / "c1.der").read_bytes()))
    subprocess.run(["openssl", "pkey", "-inform", "DER", "-in", client / "c1.key.der",
                    "-out", key], check=True, capture_output=True)
    context = ssl.create_default_context(cadata=ssl.DER_cert_to_PEM_cert((client / "ca.der").read_bytes()))
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.load_cert_chain(cert, key)
    host, port = address.rsplit(":", 1)

    def probe(protocol):
        context.set_alpn_protocols([protocol])
        with socket.create_connection((host, int(port)), timeout=3) as connection:
            with context.wrap_socket(connection, server_hostname="w1.test") as tls:
                return tls.selected_alpn_protocol()

    require(probe("http/1.1") == "http/1.1", "expected WebSocket TLS ALPN")
    try:
        probe("bridge/1")
    except ssl.SSLError:
        return
    raise RuntimeError("WSS listener accepted the direct Bridge TLS ALPN")


@contextmanager
def file_outage(volume):
    state = volume / "bindings"
    offline = volume / "offline"
    state.rename(offline)
    try:
        yield
        require(not state.exists(), "missing bindings recreated as an empty store")
    finally:
        offline.rename(state)


def shared_bindings(a, b, volume, current, original, store):
    # No request below is retried. A and B submit a new key concurrently
    # against different agents and must both observe the same committed row.
    require(a.request("Scope") == {"Visible": ["fixture.ingress"]}, "private service became visible")
    winner = std.race_claim(a, b, current)
    for host in (a, b):
        require(host.request("Lookup", "race") == {"Owner": winner}, winner)
    require(a.request({"Release": winner}, "race") == {"Released": True}, "release")
    std.classify(b, {"Claim": current["w2"]}, "closed", "race")

    # Stop binding storage after real traffic warmed both controllers.
    # Neither side may recreate it or accept stale writes. Direct reads
    # unrelated to bindings must stay available.
    before = {node: std.count(a, iid) for node, iid in current.items()}

    def check_fault(fault, key):
        with fault:
            errors = {
                "lookup": std.classify(a, "Lookup", "directory-unavailable", "shared"),
                "replay": std.classify(b, {"Replay": original}, "directory-unavailable", "shared"),
                "claim": std.classify(a, {"Claim": current["w2"]}, "directory-unavailable", key),
            }
            require(std.instance_map(b, len(current)) == current, "unbound service unavailable")
            require({node: std.count(b, iid) for node, iid in current.items()} == before, "direct read")
        require(b.request("Lookup", "shared") == {"Owner": original}, original)
        require(a.request("Lookup", key) == {"Owner": None}, "phantom binding")
        require({node: std.count(b, iid) for node, iid in current.items()} == before, "stale write")
        return errors

    outage = check_fault(store.outage() if store else file_outage(volume), "outage")
    result = dict(winner=winner, outage=outage, outage_writes=0)
    if store:
        result["missing_authority"] = check_fault(store.missing_authority(), "missing-authority")
    if store and store.quorum:
        with store.lose_peer(2):
            require(a.request("Lookup", "shared") == {"Owner": original}, original)
            new = b.request({"Claim": current["w2"]}, "majority")["Binding"]
            require(new["instance"] == current["w2"] and a.request("Lookup", "majority") == {"Owner": new}, new)
            failures = check_fault(store.lose_peer(1), "minority")
            require(b.request("Lookup", "majority") == {"Owner": new}, new)
        require(a.request("Lookup", "shared") == {"Owner": original}, original)
        result["quorum"] = dict(majority_claim=new, minority=failures, endpoint_up=True, restored=True)
    return result


def exercise(work, dist, images, report, number, *, transport="tls", plugin=False, store=None):
    # No registry process. The only stable input is the operator's inventory.
    identities = work / "identities"
    nodes = ("p1", *std.CLIENTS) if plugin else std.CLIENTS
    subprocess.run(["sh", lab.ROOT / "bridge/verification/identities.sh", identities,
                    *nodes], check=True, capture_output=True)
    volume = None
    if store is None:
        volume = work / "volume"
        volume.mkdir()
        lab.write_json(volume / "bindings", [])
    addresses = std.ports(builtin=not plugin)
    hosts, stages = {}, []
    expected_source = SOURCE if plugin else "bridge.discovery"
    require((SOURCE in images) == ("store" in images) == plugin, images)

    def rows(peers):
        return [dict(id=p, incarnation=p + "-1",
                     **(dict(address=addresses[p]) if p in addresses else {})) for p in peers]

    def config(name, peers, *, labels=False):
        p = std.profile(name, addresses, volume, identities, builtin=not plugin, store=store)
        if name != "p1":
            bridge = p["bridge"]
            if transport == "wss":
                bridge["transport"] = "wss"
            if labels:
                # A completely different contract with no identity provider,
                # directory, affinity API, controller or agent.
                del bridge["directory" if plugin else "bindings"]
                bridge.pop("issuers", None)
                front = name in std.FRONTS
                grant = dict(callers=["reader"]) if front else dict(provider="site-provider")
                bridge["pools"] = [dict(name="labels", service="site.labels", methods=["lookup"],
                                        namespace="site", **grant)]
                for peer in bridge["peers"]:
                    peer["imports" if front else "exports"] = ["labels"]
                p["plugins"][int(plugin):] = [std.row("reader") if front else std.row("site-provider", config=name)]
            if plugin:
                p["plugins"][0].update(id=SOURCE, name=SOURCE, config=dict(nodes=rows(peers)))
                bridge["source"] = SOURCE
            else:
                bridge["discovery"] = dict(kind="static", nodes=rows(peers))
        return p

    def load_source(h, entries):
        p = deepcopy(h.config)
        if plugin:
            p["plugins"][0]["config"] = dict(nodes=entries)
            h.import_profile(p)
            h.command("load", SOURCE)
            h.config = p
        else:
            # Static inventory is part of the boot Profile. Change one
            # entry host at a time, retaining the live providers and binding records.
            h.stop()
            p["bridge"]["discovery"]["nodes"] = entries
            h.import_profile(p)
            h.config = p
            h.start()
        std.until(h.network, lambda n: n["source"]["state"] == "applied" and
                  n["source"]["plugin"] == expected_source, "apply fixed inventory")

    def stage(label, controllers, agents):
        require(len(controllers) <= len(agents), label)
        observed = {}
        for name, h in hosts.items():
            if h.process is None:
                continue
            status = h.status()
            selected = set(status["selected"])
            info = status["bridge"]
            if name == "p1":
                require(plugin and selected == {"store"}, selected)
            else:
                roles = {"controller", "ingress"} if name in controllers else {"agent"}
                expected = roles | ({SOURCE} if plugin else set())
                require(selected == h.boots[-1]["images"].keys() == expected, selected)
                require(info["source"]["plugin"] == expected_source, info["source"])
                if not plugin:
                    require(info["bindings"] == ("etcd" if store else "shared-file") and info["directory"], info)
                    require(info["links"].keys() <= set(std.CLIENTS), info["links"])
            observed[name] = dict(pid=status["pid"], plugins=sorted(selected),
                                  storage=info.get("bindings"), links=sorted(info["links"]))
        active = set(controllers) | set(agents) | ({"p1"} if plugin else set())
        require(observed.keys() == active and len({h["pid"] for h in observed.values()}) == len(active), observed)
        views = {name: std.instance_map(hosts[name], len(agents)) for name in controllers}
        first = views[controllers[0]]
        require(set(first) == set(agents) and all(v == first for v in views.values()), views)
        stages.append(dict(step=label, controllers=len(controllers), agents=len(agents),
                           hosts=observed, views=views))
        print(number, label, len(controllers), "controllers", len(agents), "agents", flush=True)
        return first

    local = std.Host(work, "local", [std.row("site-provider", config="local")], dist, images)
    try:
        local.start()
        require(not local.status().get("bridge") and local.call("site.labels", "lookup", 45) == "local-45",
                local.status())
        local.stop()
    finally:
        local.kill()

    for name in nodes:
        peers = std.WORKERS[:2] if name in std.FRONTS else std.FRONTS
        hosts[name] = std.Host(work, name, config(name, peers), dist, images)
    a, b, x, y, z = [hosts[n] for n in std.CLIENTS]
    try:
        if plugin:
            hosts["p1"].start()
        x.start()
        y.start()
        if transport == "wss":
            std.until(x.network, lambda n: n["transport"] == "wss" and
                      (n.get("source") or {}).get("state") == "applied", "activate the WSS listener")
            check_wss_listener(work, identities, addresses["w1"])
        a.start().ready("w1", "w2")
        first = stage("initial", ("c1",), ("w1", "w2"))
        red = std.create(a, "w1", first["w1"], "shared")
        blue = std.create(a, "w2", std.instance_map(a, 2, "blue-one")["w2"], "shared", "blue-one")
        require(red["key"] != blue["key"], (red, blue))
        initial = b.start().ready("w1", "w2")
        # B's first request is a write to an existing key. No list or
        # instance/address hint is passed to this cold controller.
        std.check_edit(b, red, "w1", who="red-two")
        cold = b.network()
        std.check_edit(b, red, "w1", who="red-two")
        warm = b.network()
        require([initial["probes"], cold["probes"], warm["probes"]] == [0, 1, 1]
                and warm["hits"] > cold["hits"], (initial, cold, warm))
        std.check_edit(b, blue, "w2", who="blue-one")
        require(stage("second controller", std.FRONTS, ("w1", "w2")) == first, first)
        contention = None if plugin else shared_bindings(a, b, volume, first, red, store)
        z.start()
        for h in (a, b):
            load_source(h, rows(std.WORKERS))
            h.ready(*std.WORKERS)
        expanded = stage("third agent", std.FRONTS, std.WORKERS)
        require(first.items() <= expanded.items(), expanded)
        std.check_edit(b, red, "w1")
        std.check_edit(a, blue, "w2", who="blue-one")
        # With no peers the controller may not retain stale routes.
        if plugin:
            a.command("remove", SOURCE)
            std.until(a.network, lambda n: n["source"]["state"] == "waiting", "source withdrawn")
        else:
            load_source(a, [])
            a.ready()
        std.view(a, 0)
        before = std.count(b, first["w1"])
        std.reject(lambda: a.request({"Edit": False}, "shared"), "routing: Unavailable")
        require(std.count(b, first["w1"]) == before, "write after withdrawal")
        load_source(a, rows(std.WORKERS))
        a.ready(*std.WORKERS)
        std.check_edit(a, red, "w1")
        a.stop()
        stage("first controller removed", ("c2",), std.WORKERS)
        load_source(b, rows(["w1", "w2"]))
        b.ready("w1", "w2")
        require(std.instance_map(b, 2) == first and z.process.poll() is None, "stale static route")
        z.stop()
        require(stage("third agent removed", ("c2",), ("w1", "w2")) == first, first)
        std.check_edit(b, red, "w1")
        # Keep both controller and host running. Removing only the plugin
        # must withdraw that instance. A new activation cannot take its key.
        history = std.watch_change(b, std.view(b, 2), 1, lambda: x.command("remove", "agent"))
        before = std.count(b, first["w2"])
        std.reject(lambda: b.request({"Edit": False}, "shared"), "routing: Unavailable")
        x.command("load", "agent")
        fresh = std.instance_map(b, 2)
        require(fresh["w1"] != first["w1"] and fresh["w2"] == first["w2"], fresh)
        require(b.request("Lookup", "shared")["Owner"] == red, red)
        std.reject(lambda: b.request({"Edit": False}, "shared"), "routing: Unavailable")
        require(std.count(b, first["w2"]) == before and std.count(b, fresh["w1"]) == 0,
                "old binding wrote to a different instance")
        std.check_edit(b, blue, "w2", who="blue-one")
        for h in (b, x, y):
            h.stop()
        if plugin:
            hosts["p1"].stop()
    finally:
        for h in hosts.values():
            h.kill()

    site = work / "site"
    site.mkdir()
    sites = {n: std.Host(site, n, config(n, ["w1"] if n == "c1" else ["c1"], labels=True),
                         dist, images) for n in ("c1","w1","w2")}
    reader = sites["c1"]
    labels = []
    try:
        for n in ("w1", "w2", "c1"):
            sites[n].start()
        for peers in (["w1"], ["w1","w2"], ["w2"], []):
            if labels:
                load_source(reader, rows(peers))
            expected = [p + "-45" for p in peers]
            labels.append(std.until(lambda: reader.call("site.reader", "read", 45),
                                    lambda r: r == expected, f"labels {expected}"))
        for h in sites.values():
            h.stop()
    finally:
        for h in sites.values():
            h.kill()
    if report:
        prefix = "static-plugin" if plugin else "static"
        report_name = f"{prefix}-{number}.json" if transport == "tls" else f"{prefix}-wss-{number}.json"
        lab.write_json(report / report_name, dict(sdk=lab.cli("sdk-id"), images=images,
                       source=expected_source, transport=transport, stages=stages, red=red, blue=blue, old=first, reloaded=fresh,
                       binding_storage=store.evidence() if store else None,
                       contention=contention, unplanned_writes=0, probes=[initial["probes"], cold["probes"], warm["probes"]],
                       watch=[v["revision"] for v in history], local="local-45", labels=labels))
    print(f"PASS {transport}: fixed inventory, cold affinity, isolation, withdrawal, reload, ordinary service",
          flush=True)


def memory(work, dist, images, report, number):
    """Repeat a bound edit with the same images in a single, disconnected host."""
    config = std.profile("c1", {}, work, work, builtin=True)
    bridge = config["bridge"]
    del bridge["tls"], bridge["peers"], config["execution"]
    bridge["bindings"] = {"kind": "memory"}
    for pool in bridge["pools"]:
        pool["provider"] = "agent"
    config["plugins"].append(std.row("agent", config="w1"))
    host = std.Host(work, "memory", config, dist, images)
    try:
        host.start()
        status = host.network()
        require(status["bindings"] == "memory" and not status["source"] and not status["links"], status)
        instance = std.instance_map(host, 1)["w1"]
        binding = std.create(host, "w1", instance, "shared")
        std.check_edit(host, binding, "w1", who="red-two")
        host.stop()
        host.start()
        require(host.request("Lookup", "shared") == {"Owner": None}, "memory survived restart")
        host.stop()
        if report:
            lab.write_json(report / f"memory-{number}.json",
                           dict(images=images, boots=host.boots, binding=binding, reset=True))
        print("PASS memory: same images, local binding and reset on restart", flush=True)
    finally:
        host.kill()
