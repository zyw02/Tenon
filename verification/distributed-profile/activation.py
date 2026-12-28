"""Check the lifecycle of a preapproved image across two actual hosts.

Only the host CLI can show both the process's image mappings and the remote
component's activation. The script supplies inputs, never loads a library.
"""
from copy import deepcopy
import subprocess

import lab
from lab import require
import standard as std
from static_source import SOURCE

PLUGIN = "site-provider"


def build(dist):
    lab.cli("build", SOURCE, "--standard", "--dist", dist)
    image, _ = lab.package_files(dist, SOURCE)
    return {SOURCE: lab.sha(image), "reader": lab.build("reader", std.SOURCES / "reader.rs", dist),
            PLUGIN: lab.build(PLUGIN, lab.ROOT / "sdk/interop/tests/site_provider.rs", dist)}


def exercise(work, dist, images, report, number):
    identities = work / "identities"
    subprocess.run(["sh", lab.ROOT / "bridge/verification/identities.sh", identities,
                    "c1", "w1"], check=True, capture_output=True)
    addresses = std.ports()

    def config(name, other):
        front = name == "c1"
        doc = std.profile(name, addresses, work, identities)
        node = dict(id=other, incarnation=other + "-1")
        if front:
            node.update(address=addresses[other])
        doc["plugins"][0].update(id=SOURCE, name=SOURCE, config=dict(nodes=[node]))
        doc["plugins"][1:] = [std.row("reader") if front else std.row(PLUGIN, config="controlled")]
        bridge = doc["bridge"]
        bridge["source"] = SOURCE
        del bridge["directory"]
        bridge.pop("issuers", None)
        role = dict(callers=["reader"]) if front else dict(provider=PLUGIN)
        bridge["pools"] = [dict(name="labels", service="site.labels", methods=["lookup"],
                                namespace="site", **role)]
        peer = next(p for p in bridge["peers"] if p["id"] == other)
        bridge["peers"] = [peer]
        peer.pop("retain_bound_calls")
        if front:
            peer.update(imports=["labels"], start_plugins=[PLUGIN, "not-approved"])
        else:
            peer.update(exports=["labels"], allow_plugins=[PLUGIN])
        return doc

    target = std.Host(work, "w1", config("w1", "c1"), dist, images)
    requester = std.Host(work, "c1", config("c1", "w1"), dist, images)
    # The image is installed but deliberately absent from the boot target.
    del target.expected[PLUGIN]
    trials = []

    def dormant():
        status = target.status()
        return not target.network()["activated_plugins"] and all(
            row["id"] != PLUGIN for row in status["mapped"])

    def active():
        link = std.until(lambda: requester.network()["links"].get("w1", {}),
                         lambda x: x.get("ready") and PLUGIN in x["plugin_catalog"]
                         and x["unavailable_plugins"] == ["not-approved"], "permitted catalog")
        std.until(target.network, lambda n: n["activated_plugins"] == {PLUGIN: "c1"},
                  "remote activation")
        view = std.until(lambda: requester.call("site.reader", "view"),
                         lambda v: std.complete_view(v, 1), "single approved instance")
        require(requester.call("site.reader", "read", 45) == ["controlled-45"], view)
        trials.append(dict(instance=view["candidates"][0]["instance"], pid=requester.process.pid,
                           catalog=link["plugin_catalog"], denied=link["unavailable_plugins"]))

    try:
        target.start()
        pid = target.process.pid
        require(dormant(), "image mapped before the first request")
        std.reject(lambda: target.command("load", PLUGIN), "member-owned plugin")
        requester.start()
        active()
        requester.kill()
        std.until(dormant, bool, "withdraw image after abrupt loss")
        requester.start()
        active()
        require(trials[0]["instance"] != trials[1]["instance"], trials)
        requester.stop()
        std.until(dormant, bool, "withdraw image after graceful shutdown")
        # Reconnect with no requested plugins. Discovery alone must not start it.
        local = deepcopy(requester.config)
        local["bridge"]["peers"][0]["start_plugins"] = []
        requester.import_profile(local)
        requester.start()
        std.until(requester.network, lambda n: n["links"].get("w1", {}).get("ready"),
                  "link without requests")
        require(dormant() and requester.call("site.reader", "read", 45) == [], "implicit activation")
        requester.stop()
        require(pid == target.status()["pid"], "unexpected target restart")
        target.stop()
    finally:
        requester.kill()
        target.kill()
    if report:
        lab.write_json(report / f"activation-{number}.json", dict(
            sdk=lab.cli("sdk-id"), images=images, target_pid=pid, trials=trials,
            withdrawn_after_kill=True, withdrawn_after_stop=True, activation_without_request=False))
    print("PASS: local approval, remote selection, refusal, disconnect, fresh instance, no implicit load",
          flush=True)
