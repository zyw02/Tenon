"""Test back-to-back publications on two groups through a single test controller.

This uses /proc as an external test oracle. A product launcher needs an atomic
reservation before starting a child, held through the actual exit of the old PID.
"""
import json
import sys

from measure import (HERE, WORK, config, model, instance, invoke, call, verify_tool,
                     wait_for, children, publish, digest, request, write)

REPEATS = 7


def change_second_group(h):
    # Keep the 31 libraries unchanged. Lower the limit of the second host from
    # three to two, changing only the second worker's versioned descriptor.
    path = h.root / "counter2.json"
    limit, items = json.loads(path.read_bytes())
    assert limit == 3 and len(items) == 31
    write(h.root / "next", [2, items])
    (h.root / "next").replace(path)
    manifest = h.root / "release.json"
    data = json.loads(manifest.read_bytes())
    item, = [record for record in data["files"] if record["path"] == path.name]
    item["sha256"] = digest(path)
    write(h.root / "next", data)
    (h.root / "next").replace(manifest)


def run(server, gated):
    server.entered.clear()
    server.release.clear()
    with instance(server, "native") as h:
        config(h, "two_limited")
        _, view = h.start()
        p = h.p
        invoke(p, 1, "first")
        invoke(p, 5, "first")
        original = children(p)
        assert len(original) == 2
        counts = [len(original)]
        held = call(p, "earlier", "pinned", "earlier")
        try:
            assert server.entered.wait(5)
            publish(h, "two_limited", "v2")
            h.live(view)
            after_first = children(p)
            assert original < after_first and len(after_first) == 3
            counts.append(len(after_first))
            invoke(p, 1, "during", "v2")
            change_second_group(h)
            expected = view["revision"] + 1

            def attempt():
                # Single issuer. No other publisher, automatic reload, or OS worker
                # is running in this fixture. A new group costs one additional PID.
                if gated and len(children(p)) + 1 > 3:
                    return False
                reply = request(p, "reload_code", expected_revision=expected)
                assert reply["changed"] == ["counter2"], reply
                return True

            accepted = attempt()
            assert accepted != gated
            counts.append(len(children(p)))
            if gated:
                assert children(p) == after_first
                assert request(p, "inspect")["revision"] == expected
            assert not server.release.is_set()
        finally:
            server.release.set()
        verify_tool(p, 1, "pinned", "v1", held)
        wait_for(p, 2)
        if not accepted:
            assert len(children(p) & original) == 1
            assert attempt()
            wait_for(p, 2)
        assert children(p).isdisjoint(original)
        assert request(p, "inspect")["revision"] == expected + 1
        invoke(p, 1, "after", "v2")
        invoke(p, 5, "after")
        counts.append(len(children(p)))
        h.stop()
        return counts


def verify(data):
    for mode, expected in [("immediate", [2,3,4,2]), ("gated", [2,3,3,2])]:
        assert data[mode] == [expected] * REPEATS, data
    print("Verified seven matched two-update trials with and without admission control.")


def main():
    if not __debug__:
        raise RuntimeError("Assertions required")
    if sys.argv[1:] == ["verify"]:
        verify(json.loads((HERE.parent / "results/admission.json").read_text()))
        return
    data = {"immediate": [], "gated": []}
    with model() as server:
        for _ in range(REPEATS):
            for mode in data:
                row = run(server, mode == "gated")
                print(mode, row, flush=True)
                data[mode].append(row)
    verify(data)
    (WORK / "admission.json").write_text(json.dumps(data, indent=2) + "\n")


if __name__ == "__main__":
    main()
