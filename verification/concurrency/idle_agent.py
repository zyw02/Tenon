"""Compare public agent builds after a readiness query, before submitting a turn."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "agent" / "tests"))
from native_agent import agent, build_config, request, write


def observe(binary, enabled):
    with TemporaryDirectory() as tmp:
        path = Path(tmp) / "config.json"
        config = build_config(Path(tmp), 1, argparse.Namespace(dsh_root=None))
        config["blocking_pool"] = {"workers": 4, "queue_capacity": 4096,
                                   "queue_bytes": 32 * 1024 * 1024}
        if enabled:
            config["async_runtime"] = {"workers": 4, "max_in_flight": 64}
        write(path, config)
        with agent(binary, path) as process:
            stats = request(process, "inspect_scheduling")
            assert stats["blocking_pool"]["admitted"] == 0
            if enabled:
                assert stats["execution"]["blocking_threads"] == 0
            proc = Path("/proc") / str(process.pid)
            memory = (proc / "smaps_rollup").read_text()
            threads = len(list((proc / "task").iterdir()))
            return dict(rss_kib=int(re.search(r"^Rss:\s*(\d+)", memory, re.M)[1]),
                        pss_kib=int(re.search(r"^Pss:\s*(\d+)", memory, re.M)[1]),
                        threads=threads)


def main():
    options = argparse.ArgumentParser(description=__doc__)
    options.add_argument("standard", type=Path, help="build with provider-http")
    options.add_argument("cooperative", type=Path, help="build with async-http")
    options.add_argument("--original", type=Path, help="pre-change provider-http build")
    options.add_argument("--rounds", type=int, default=9)
    args = options.parse_args()
    rows = [("standard", args.standard, False), ("compiled", args.cooperative, False),
            ("enabled", args.cooperative, True)]
    if args.original:
        rows.insert(0, ("original", args.original, False))
    hashes = {f: hashlib.sha256(f.read_bytes()).hexdigest() for _, f, _ in rows}
    for r in range(args.rounds):
        for mode, path, enabled in (rows if r % 2 == 0 else reversed(rows)):
            result = observe(path.resolve(), enabled)
            print(json.dumps(dict(mode=mode, round=r, bytes=path.stat().st_size,
                                  sha256=hashes[path], **result)), flush=True)


if __name__ == "__main__":
    main()
