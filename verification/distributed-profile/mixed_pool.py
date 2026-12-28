"""Run one local and one remote Agent in the same official Profile pool."""

import argparse
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "sdk/interop/tests"))
import lab
import standard as std
from handoff import retire
from lab import require

POOLS = ["agents", "other-agents"]


def configure(name, profile):
    if name == "p1":
        for client in profile["bridge"]["directory"]["clients"]:
            client["handoff"] = client["id"] in ("w1", "w2")
        return
    if name not in ("w1", "w2", "c1"):
        return
    network = profile["bridge"]
    network["pools"][0]["handoff"] = True
    # The lease fixture lists the other deployment cohort. Keep the two
    # endpoints facing w1 in one cohort, with no direct c1-w2 discovery.
    cohort = "worker" if name == "w1" else "front"
    profile["plugins"][0]["config"]["role"] = cohort

    def peer(node, calls):
        cert = Path(network["tls"]["certificate"]).with_name(node + ".der")
        row = dict(id=node, certificate=str(cert), retain_bound_calls=True)
        if calls:
            row.update(server=node + ".test", imports=POOLS)
        else:
            row.update(exports=POOLS)
        return row

    if name == "w1":
        profile["plugins"].extend([
            std.row("controller", discover=["fixture.*"]),
            std.row("ingress"),
        ])
        for pool in network["pools"]:
            pool["callers"] = ["controller"]
        network["issuers"] = [dict(plugin="ingress", service="fixture.ingress", issuer="fixture")]
        network["peers"] = [peer("c1", False), peer("w2", True)]
    else:
        network["peers"] = [peer("w1", name == "c1")]


def wait_for_drain(host, local, count):
    view = std.view(host, count, draining=1)
    require([r["instance"] for r in view["candidates"] if r["draining"]] == [local], view)
    return view


def run(work, dist, images):
    nodes = std.prepare(work, dist, images, configure=configure)
    mixed, remote, observer = (nodes[n] for n in ("w1", "w2", "c1"))
    try:
        for h in (nodes["registry"], nodes["p1"], remote, mixed):
            h.start()
        mixed.ready("w2")
        initial = std.instance_map(mixed, 2)
        require(initial.keys() == {"w1", "w2"}, initial)
        observer.start().ready("w1")
        require(std.instance_map(observer, 1) == {"w1": initial["w1"]}, initial)
        mapped = {h.name: h.boots[-1] for h in (mixed, remote, observer)}
        require({"agent", "controller"} <= mapped["w1"]["images"].keys()
                and "agent" not in mapped["c1"]["images"]
                and "controller" not in mapped["w2"]["images"], mapped)
        require(len({row["pid"] for row in mapped.values()}) == 3, mapped)

        local = std.create(mixed, "w1", initial["w1"], key="local-session")
        there = std.create(mixed, "w2", initial["w2"], key="remote-session")
        std.check_edit(observer, local, "w1", who="red-two")
        require(std.count(mixed, initial["w1"]) == 2, initial)

        before = retire(mixed, initial["w1"], active=1)
        drained = [wait_for_drain(mixed, initial["w1"], 2),
                   wait_for_drain(observer, initial["w1"], 1)]
        blocked = std.reject(lambda: mixed.command("remove", "agent"),
                             "planned plugin change blocked")
        # Existing bindings keep working along both entrances while draining.
        std.check_edit(mixed, local, "w1")
        std.check_edit(observer, local, "w1", who="red-two")
        require(observer.request({"Release": local}, "local-session", "red-two")
                == {"Released": True}, local)
        sealed = retire(mixed, initial["w1"], active=0)
        observer.stop()
        mixed.command("remove", "agent")
        changed = mixed.request({"Watch": drained[0]})["View"]
        require(std.complete_view(changed, 1) and changed["observation"]["resynced"]
                and changed["revision"] > drained[0]["revision"], changed)
        require(std.instance_map(mixed, 1) == {"w2": initial["w2"]}, initial)
        withdrawn = std.reject(lambda: mixed.request({"Location": initial["w1"]}),
                               "routing: Unavailable")
        std.check_edit(mixed, there, "w2")

        mixed.command("load", "agent")
        reloaded = std.instance_map(mixed, 2)
        require(reloaded["w1"] != initial["w1"] and reloaded["w2"] == initial["w2"], reloaded)
        denied = std.reject(lambda: mixed.request({"Replay": local}, "local-session"),
                            "routing: Denied", "affinity: Denied", "affinity: Stale")
        std.check_edit(mixed, there, "w2")
        require(mixed.request({"Release": there}, "remote-session") == {"Released": True}, there)
        retire(mixed, reloaded["w1"], active=0)
        retire(remote, reloaded["w2"], active=0)
        for h in (mixed, remote, nodes["p1"], nodes["registry"]):
            h.stop()
        return dict(processes=mapped, initial=initial, observed_local=local["instance"],
                    live_binding=before, drained=drained, blocked=blocked, sealed=sealed,
                    withdrew_view=changed, withdrawn=withdrawn, reloaded=reloaded, rejected_old_binding=denied,
                    remote_binding=there)
    finally:
        for h in nodes.values():
            h.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    require(not args.report.exists(), "choose a new report path")
    with TemporaryDirectory(prefix="profile-mixed-") as path:
        work = Path(path).resolve()
        dist = work / "dist"
        images = {name: lab.build(name, std.SOURCES / f"{name}.rs", dist) for name in std.IMAGES}
        data = run(work, dist, images)
        lab.write_json(args.report, dict(kernel=lab.sha(lab.PROGRAM), sdk=lab.cli("sdk-id"),
                                        images=images, **data))


if __name__ == "__main__":
    main()
