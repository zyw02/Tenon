"""Constrained synthesis from simulated traces. No LLM, Cargo project or live data."""
from hashlib import sha256
from pathlib import Path
import argparse
import json
import os
import random
import shutil
import subprocess
import tempfile
import time

from compare import ask, host

# Candidates carry only an observed quality and an estimated duration. The
# evaluator records the selected index; a policy can abstain by returning 4.
def observations(seed, n):
    rng = random.Random(seed)
    return [[(rng.randint(1, 100), rng.randint(1, 100)) for _ in range(4)]
            for _ in range(n)]


def pack(row):
    return sum((q + (d << 8)) << (16 * i) for i, (q, d) in enumerate(row))


def label(row, *, realtime):
    # The external task definition does not change when we replace a policy.
    # Deliberately differs from both prebuilt versions in the comparison.
    valid = [(q, -i) for i, (q, d) in enumerate(row) if not realtime or d <= 57]
    return -max(valid)[1] if valid else 4


def fit(samples):
    # Search two scoring rules and 101 thresholds using historical labels.
    # No holdout examples enter this function. The generator can only emit
    # a numeric threshold and one of two reviewed arithmetic expressions.
    def correct(rule, bound):
        def predict(row):
            eligible = [i for i, (_, d) in enumerate(row) if d <= bound]
            return max(eligible, key=lambda i: row[i][0] if rule == "quality" else -row[i][1],
                       default=4)
        return sum(predict(x) == y for x, y in samples)
    return max((correct(rule, d), rule, d)
               for rule in ("quality", "speed") for d in range(101))


def generate(rule, bound):
    assert 0 <= bound <= 100
    score = {"quality": "item as u8", "speed": "255 - delay"}[rule]
    return f"""#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {{ core::arch::wasm32::unreachable() }}
#[unsafe(no_mangle)]
pub extern "C" fn rank(word: u64)->u32 {{
    let (mut best, mut value) = (4,0u8);
    for i in 0..4 {{
        let item = (word >> (16*i)) as u16;
        let delay = (item >> 8) as u8;
        let score = {score};
        if delay <= {bound} && (best == 4 || score > value) {{
            best = i;
            value = score;
        }}
    }}
    best
}}
"""


def compile_candidate(root, rule, bound):
    source = root / "candidate.rs"
    source.write_text(generate(rule, bound))
    tmp = root / "pending.wasm"
    t = time.monotonic_ns()
    subprocess.run(["rustc", "--edition=2024", "-O", "-Cstrip=symbols",
                    "--crate-type=cdylib", "--target=wasm32-unknown-unknown",
                    "-Clink-arg=-zstack-size=65536", str(source), "-o", str(tmp)],
                   cwd=root, timeout=30, check=True)
    build_ms = (time.monotonic_ns() - t) / 1e6
    artifact = sha256(tmp.read_bytes()).hexdigest()
    tmp.chmod(0o400)
    return tmp, artifact, build_ms


def evaluate(p, scope, rows, realtime):
    hits = 0
    for row in rows:
        index = int(ask(p, f"get {scope} {pack(row)}"))
        hits += index == label(row, realtime=realtime)
    return hits


def experiment(bins, root):
    shutil.copyfile(bins / "v1.wasm", root / "v1.wasm")
    assert not (root / "v2.wasm").exists()
    with host(bins / "wasm", root) as p:
        pid = p.pid
        ask(p, "load live v1")
        ask(p, "load offline v1")
        base = ask(p, "status live").split()[0]
        train = observations(72, 256)
        score, rule, bound = fit([(row, label(row, realtime=True)) for row in train])
        tmp, artifact, build_ms = compile_candidate(root, rule, bound)
        target = root / "v2.wasm"
        assert all(artifact != sha256((bins / name).read_bytes()).hexdigest()
                   for name in ("v1.wasm", "v2.wasm"))
        os.replace(tmp, target)
        ask(p, f"load staging v2@{artifact}")
        results = {}
        for scope in ("live", "offline"):
            cases = observations(73, 128)
            is_live = scope == "live"
            old = evaluate(p, scope, cases, is_live)
            new = evaluate(p, "staging", cases, is_live)
            results[scope] = {"old": old, "candidate": new, "promoted": new > old}
        if not results["live"]["promoted"] or results["offline"]["promoted"]:
            raise RuntimeError(f"unexpected promotion decision {results}")
        promote = f"promote {base} {artifact}"
        # A different binary is now published under the evaluated file name.
        # A release must reject it even if both implement the right interface.
        target.rename(tmp)
        shutil.copyfile(bins / "v2.wasm", target)
        assert "hash mismatch" in ask(p, promote, error=True)
        assert ask(p, "status live").split()[0] == base
        os.replace(tmp, target)
        assert ask(p, promote) == "0 0 1 4"
        assert "stale baseline" in ask(p, promote, error=True)
        ask(p, "close staging")
        unseen = observations(74, 256)
        for scope in ("live", "offline"):
            kept = evaluate(p, scope, unseen, scope == "live")
            results[scope]["new_task_hits"] = kept
            assert kept == len(unseen)
        assert ask(p, "status offline") == "1 2"
        assert ask(p, "swap v1") == "1 1 0 3"
        assert p.poll() is None and p.pid == pid
        for scope in ("live", "offline"):
            ask(p, f"close {scope}")
        assert ask(p, "status live").split()[1] == "0"
    return dict(simulated=True, training=256, training_hits=score, rule=rule, ceiling=bound,
                build_ms=round(build_ms, 2), wasm_sha256=artifact, wasm_bytes=target.stat().st_size,
                evaluation_per_scope=128, unseen_per_scope=len(unseen), groups=results,
                same_process=True, pinned_call=True, rollback=True,
                rejected_wrong_bytes=True, rejected_stale_baseline=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="policy-") as work:
        print(json.dumps(experiment(args.bin.resolve(strict=True), Path(work)), indent=2))
