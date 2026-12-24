"""Exercise *the same* Rust counter + guard through the Agent's real update API.
All guests are local experiment images. The live count refers to open Stores,
not JIT mappings, mapped files, RSS or proof of security.
"""
import argparse
import json
import os
from pathlib import Path
import random
import shutil
from time import sleep

from restart import (BINS, call, children, describe, echo, fixture, follow, instance, mapped,
                     ms, now, open_images, request, snapshot)

SUFFIX = {"native": "so", "interpreter": "wasm", "aot": "cwasm", "jit": "wasm"}


def stage(h, kind, version):
    ext = SUFFIX[kind]
    temp = h.root / "stage"
    if version == "bad":
        temp.write_bytes(b"not an accepted release")
    else:
        shutil.copyfile(BINS / f"{version}.{ext}", temp)
    temp.chmod(0o500)
    os.replace(temp, h.root / f"counter.{ext}")


def count(p, kind):
    if kind == "native":
        return len(mapped(p))
    return request(p, "inspect_code")["test_guest_count"]


def settled(p, kind, n, previous=()):
    t = now()
    while ms(t) < 4000:
        if (count(p, kind) == n and (kind != "native" or
                (not mapped(p).intersection(previous) and mapped(p) == open_images(p)))):
            assert not children(p)
            return
        sleep(.001)
    raise TimeoutError((kind, n))


def exercise(server, kind, held):
    with instance(server, "native") as h:
        if kind != "native":
            h.bin = BINS / ("agent-" + kind)
            (h.root / "counter.so").unlink()
        stage(h, kind, "v1")
        start, before = h.start()
        p = h.p
        settled(p, kind, 1)
        row = {"start_ms": start, "pss_ready_kib": snapshot(p)["pss_kib"]}
        if held:
            stage(h, kind, "bad")
            reason = request(p, "reload_code", expected_revision=before["revision"], error=True)
            assert reason and request(p, "inspect") == before, reason
            echo(p, "native", "v1", key="survived")
            server.entered.clear()
            server.release.clear()
            server.arm = True
            ticket = call(p, "prior", "live echo")
            assert server.entered.wait(5)
            row["bad_candidate_kept_old"] = True
        else:
            echo(p, "native", "v1", key="check")
        row["pss_used_kib"] = snapshot(p)["pss_kib"]
        orig = mapped(p)
        stage(h, kind, "v2")
        try:
            committed, ready = h.live(before)
            row.update(commit_ms=committed, ready_ms=ready)
            t = now()
            echo(p, "native", "v2", key="second", session="other")
            row["probe_ms"] = ms(t)
            row["through_reply_ms"] = round(ready + row["probe_ms"], 4)
            if held:
                assert count(p, kind) == 2
                row["pss_overlap_kib"] = snapshot(p)["pss_kib"]
        finally:
            server.release.set()
        if held:
            result = json.loads(follow(p, ticket))
            assert result == {"failed":False, "data":{"version":"v1","calls":2}}, result
            row["new_completed_before_old"] = True
        settled(p, kind, 1, orig)
        row["pss_settled_kib"] = snapshot(p)["pss_kib"]
        if held:
            rev = request(p, "inspect")["revision"]
            rollback = request(p, "rollback_code", expected_revision=rev)
            assert rollback["changed"] == ["counter"]
            echo(p, "native", "v1", key="fresh", session="rollback")
            row["rollback_recreated_private_state"] = True
            settled(p, kind, 1)
            request(p, "assemble", expected_revision=rev+1, layout={"driver":"rust","tools":[]})
            settled(p, kind, 0)
            row["all_instances_retired"] = True
        h.stop()
        assert not list(h.cache.iterdir())
        return row


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", type=Path, required=True)
    ap.add_argument("--rounds", type=int, default=25)
    args = ap.parse_args()
    args.dir.mkdir(parents=True, exist_ok=True)
    modes = list(SUFFIX)
    rng = random.Random(256112)
    samples = {mode: [] for mode in modes}
    with fixture() as server:
        checks = {mode: exercise(server, mode, True) for mode in modes}
        print("Overlapping versions, failed import, rollback, detach passed for", modes, flush=True)
        for i in range(args.rounds + 1):
            rng.shuffle(modes)
            for mode in modes:
                row = exercise(server, mode, False)
                if i:
                    samples[mode].append(row)
    report = {mode: {key: describe([v[key] for v in rows]) for key in rows[0]}
              for mode, rows in samples.items()}
    record = {"checks":checks, "samples":samples,"summary":report}
    (args.dir/"guest.json").write_text(json.dumps(record,indent=2)+"\n")
    print({name: r["ready_ms"] for name,r in report.items()}, flush=True)


if __name__ == "__main__":
    main()
