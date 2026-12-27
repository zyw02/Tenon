"""Exercise ordinary event plugins in independent, unmodified kernel serve processes."""
from copy import deepcopy
import shutil
import subprocess

import lab
from lab import require
import standard as std

SOURCE = "discovery-static"
PROBE = "event-probe"
TOPICS = ["probe/" + topic for topic in ("notify", "parallel", "serial", "bail", "wrap", "around")]


def build(dist):
    lab.cli("build", SOURCE, "--standard", "--dist", dist)
    image, _ = lab.package_files(dist, SOURCE)
    return {SOURCE: lab.sha(image),
            PROBE: lab.build(PROBE, std.SOURCES / "event_probe.rs", dist)}


def exercise(work, dist, images, report, number):
    names = ("one", "two", "three")
    identities = work / "identities"
    subprocess.run(["sh", lab.ROOT / "bridge/verification/identities.sh", identities, *names],
                   check=True, capture_output=True)
    addresses = std.ports(names[1:])
    pins = work / "pins"
    pins.mkdir()
    for name in names[1:]:
        shutil.copyfile(identities / "one" / (name + ".der"), pins / f"{name}.v1.der")

    def record(name):
        return dict(id=name, incarnation="v1",
                    **(dict(address=addresses[name]) if name in addresses else {}))

    def document(name, index):
        def cert(which):
            return str(identities / name / (which + ".der"))

        events = dict(send=TOPICS, receive=TOPICS)
        network = dict(id=name, scope="lab", source=SOURCE, timeout_ms=3000,
                       tls=dict(ca=cert("ca"), certificate=cert(name), key=cert(name + ".key")))
        if index == 1:
            peer = "two"
            network["peer_group"] = dict(pins=str(pins), capacity=1, server_suffix="test", events=events)
        else:
            peer = "one"
            network["peers"] = [dict(id=peer, certificate=cert(peer), events=events)]
            network["listen"] = addresses[name]
        return dict(bridge=network, execution=std.EXECUTION, plugins=[
            std.row(SOURCE, config=dict(nodes=[record(peer)])),
            std.row(PROBE, config=index),
        ])

    hosts = {n: std.Host(work, n, document(n, i), dist, images)
             for i, n in enumerate(names, 1)}
    one, two, three = hosts.values()
    observations = []

    def ready(h, peer, topics=len(TOPICS)):
        return std.until(lambda: h.network()["links"].get(peer.name, {}),
                         lambda item: item.get("ready") and item["listener_count"] == topics,
                         f"{h.name} to observe {topics} event topics on {peer.name}")

    def linked(h, peer):
        return [ready(h, peer), ready(peer, h)]

    def check(h, peer, target):
        before = h.call("probe.local", "counts")
        previous = peer.call("probe.local", "counts")
        reply = h.call("probe.local", "send", target)
        require(reply == [100 + target, 200 + target, 10 + target, 20 + target], reply)
        # Only emit may still be in flight. There must be one visit on
        # each host, including when each has both send and receive grants.
        require(peer.call("probe.local", "counts")[2] == previous[2] + 1, "parallel returned early")
        observed = std.until(lambda: peer.call("probe.local", "counts"),
                             lambda row: row[0] >= previous[0] + 1, "notification")
        require(observed == [previous[0] + 1, previous[1], previous[2] + 1], observed)
        current = h.call("probe.local", "counts")
        require(current == [n + 1 for n in before], current)
        observations.append(dict(sender=h.name, receiver=peer.name, result=reply,
                                 here=current, there=observed))

    def change(peers):
        new = deepcopy(one.config)
        new["plugins"][0]["config"]["nodes"] = [record(n) for n in peers]
        one.import_profile(new)
        one.command("load", SOURCE)
        one.config = new
        std.until(one.network, lambda info: info["source"]["state"] == "applied"
                  and set(info["links"]) == set(peers), f"membership {peers}")

    def local_only():
        reply = one.call("probe.local", "send", 2)
        require(reply == [0, 0, 10, 20], reply)

    try:
        invalid = deepcopy(one.config)
        invalid["bridge"]["peer_group"]["events"]["send"].append(TOPICS[0])
        std.reject(lambda: one.import_profile(invalid), "duplicate event grant")
        invalid = deepcopy(one.config)
        invalid["bridge"]["peer_group"]["mesh"] = True
        std.reject(lambda: one.import_profile(invalid), "listener configuration")
        invalid["bridge"]["listen"] = addresses["two"]
        del invalid["bridge"]["peer_group"]["server_suffix"]
        std.reject(lambda: one.import_profile(invalid), "mesh requires")
        one.import_profile(one.config)
        two.start()
        one.start()
        initial = linked(one, two)
        check(one, two, 2)
        check(two, one, 1)
        two.command("remove", PROBE)
        ready(one, two, 0)
        local_only()
        two.command("load", PROBE)
        linked(one, two)
        check(one, two, 2)
        # Reuse exactly one authorized group slot. The previously connected
        # process stays alive and must see no events after withdrawal.
        change([])
        local_only()
        previous = two.call("probe.local", "counts")
        three.start()
        change(["three"])
        second = linked(one, three)
        check(one, three, 3)
        check(three, one, 1)
        require(two.call("probe.local", "counts") == previous, "delivery to a retired peer")
        change(["two"])
        linked(one, two)
        check(one, two, 2)
        for h in (one, two, three):
            h.stop()
    finally:
        for h in hosts.values():
            h.kill()
    if report:
        lab.write_json(report / f"events-{number}.json", dict(
            sdk=lab.cli("sdk-id"), images=images, boots={n: h.boots for n, h in hosts.items()},
            topics=TOPICS, initial=initial, replacement=second, observations=observations,
            local_only=True, withdrawn=True, group_capacity=1))
    print(f"PASS {len(observations)} bidirectional exchanges, six event modes, private topic, "
          "unload/reload and live peer replacement", flush=True)
