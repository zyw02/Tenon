"""Validate raw results, then aggregate run-level metrics. Python stdlib only."""
import argparse
from collections import defaultdict
import csv
import gzip
import json
from pathlib import Path
from statistics import median

from run import summary, percentile


def verify(directory, row, binaries, inputs):
    run, mode = row["round"], row["mode"]
    if "binary" in row:
        return
    n = int(row["n"])
    case = row.get("case", "scale" if "expand_us" in row else "")
    tag = "-".join(p for p in [run, case, mode, str(n)] if p)
    with gzip.open(directory / f"{tag}.json.gz", "rt") as f:
        result = json.load(f)
    assert n == result["n"] == len(result["samples"]), tag
    if binaries:
        variant = "pre" if mode in {"before", "window", "window4"} else "on"
        if mode.startswith("off") or (mode == "passive" and result["binary_sha256"] == binaries["off/probe"]):
            variant = "off"
        assert result["binary_sha256"] == binaries[f"{variant}/probe"], tag
    samples = result["samples"]
    if not case:
        for key, value in summary(result).items():
            expected = "" if value is None else str(value)
            assert row[key] == expected, (tag, key, row[key], value)
        inputs[n].add(result["input_sha256"])
        assert all(s["observed"] <= s["issued"] <= s["submitted"] <= s["end"] for s in samples)
        assert max(s["end"] for s in samples) == result["end_us"]
        if result.get("trace_stats"):
            assert result["trace_stats"]["bytes"] == 1450279
            assert result["trace_sha256"] == "0839cadbd46e7adb8c4b737712c186f135c39dd35b943a9e3f92c7d076cd3232"
        else:
            assert len(result["trace"]) == int(row["ok"]) * 3
            assert {(s["id"], j) for s in samples if s["status"] == "ok" for j in range(3)} == {
                (i, j) for i, j, _, _ in result["trace"]}
        if mode.startswith("notify"):
            assert int(row["follow"]) == n
        return
    if case == "scale":
        assert sum(result["by_slot"]) == n and result["back_to"] == 1
        assert result["ready"] == (result["width"] if mode == "elastic" else 1)
        values = [us / 1000 for us in samples]
    else:
        assert n == result["events"] and {i for i, _, _ in samples} == set(range(n))
        assert 0 < result["peak"] <= (4 if case == "jobs" else 8)
        values = [us / 1000 for _, _, us in samples]
        if case == "fair":
            light = [us / 1000 for _, small, us in samples if small]
            assert len(light) == 16 and percentile(light, 95) == float(row["minority_p95_ms"])
    for p in (50, 95, 99):
        assert float(row[f"p{p}_ms"]) == percentile(values, p)
    assert float(row["last_ms"]) == max(values)
    assert float(row["ok_s"]) == round(n * 1000 / max(values), 3)


def aggregate(path, out, binaries):
    inputs, groups = defaultdict(set), defaultdict(list)
    with path.open() as f:
        reader = csv.DictReader(f)
        fields = [key for key in reader.fieldnames if key in {"binary", "case", "n", "mode", "delay", "durable"}]
        metrics = [k for k in reader.fieldnames if k not in fields + ["round", "errors"]]
        for row in reader:
            verify(path.parent, row, binaries, inputs)
            groups[tuple(row[f] for f in fields)].append(row)
    assert groups and all(len(v) == 1 for v in inputs.values()), path
    name = f"{path.parent.name}-{path.stem}" if path.stem != "footprint" else "footprint"
    with (out / f"{name}.csv").open("w") as f:
        writer = csv.writer(f)
        writer.writerow(fields + ["rounds", "summary", *metrics])
        for group, rows in groups.items():
            assert sorted(int(r["round"]) for r in rows) == list(range(len(rows))), (path, group)
            for fn in [median, min, max]:
                def calculate(key):
                    values = [float(r[key]) for r in rows if r[key] != ""]
                    return round(fn(values), 4) if values else None
                writer.writerow([*group, len(rows), fn.__name__, *(calculate(k) for k in metrics)])
    print(name, sum(map(len, groups.values())), "runs,", len(groups), "groups")


def main():
    args = argparse.ArgumentParser()
    args.add_argument("files", nargs="+", type=Path)
    args.add_argument("--binaries", type=Path, help="binaries.sha256 produced by build.sh")
    args.add_argument("--out", required=True, type=Path)
    a = args.parse_args()
    if not __debug__:
        args.error("run without -O")
    binaries = {}
    if a.binaries:
        for line in a.binaries.read_text().splitlines():
            digest, name = line.split()
            binaries[name] = digest
    a.out.mkdir(exist_ok=True, parents=True)
    for path in a.files:
        aggregate(path, a.out, binaries)


if __name__ == "__main__":
    main()
