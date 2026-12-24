"""Linux memory breakdown for the previous eight-plugin workload. No remote model."""
import json
from pathlib import Path
import random
import sys
import re
import subprocess
from statistics import median
from time import sleep
from types import SimpleNamespace

from paired import model, blocked
from groups import configure, touch, inspect, publish
from group_build import WORK, digest
from restart import (BINS, bare_env, call, children, echo, fixture, follow, instance,
                     mapped, ms, now, request, write)

FIELDS = ("Pss", "Rss", "Pss_Anon", "Pss_File", "Pss_Shmem", "Private_Dirty", "SwapPss")


def read_values(path):
    return {k: int(v) for k, v in re.findall(r"^(\w+):\s+(\d+)", path.read_text(), re.M)}


def memory(pid):
    base = Path("/proc") / str(pid)
    rollup = read_values(base / "smaps_rollup")
    values = {k: rollup[k] for k in FIELDS}
    values["Threads"] = read_values(base / "status")["Threads"]
    block = (base / "smaps").read_text()
    libs = sum(int(match[1]) for match in re.finditer(
        r"^[a-f0-9]+-[a-f0-9]+\s+[^\n]*/memfd:aios-native-[^\n]*\n"
        r"(?:[A-Za-z_0-9]+:[^\n]*\n)*?Pss:\s+(\d+)", block, re.M))
    values["LibraryMappings"] = libs
    return values


def probe():
    cases = []
    for command, names in [
        ([WORK / "footprint"], ["program", "kernel", "empty_scope"]),
        ([WORK / "build/release/examples/native_profiles", "--hold"], ["ready at revision 1"])]:
        with subprocess.Popen(command, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              env=bare_env()) as proc:
            for stage in names:
                assert proc.stdout.readline().strip() == stage
                cases.append(memory(proc.pid))
                proc.stdin.write("\n")
                proc.stdin.flush()
            assert proc.wait(timeout=5) == 0
    return dict(zip(("program", "kernel", "empty_scope", "two_components"), cases))


def snapshot(proc):
    processes = {"agent": memory(proc.pid)}
    for pid in sorted(children(proc)):
        n = len(mapped(SimpleNamespace(pid=pid)))
        assert n in (1, 7)
        name = f"host_{n}"
        if name in processes:
            name += "_other"
        processes[name] = memory(pid)
        assert processes[name]["LibraryMappings"] > 0
    processes["total"] = {k: sum(row[k] for row in processes.values())
                          for k in processes["agent"]}
    return processes


def components(view):
    return sorted(view["components"])


def control(server, executable):
    with instance(server, "native") as h:
        h.bin = executable
        del h.config["native"]
        h.config["profiles"]["native"] = {"driver":"rust", "tools":[]}
        write(h.profile, h.config)
        _, view = h.start()
        data = {"empty_ready": snapshot(h.p)["total"]}
        assert len(components(view)) == 7 and not children(h.p)
        for i in range(9):
            ticket = call(h.p, str(i), "hello", f"control-{i}")
            assert "hello" in follow(h.p, ticket)
        data["empty_used"] = snapshot(h.p)["total"]
        h.stop()
        return data, components(view)


def wait_for_count(h, n):
    start = now()
    while len(children(h.p)) != n:
        assert ms(start) < 5000
        sleep(.002)
    sleep(.015)
    assert len(children(h.p)) == n


def group(server, executable, width):
    server.entered.clear()
    server.release.clear()
    with instance(server, "native") as h:
        h.bin = executable
        configure(h, width)
        _, view = h.start()
        assert len(components(view)) == 9
        p = h.p
        inspect(p, width, 8)
        data = {"group_ready": snapshot(p)}
        blocked(p, "before")
        echo(p, "native", "v1", key="warm")
        for i in range(2, 9):
            assert touch(p, i, "warm") == 1
        data["group_used"] = snapshot(p)
        prior = call(p, "held", "pinned", "held")
        try:
            assert server.entered.wait(5)
            publish(h, width, "v2")
            h.live(view)
            inspect(p, width, 8 + int(width[0]))
            data["overlap"] = snapshot(p)
            echo(p, "native", "v2", key="new", session="other")
        finally:
            server.release.set()
        assert json.loads(follow(p, prior))["data"] == {"calls": 2, "version": "v1"}
        wait_for_count(h, 2)
        inspect(p, width, 8)
        data["settled"] = snapshot(p)
        request(p, "assemble", expected_revision=view["revision"] + 1,
                layout={"driver":"rust", "tools":[]})
        wait_for_count(h, 0)
        assert not mapped(p)
        data["all_off"] = snapshot(p)
        h.stop()
        return {s + "/" + name: row for s, state in data.items() for name, row in state.items()
                if not (s=="overlap" and name.startswith("host_"))}


def summarize(rows):
    return {key: {metric: median(sample[key][metric] for sample in rows)
                  for metric in state} for key, state in rows[0].items()}


def verify(report):
    assert report["n"] == 21 and len(report["components"]) == 7
    for key, variants in report["results"].items():
        rows = variants["runs"]
        assert len(rows) == 21 and summarize(rows) == variants["medians"]
        if key == "kernel":
            continue
        for row in rows:
            for phase in ("group_ready", "group_used", "settled"):
                for field in FIELDS:
                    assert row[phase+"/total"][field] == sum(
                        row[phase+"/"+member][field] for member in ("agent","host_1","host_7"))
            assert row["group_used/total"]["LibraryMappings"] > 0
            assert row["all_off/total"]["LibraryMappings"] == 0
            assert row["larger_overlap/total"]["LibraryMappings"] > row["overlap/total"]["LibraryMappings"]
            assert row["larger_all_off/total"]["LibraryMappings"] == 0
    assert report["results"]["release"]["sha256"] != report["results"]["compact"]["sha256"]


def main():
    if not __debug__:
        raise RuntimeError("Enable assertions")
    if len(sys.argv) > 1:
        verify(json.loads(Path(sys.argv[1]).read_text()))
        print("Verified all staged memory snapshots and medians")
        return
    paths = {"release":BINS/"agent", "compact":WORK/"size-build/release/aios-agent"}
    results = {k: {"sha256":digest(p), "file_bytes":p.stat().st_size, "runs":[]}
               for k,p in paths.items()}
    results["kernel"] = {"runs":[]}
    order = list(paths)
    rng = random.Random(9653)
    with fixture() as basic, model() as with_tools:
        for i in range(22):
            row = probe()
            if i:
                results["kernel"]["runs"].append(row)
            rng.shuffle(order)
            for k in order:
                path = paths[k]
                row, names = control(basic, path)
                row.update(group(with_tools, path, "1+7"))
                other = group(with_tools, path, "7+1")
                row.update({"larger_" + k: v for k, v in other.items() if k.endswith("/total")})
                if i:
                    results[k]["runs"].append(row)
    for mode, variant in results.items():
        variant["medians"] = stats = summarize(variant["runs"])
        for key, snap in stats.items():
            print(mode, key, snap["Pss"], snap["Rss"], snap["Pss_Anon"], snap["Pss_File"],
                  snap["Pss_Shmem"], snap["LibraryMappings"], snap["Threads"])
    report = {"n":21, "unit":"KiB except Threads", "components":names,
              "group_host_sha256":digest(WORK/"fixture/host"),
              "artifacts":json.loads((WORK/"fixture/allowed.json").read_text()), "results":results}
    verify(report)
    (WORK / "footprint-ab.json").write_text(json.dumps(report, separators=(",",":"))+"\n")


if __name__ == "__main__":
    main()
