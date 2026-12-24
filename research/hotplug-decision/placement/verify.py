"""Recompute published summaries and check the outcomes without rebuilding."""
from pathlib import Path
import json
import sys

from paired import summarize as paired_summary
from groups import chunks, summarize as group_summary


def read(folder, name):
    return json.loads((folder / (name + ".json")).read_text())


def verify(folder):
    p = read(folder, "paired")
    assert p["n"] == 41
    assert set(p["data"]) == {"native","worker"}
    assert paired_summary(p["data"]) == p["summary"]
    for mode, rows in p["data"].items():
        assert len(rows) == 41
        n = int(mode == "worker")
        for r in rows:
            assert r["commit_ms"] <= r["ready_ms"]
            assert r["active"]["children"] == r["settled"]["children"] == n
            assert r["overlap"]["children"] == 2*n
    faults = read(folder,"faults")
    assert len(faults)==4
    for label,outcome in faults.items():
        assert outcome["trials"]==5 and outcome["candidate_probe_ran"]
        if label=="native/exit":
            assert not outcome["host_alive"] and outcome["host_exit_code"]==86
        else:
            assert outcome["host_alive"] and outcome["guard_retained"]
            assert outcome["repair_accepted"] and outcome["continued_count"]==2
    g = read(folder,"groups")
    assert set(g["data"])=={"0","1","2","4","8","1+7"}
    assert set(g["checks"])==set(g["data"])-{"0"}
    assert all(row["failed_candidate_kept_all_8"] for row in g["checks"].values())
    for dataset in (g,read(folder,"reverse")):
        assert group_summary(dataset["data"])==dataset["summary"]
        for key,rows in dataset["data"].items():
            width = int(key) if key.isnumeric() else key
            size = len(chunks(width)[0])
            workers = len(chunks(width)) if width else 0
            assert len(rows)==21
            for r in rows:
                assert r["reloaded_images"]==size
                assert r["unchanged_counters_reset"]==size-1
                assert r["active"]["children"]==r["settled"]["children"]==workers
                assert r["overlap"]["children"]==workers+int(bool(workers))
    print("Verified 41 pairs, 20 candidate failures, 6 group arrangements and the reverse control.")


if __name__=="__main__":
    if not __debug__:
        raise RuntimeError("Enable assertions")
    verify(Path(sys.argv[1]))
