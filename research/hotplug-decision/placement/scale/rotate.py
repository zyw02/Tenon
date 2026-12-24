"""Compare the *unit* of replacement without assuming which library changes.

The CLI can replace a worker or a trusted library. A third comparison uses
a persistent worker with per-turn snapshots. In each case all 32 plugins
receive a new implementation in a shuffled order, using the same CLI.
"""
import json
import os
import random
import sys
from time import sleep
from types import SimpleNamespace

from measure import (IDS, HERE, WORK, OUT, digest, model, config, instance,
                     invoke, verify_tool, write, now, ms, mapped,
                     open_images, request, call, children)
from restart import BINS

SEED = 92164
MODES = ("single_worker", "fixed_groups", "native_libraries")


def place(h, index, version):
    name = IDS[index]
    staged = h.root / "staged"
    os.link(OUT / f"{name}-{version}.so", staged)
    staged.replace(h.root / f"{name}.so")


def configure(h, mode):
    if mode == "fixed_groups":
        config(h, "two_eager")
        h.bin = BINS / "agent"
        return
    h.config["native"]["plugins"] = [{"id": name, "capabilities": ["tool"]} for name in IDS]
    h.config["profiles"]["native"] = {"driver": "rust", "tools": IDS}
    for i in range(len(IDS)):
        place(h, i, "v1")
    if mode == "single_worker":
        h.config.pop("native")
        h.config["workers"] = [{"id": "shared", "program": str(OUT / "switch"),
                                "args": [str(h.root)], "capabilities": ["tool", "turn_tools"]}]
        h.config["profiles"]["native"]["tools"] = ["shared"]
        write(h.root / "selection.json", [[name, digest(h.root / f"{name}.so")] for name in IDS])
    write(h.profile, h.config)


def replace(h, i, mode):
    place(h, i, "v2")
    if mode == "native_libraries":
        return IDS[i]
    if mode == "single_worker":
        plan = json.loads((h.root / "selection.json").read_bytes())
        plan[i][1] = digest(h.root / f"{IDS[i]}.so")
        write(h.root / "staged", plan)
        (h.root / "staged").replace(h.root / "selection.json")
        return IDS[i]
    # Update only the descriptor that includes this .so. The other group is unchanged.
    owner = IDS[int(i != 0)]
    descriptor = h.root / f"{owner}.json"
    limit, entries = json.loads(descriptor.read_text())
    entry, = [e for e in entries if e[0] == IDS[i]]
    entry[1] = digest(h.root / f"{IDS[i]}.so")
    stage = h.root / "staged"
    write(stage, [limit, entries])
    stage.replace(descriptor)
    manifest = h.root / "release.json"
    publication = json.loads(manifest.read_text())
    for f in publication["files"]:
        if f["path"] in (descriptor.name, f"{IDS[i]}.so"):
            f["sha256"] = digest(h.root / f["path"])
    write(stage, publication)
    stage.replace(manifest)
    return owner


def images(p):
    result = set()
    for pid in children(p) | {p.pid}:
        proc = SimpleNamespace(pid=pid)
        live = mapped(proc)
        assert live == open_images(proc)
        result.update((pid, inode) for inode in live)
    return result


def wait_reclaim(p, mode):
    until = now()
    while ms(until) < 6000:
        if mode == "fixed_groups":
            if len(children(p)) == 2:
                break
        else:
            host = SimpleNamespace(pid=next(iter(children(p)))) if mode == "single_worker" else p
            if len(mapped(host)) == 32 and len(open_images(host)) == 32:
                break
        sleep(.002)
    current = images(p)
    assert len(current) == 32
    return current


def test(server, mode):
    with instance(server, "native") as h:
        configure(h, mode)
        _, view = h.start()
        p = h.p
        active = images(p)
        assert len(active) == len(IDS)
        initial = children(p)
        assert len(initial) == {"fixed_groups": 2, "single_worker": 1, "native_libraries": 0}[mode]
        if mode == "single_worker":
            assert not mapped(p)
            check_refusal(h, active)
        order = list(range(len(IDS)))
        random.Random(SEED).shuffle(order)
        rows = []
        for i in order:
            target = 1 + 4 * i
            server.pinned_tool = "echo" if not i else f"echo{target}"
            server.entered.clear()
            server.release.clear()
            tag = f"old-{i}"
            ticket = call(p, tag, "pinned", tag)
            try:
                assert server.entered.wait(5)
                owner = replace(h, i, mode)
                if mode != "single_worker":
                    change = request(p, "reload_code", expected_revision=view["revision"])
                    assert change["changed"] == [owner]
                    new_view = request(p, "inspect")
                    assert new_view["revision"] == view["revision"] + 1
                    view = new_view
                invoke(p, target, "new", "v2")
                during = images(p)
                assert active < during
                if mode == "single_worker":
                    assert children(p) == initial and not mapped(p) and not open_images(p)
                assert not server.release.is_set()
            finally:
                server.release.set()
            verify_tool(p, target, "pinned", "v1", ticket)
            after = wait_reclaim(p, mode)
            assert after <= during
            added = len(after - active)
            assert len(during) == len(active) + added
            if mode != "single_worker":
                assert request(p, "reload_code", expected_revision=view["revision"])["changed"] == []
            else:
                assert children(p) == initial and not (h.root / "rejected").exists()
            assert images(p) == after
            rows.append({"plugin": IDS[i], "entry": owner, "additional_images": added,
                         "retained_images": len(active & after), "old": "v1", "new": "v2",
                         "during_children": len({pid for pid, _ in during if pid != p.pid}),
                         "cli_images": len(mapped(p)), "unchanged_pids": initial == children(p),
                         "after": sorted(after)})
            active = after
        for i in order:
            invoke(p, 1 + 4 * i, "final", "v2")
        assert images(p) == active
        h.stop()
        assert not list(h.cache.iterdir())
        return rows


def check_refusal(h, active):
    # Both hashes are approved. The second candidate has the wrong file bytes.
    # Refuse the entire selection, including the successfully prepared first candidate.
    original = json.loads((h.root / "selection.json").read_bytes())
    plan = [x.copy() for x in original]
    place(h, 0, "v2")
    for j in (0, 1):
        plan[j][1] = digest(OUT / f"{IDS[j]}-v2.so")
    write(h.root / "selection.json", plan)
    invoke(h.p, 1, "refusal", "v1")
    assert (h.root / "rejected").read_text()
    assert images(h.p) == active
    (h.root / "rejected").unlink()
    place(h, 0, "v1")
    write(h.root / "selection.json", original)


def check(data):
    assert data["seed"] == SEED and set(data["modes"]) == set(MODES)
    assert set(data["plugins"]) == set(IDS)
    assert all(len(set(v)) == 2 for v in data["plugins"].values())
    order = list(IDS)
    random.Random(SEED).shuffle(order)
    for mode, rows in data["modes"].items():
        assert [r["plugin"] for r in rows] == order
        previous = None
        for row in rows:
            changed = 31 if mode == "fixed_groups" and row["plugin"] != IDS[0] else 1
            assert row["additional_images"] == changed
            assert row["retained_images"] == len(IDS) - changed
            assert (row["old"], row["new"]) == ("v1", "v2")
            images_now = {tuple(item) for item in row["after"]}
            assert len(images_now) == len(IDS)
            if previous is not None:
                assert len(previous & images_now) == row["retained_images"]
            previous = images_now
            assert row["during_children"] == {"fixed_groups":3, "native_libraries":0,
                                               "single_worker":1}[mode]
            assert row["cli_images"] == (32 if mode == "native_libraries" else 0)
            assert row["unchanged_pids"] == (mode != "fixed_groups")
        print(mode, len(rows), "changes,", sum(r["additional_images"] - 1 for r in rows),
              "unchanged library instances recreated", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Enable assertions")
    if sys.argv[1:] == ["verify"]:
        check(json.loads((HERE.parent / "results/rotate.json").read_text()))
    else:
        data = {"seed": SEED, "plugins": json.loads((OUT / "allowed.json").read_text()),
                "agent": digest(BINS / "agent"), "host": digest(OUT / "host"),
                "switch_host": digest(OUT / "switch"), "modes": {}}
        with model() as s:
            for mode in MODES:
                data["modes"][mode] = test(s, mode)
                print("Completed", mode, flush=True)
        check(data)
        (WORK / "rotate.json").write_text(json.dumps(data, separators=(",", ":")) + "\n")
