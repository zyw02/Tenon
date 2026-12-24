"""Compare immutable SDK archives under one pinned, caller-supplied DSH installation."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import resource
from pathlib import Path
import shutil
from statistics import median
import subprocess
import tempfile
import tomllib
import zipfile

HERE = Path(__file__).resolve().parent
LOCATION = Path("verification/concurrency/cordis-sdk/live")
ORDER = ["direct", "0.2.0", "kernel", "wire-index", "local", "indexed"]
PAIRED = ["prior-kernel", "kernel", "prior-wire-index", "wire-index", "prior-indexed", "indexed"]
PROBES = ("Cargo.toml", "main.rs", "events.rs", "native.rs", "sessions.mjs", "capacity.mjs")


def archive_version(archive: Path) -> str | None:
    # Historical snapshot filenames carry a product prefix. The crate names
    # themselves are read from the verified manifests in each archive.
    match = re.fullmatch(r"[a-z][a-z0-9_-]*-sdk-([0-9]+\.[0-9]+\.[0-9]+)\.zip",
                         archive.name, flags=re.I | re.ASCII)
    return match[1] if match else None


def build(archive: Path, version: str, work: Path) -> tuple[Path, Path]:
    name = archive.stem
    if archive_version(archive) != version:
        raise ValueError("expected an SDK archive for " + version)
    checksum = archive.with_suffix(".zip.sha256").read_text().split()[0]
    if hashlib.sha256(archive.read_bytes()).hexdigest() != checksum:
        raise ValueError("checksum mismatch for " + name)
    with zipfile.ZipFile(archive) as z:
        z.extractall(work)
    root = work / name
    subprocess.run(["sha256sum", "--quiet", "-c", "SHA256SUMS"], cwd=root, check=True)
    app = root / LOCATION
    app.mkdir(parents=True)
    for f in (*PROBES, "Cargo.lock"):
        shutil.copyfile(HERE / f, app / f)
    # A historical archive can use a different crate name in macro output.
    # Adapt the disposable probes only. The archived SDK remains unmodified.
    sdk = tomllib.loads((root / "sdk/Cargo.toml").read_text())["package"]["name"]
    macros = tomllib.loads((root / "sdk/macros/Cargo.toml").read_text())["package"]["name"]
    for file in ("Cargo.toml", "Cargo.lock", "main.rs", "events.rs", "native.rs"):
        path = app / file
        text = path.read_text().replace("plugin-sdk", sdk).replace("plugin-macros", macros)
        path.write_text(text.replace("plugin_sdk", sdk.replace("-", "_")))
    options = []
    if version in ("0.2.0", "0.3.0"):
        lock = app / "Cargo.lock"
        src = lock.read_text()
        for crate in (sdk, macros):
            old = f'name = "{crate}"\nversion = "0.4.0"'
            if src.count(old) != 1:
                raise ValueError("unexpected SDK lock")
            src = src.replace(old, old.replace("0.4.0", version))
        lock.write_text(src)
        # Use the most efficient available ingress for each release. No
        # changes to the service budgets, native plugins or request count.
        options = ["--no-default-features"]
        if version == "0.3.0":
            options += ["--features", "local-channel"]
        else:
            options += ["--bin", "aios-cordis-live", "--bin", "aios-event-live"]
    elif version != "0.4.0":
        raise ValueError("unsupported SDK version")
    elif "pub fn service_backpressure(" not in (root / "src/runtime.rs").read_text():
        # Keep old source archives buildable without changing the SDK.
        options = ["--no-default-features", "--features", "local-channel,decoded-ingress"]
    env = dict(
        os.environ,
        CARGO_TARGET_DIR=str(root / "target"),
        CARGO_HOME=str(work / "home"),
        CARGO_NET_OFFLINE="true",
        CARGO_INCREMENTAL="0",
        CARGO_BUILD_JOBS="2",
    )
    subprocess.run(
        ["cargo", "+1.98.1", "build", "--release", "--offline", "--locked",
         "--manifest-path", str(app / "Cargo.toml"), *options],
        env=env, cwd=root, check=True,
    )
    return app, root / "target/release"


def order(r: int, control: bool, paired: bool = False) -> list[str]:
    if control:
        # All permutations of three paths over six consecutive rounds.
        arms = ["direct-index", "wire-index", "indexed"]
        idx = [0, 1, 2] if r % 6 < 3 else [0, 2, 1]
    else:
        # Balanced Latin square. Every path occupies every position and
        # immediately precedes every other path once per six rounds.
        arms = PAIRED if paired else ORDER
        idx = [0, 1, 5, 2, 4, 3]
    return [arms[(i + r) % len(arms)] for i in idx]


def measure(builds, rounds: int, out: Path, deps: Path, control: bool = False):
    fixture = (HERE / "../../experiment-one/dsh/package-lock.json").resolve()
    if (deps / "package-lock.json").read_bytes() != fixture.read_bytes():
        raise ValueError("DSH lock mismatch")
    if not (deps / "node_modules").is_dir():
        raise ValueError("run npm ci --prefix " + str(deps))
    current = max(builds)
    paired = not control and current == "0.4.0"
    for app, _ in builds.values():
        for file in PROBES:
            if (app / file).read_bytes() != (HERE / file).read_bytes():
                raise ValueError("stale probe " + file)
    env = dict(os.environ, AIOS_DSH_ROOT=str(deps), NODE_PATH=str(deps / "node_modules"))
    data = []
    with out.open("x") as writer:
        def record(args, **fields):
            before = resource.getrusage(resource.RUSAGE_CHILDREN)
            result = subprocess.run(
                args, check=True, text=True, env=env, stdout=subprocess.PIPE, timeout=180
            )
            after = resource.getrusage(resource.RUSAGE_CHILDREN)
            item = json.loads(result.stdout)
            item.update(fields)
            cpu = after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime
            item["wholeProcessCPUms"] = round(cpu * 1000, 3)
            print(json.dumps(item, separators=(",", ":")), file=writer, flush=True)
            data.append(item)
            return item

        for r in range(rounds):
            paths = order(r, control, paired)
            for n in (1, 1000):
                for mode in (paths if n > 1 else paths[::-1]):
                    version = min(builds) if mode.startswith("prior-") or mode == "0.2.0" else current
                    app, bins = builds[version]
                    route = "kernel" if mode == "0.2.0" else mode.removeprefix("prior-")
                    options = [route] if route in ("direct", "direct-index") else [
                        str(bins / "aios-cordis-live"), route
                    ]
                    d = record(
                        ["node", str(app / "sessions.mjs"), str(n), *options],
                        test="sessions", arm=mode, version=version, round=r + 1,
                    )
                    if (d["sessions"], d["completed"], d["steps"], d["toolCalls"], d["mode"]) != (
                        n, n, 2 * n, n, route
                    ):
                        raise ValueError("incomplete sessions or incorrect route")
                    print(r + 1, n, mode, "P95", round(d["p95"], 2),
                          "last", round(d["last"], 2), flush=True)
        if not control:
            for r in range(rounds):
                versions = list(builds)[::1 if r % 2 == 0 else -1]
                if paired:
                    for v in versions:
                        app, bins = builds[v]
                        d = record(
                            ["node", str(app / "sessions.mjs"), "1000",
                             str(bins / "aios-cordis-live"), "wire-index", "--service"],
                            test="service", version=v, round=r+1,
                        )
                        if d["completed"] != 1000 or d["reads"] != 4000:
                            raise ValueError("incomplete service burst")
                    for threads in (1, 4):
                        for v in versions:
                            record(
                                [str(builds[v][1] / "aios-native-live"), str(threads), str(300000 // threads)],
                                test="native", version=v, round=r+1,
                            )
                for count in ((1, 1000) if paired else (1, 100, 1000)):
                    for threads in (1, 4):
                        for v in versions:
                            record(
                                [str(builds[v][1] / "aios-event-live"), str(count), str(threads),
                                 str((300000 if paired else max(4000, 300000 // count)) // threads)],
                                test="events", version=v, round=r + 1,
                            )
        for n in (1, 1000):
            for arm in order(0, control, paired):
                group = [d for d in data if d.get("sessions") == n and d["arm"] == arm]
                print(n, arm, {
                    k: round(median(d[k] for d in group), 3)
                    for k in ("p50", "p95", "last", "nodeCPUms", "nodePeakKiB")
                })
    for app, _ in builds.values():
        subprocess.run(["sha256sum", "--quiet", "-c", "SHA256SUMS"], cwd=app.parents[3], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", nargs="?", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--dsh", type=Path, default=HERE / "../../experiment-one/dsh")
    parser.add_argument("--rounds", type=int, default=6, choices=range(1, 31))
    parser.add_argument("--indexed-control", action="store_true",
                        help="keep the event index on and compare direct, per-call and delegated routes")
    args = parser.parse_args()
    if args.output.exists():
        parser.error("choose a new results file")
    if args.indexed_control != (args.old is None):
        parser.error("supply the old archive only for a version comparison")
    current = archive_version(args.new)
    if current not in ("0.3.0", "0.4.0"):
        parser.error("expected SDK 0.3.0 or 0.4.0")
    with tempfile.TemporaryDirectory(prefix="aios-release-comparison-") as tmp:
        targets = {}
        if args.old is not None:
            prior = "0.3.0" if current == "0.4.0" else "0.2.0"
            targets[prior] = build(args.old.resolve(), prior, Path(tmp))
        targets[current] = build(args.new.resolve(), current, Path(tmp))
        measure(targets, args.rounds, args.output.resolve(), args.dsh.resolve(), args.indexed_control)
