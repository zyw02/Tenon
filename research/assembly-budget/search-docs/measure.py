"""Run the AIOS search_docs comparison and re-evaluate the saved observations."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import statistics
import subprocess

HERE = Path(__file__).resolve().parent
MODES = {"dylib": "search_docs.so", "rust-worker": "doc-search-worker", "ts-worker": "worker.js"}
TERMS = ("动态库", "工具调用", "会话管理", "不存在的文档编号_X0219742")
BATCHES = (20261214, 4352817)
ROUNDS = 21
CALLS = 128


def sha(data):
    return hashlib.sha256(data).hexdigest()


def inventory(paths):
    return {f.name: {"bytes": f.stat().st_size, "sha256": sha(f.read_bytes())} for f in paths}


def reference(root):
    # Compute exact answers independently of either plugin. Preserve whitespace.
    docs = sorted(root.glob("*.md"))
    assert docs and all(f.is_file() and not f.is_symlink() for f in docs)
    replies, counts = [], {}
    for term in TERMS:
        rows = [(f.name, n, text) for f in docs
                for n, text in enumerate(f.read_text().splitlines(), 1) if term in text]
        answer = "".join(f"{file}:{n}:{text}\n" for file, n, text in rows)
        replies.append([term, answer])
        counts[term] = {"files": len({r[0] for r in rows}), "lines": len(rows),
                        "sha256": sha(answer.encode())}
    assert counts[TERMS[0]]["lines"] > 0 and counts[TERMS[-1]]["lines"] == 0
    return inventory(docs), replies, counts


def read(cmd):
    return subprocess.check_output(cmd, text=True).strip()


def run(work):
    target = work.resolve(strict=True) / "run"
    actors = [target / n for n in (*MODES.values(), "check", "libplugin_abi.so")]
    before = inventory(actors)
    docs, expected, queries = reference(target / "docs")
    (target / "queries.json").write_text(json.dumps(expected, ensure_ascii=False))
    std = read(["rustc", "--print", "target-libdir"])
    node = Path(os.environ["NODE"]).resolve(strict=True)
    meta = {
        "rustc": read(["rustc", "-V"]),
        "node": read([node, "-v"]),
        "tsc": read([node, os.environ["TSC"], "--version"]),
        "os": platform.platform(),
        "files": docs, "validation": queries, "artifacts": before,
        "term": TERMS[0], "warmup": 48, "per_round": CALLS,
    }
    env = dict(os.environ, NODE=str(node), LD_LIBRARY_PATH=f"{target}:{std}")
    rows = []
    for batch, seed in enumerate(BATCHES, 1):
        rng = random.Random(seed)
        for i in range(1, ROUNDS + 1):
            order = list(MODES)
            rng.shuffle(order)
            for mode in order:
                output = subprocess.check_output(
                    [target / "check", mode, str(CALLS)], cwd=target, env=env,
                    text=True, timeout=30)
                times = json.loads(output)
                assert len(times) == CALLS and all(isinstance(v, int) and v > 0 for v in times)
                rows.append({"batch": batch, "round": i, "mode": mode, "ns": times})
        print(f"Batch {batch} passed.", flush=True)
    assert inventory(actors) == before
    assert (docs, expected, queries) == reference(target / "docs")
    return {"meta": meta, "rows": rows}


def report(data):
    meta = data["meta"]
    query = meta["validation"][meta["term"]]
    print(f"{len(meta['files'])} documents, {query['files']} matched, {query['lines']} lines")
    rows = data["rows"]
    assert len(rows) == len(BATCHES) * ROUNDS * len(MODES)
    for batch in range(1, len(BATCHES) + 1):
        for i in range(1, ROUNDS + 1):
            selected = [r for r in rows if r["batch"] == batch and r["round"] == i]
            assert len(selected) == len(MODES) and {r["mode"] for r in selected} == set(MODES)
    for mode, artifact in MODES.items():
        times = [r for r in rows if r["mode"] == mode]
        assert all(len(r["ns"]) == CALLS and min(r["ns"]) > 0 for r in times)
        values = [duration for r in times for duration in r["ns"]]
        medians = [statistics.median(v for r in times if r["batch"] == batch for v in r["ns"])
                   for batch in range(1, len(BATCHES)+1)]
        print(mode, len(values), "calls", f"{meta['artifacts'][artifact]['bytes']/1024:.2f} KiB",
              f"P50 {statistics.median(values)/1e6:.3f} ms",
              f"P95 {sorted(values)[(95*len(values)+99)//100-1]/1e6:.3f} ms",
              "batch P50 (ms)", *(round(t/1e6, 3) for t in medians))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("keep Python assertions enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("--run", type=Path, help="temporary directory containing the build")
    parser.add_argument("--check-source", action="store_true")
    flags = parser.parse_args()
    if flags.run:
        result = run(flags.run)
        report(result)
        with (flags.run / "trials.json").open("x") as f:
            json.dump(result, f, ensure_ascii=False, indent=None, separators=(",", ":"))
            f.write("\n")
    else:
        result = json.loads((HERE / "trials.json").read_text())
        report(result)
    if flags.check_source:
        manifest, _, queries = reference(HERE.parents[2] / "docs")
        assert result["meta"]["files"] == manifest
        assert result["meta"]["validation"] == queries
        print("Document hashes and expected search results match.")
