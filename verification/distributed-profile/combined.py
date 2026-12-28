"""Share ordinary services, events and approved image selection over one Profile link."""
from copy import deepcopy
import subprocess

import lab
from events import PROBE, TOPICS
from lab import require
import standard as std
from static_source import SOURCE

LABELS = "site-provider"
CLIENT = "event-client"
MISSING = "not-approved"


def build(dist):
    lab.cli("build", SOURCE, "--standard", "--dist", dist)
    image, _ = lab.package_files(dist, SOURCE)
    sources = {CLIENT: std.SOURCES / "event_client.rs",
               PROBE: std.SOURCES / "event_probe.rs",
               "reader": std.SOURCES / "reader.rs",
               LABELS: lab.ROOT / "sdk/interop/tests/site_provider.rs"}
    return {SOURCE: lab.sha(image),
            **{name: lab.build(name, source, dist) for name, source in sources.items()}}


def exercise(work, dist, images, report, number, *, synchronous=True):
    identities = work / "identities"
    subprocess.run(["sh", lab.ROOT / "bridge/verification/identities.sh", identities,
                    "west", "east"], check=True, capture_output=True)
    address = std.ports(("east",))["east"]
    topics = TOPICS if synchronous else [t for t in TOPICS if t not in ("probe/bail", "probe/wrap")]

    def document(name, other):
        def cert(which):
            return str(identities / name / (which + ".der"))

        dials = name == "west"
        record = dict(id=other, incarnation="v1")
        if dials:
            record["address"] = address
        plugins = [std.row(SOURCE, config=dict(nodes=[record])),
                   std.row(PROBE, config=1 if dials else 2)]
        if dials:
            plugins.extend((std.row(CLIENT), std.row(LABELS, config="west")))
        else:
            plugins.append(std.row("reader"))
        counts = dict(name="counts", service="probe.local", methods=["counts"], namespace="combined")
        labels = dict(name="labels", service="site.labels", methods=["lookup"], namespace="combined")
        peer = dict(id=other, certificate=cert(other),
                    events=dict(send=topics, receive=topics))
        network = dict(id=name, scope="lab", source=SOURCE, timeout_ms=3000,
                       tls=dict(ca=cert("ca"), certificate=cert(name), key=cert(name + ".key")),
                       pools=[counts, labels], peers=[peer])
        if dials:
            counts["callers"] = [CLIENT]
            labels["provider"] = LABELS
            peer.update(server="east.test", imports=["counts"], exports=["labels"],
                        start_plugins=[PROBE, MISSING])
        else:
            counts["provider"] = PROBE
            labels["callers"] = ["reader"]
            peer.update(imports=["labels"], exports=["counts"], allow_plugins=[PROBE])
            network["listen"] = address
        return dict(bridge=network, execution=std.EXECUTION, plugins=plugins)

    east = std.Host(work, "east", document("east", "west"), dist, images)
    west = std.Host(work, "west", document("west", "east"), dist, images)
    # It is reviewed and installed. Only the named peer can activate it.
    del east.expected[PROBE]
    observations = []

    def link(host, peer):
        return host.network()["links"].get(peer.name, {})

    def ready(host, peer, pools):
        def available(info):
            row = info["links"].get(peer.name, {})
            return (set(info["links"]) == {peer.name}
                    and std.route_ready(info, peer.name, pools)
                    and row["listener_count"] == len(topics))

        info = std.until(host.network, available, f"{host.name} to share one link with {peer.name}")
        return info["links"][peer.name]

    def dormant():
        return not east.network()["activated_plugins"] and all(
            item["id"] != PROBE for item in east.status()["mapped"])

    def counts(host):
        return host.call("probe.local", "counts")

    def event_round(origin, destination, target):
        here, there = counts(origin), counts(destination)
        reply = origin.call("probe.local", "send", target)
        expected = [100 + target, 200 + target if synchronous else 0,
                    10 + target if synchronous else 10, 20 + target]
        require(reply == expected, (origin.name, reply, expected))
        require(counts(destination)[2] == there[2] + 1, "parallel returned before its remote listener")
        received = std.until(lambda: counts(destination), lambda row: row[0] >= there[0] + 1,
                             f"notification to {destination.name}")
        require(received == [there[0] + 1, there[1], there[2] + 1], received)
        local = counts(origin)
        require(local == [n + 1 for n in here], local)
        return dict(sender=origin.name, receiver=destination.name, reply=reply, local=local,
                    remote=received)

    def exchange():
        from_west = ready(west, east, ["counts"])
        from_east = ready(east, west, ["labels"])
        require(from_west["plugin_catalog"] == [PROBE]
                and from_west["unavailable_plugins"] == [MISSING]
                and not from_west["waiting_plugins"] and not from_west["selection_rejected"],
                from_west)
        require(east.network()["activated_plugins"] == {PROBE: "west"}, east.network())
        status = east.status()
        require(sum(row["id"] == PROBE and not row["quarantine"] for row in status["mapped"]) == 1,
                status)
        view = std.until(lambda: west.call("probe.client", "view"),
                         lambda row: std.complete_view(row, 1), "east's approved probe instance")
        instance = view["candidates"][0]["instance"]
        labels = east.call("site.reader", "read", 45)
        require(labels == ["west-45"], labels)
        from_left = event_round(west, east, 2)
        # The imported named pool remains distinct from the resident
        # probe.local of the same base contract.
        remote_counts = west.call("probe.client", "counts", instance)
        local_counts = counts(west)
        require(remote_counts == from_left["remote"] and local_counts == from_left["local"]
                and remote_counts != local_counts, (remote_counts, local_counts))
        from_right = event_round(east, west, 1)
        require(link(west, east)["epoch"] == from_west["epoch"]
                and link(east, west)["epoch"] == from_east["epoch"], "exchange crossed link epochs")
        observation = dict(instance=instance, epochs=dict(west=from_west["epoch"], east=from_east["epoch"]),
                           labels=labels, remote_counts=remote_counts, local_counts=local_counts,
                           events=[from_left, from_right], denied=from_west["unavailable_plugins"],
                           catalogs=dict(west=from_west["services"], east=from_east["services"]))
        observations.append(observation)
        return observation

    def select_neighbors(host, records):
        config = deepcopy(host.config)
        config["plugins"][0]["config"]["nodes"] = records
        host.import_profile(config)
        host.command("load", SOURCE)
        host.config = config

    try:
        # West's resident service has the same base key as the imported
        # service. The incoming pool cannot be turned into an export grant.
        invalid = deepcopy(west.config)
        invalid["bridge"]["peers"][0]["exports"].append("counts")
        collision = std.reject(lambda: west.import_profile(invalid), "peer grants do not match pool directions")
        west.import_profile(west.config)
        east.start()
        require(dormant(), "approved probe was active before its peer selected it")
        std.reject(lambda: east.command("load", PROBE), "member-owned plugin")
        west.start()
        before = exchange()
        print(number, "initial link", before["epochs"], flush=True)
        original = deepcopy(west.config["plugins"][0]["config"]["nodes"])
        select_neighbors(west, [])
        std.until(west.network, lambda info: not info["links"], "withdraw east from the dialer")
        std.until(dormant, bool, "withdraw the link-owned image from the responder")
        labels = std.until(lambda: east.call("site.reader", "read", 45), lambda answer: answer == [],
                           "withdraw west's service at east")
        view = std.until(lambda: west.call("probe.client", "view"),
                         lambda row: std.complete_view(row, 0), "withdraw east's service at west")
        local = west.call("probe.local", "send", 2)
        require(local == [0, 0, 10, 20], "retired listener responded")
        withdrawal = dict(links=west.network()["links"], activated=east.network()["activated_plugins"],
                          labels=labels, candidates=view["candidates"], local_only_event=local)
        print(number, "peer withdrawn", flush=True)
        select_neighbors(west, original)
        after = exchange()
        require(before["instance"] != after["instance"], observations)
        require(all(before["epochs"][side] != after["epochs"][side] for side in ("west", "east")),
                observations)
        stale = std.reject(lambda: west.call("probe.client", "counts", before["instance"]),
                           "routing: Unavailable")
        require(all(host.status()["pid"] == host.boots[0]["pid"] for host in (west, east)),
                "reconnect restarted a host")
        west.stop()
        east.stop()
    finally:
        west.kill()
        east.kill()
    if report:
        lab.write_json(report / f"combined-{number}.json", dict(
            sdk=lab.cli("sdk-id"), kernel_sha256=lab.sha(lab.PROGRAM), images=images,
            boots={host.name: host.boots for host in (west, east)}, topics=topics,
            observations=observations, stale_instance_error=stale,
            unauthorized_same_name_export_error=collision, withdrawal=withdrawal))
    print(f"PASS: bidirectional services, {len(topics)} event modes and approved peer activation "
          "on one link, withdrawal and fresh activation on reconnect", flush=True)
