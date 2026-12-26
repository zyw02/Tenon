#!/usr/bin/env python3
"""Run the standalone and embedded host checks without touching a deployed SDK."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
LAB = ROOT / "sdk/interop"


def verify(tmp: Path, repeat: int, cordis: bool) -> None:
    env = dict(os.environ, RUSTUP_TOOLCHAIN="1.98.1", PYTHONDONTWRITEBYTECODE="1",
               PLUGIN_SDK_HOME=str(tmp / "full"))
    node = env.get("PLUGIN_SDK_NODE", "node")

    def run(*args):
        print("+", *args, flush=True)
        subprocess.run(args, cwd=ROOT, env=env, check=True)

    def prepare(*args):
        run("cargo", "run", "--bin", "kernel", "--locked", "--offline", "--", "prepare", *args)

    def check(name, *args):
        run(sys.executable, "-B", LAB / "tests" / (name + ".py"), *args)

    prepare("--examples")
    check("lab", "--fixtures", "--late-build", "--repeat", str(repeat))
    check("discovery")
    run(sys.executable, "-B", "native/dylib/verification/late_listener.py")
    if cordis:
        run(node, LAB / "tests/cordis.mjs")

    env["PLUGIN_SDK_HOME"] = str(tmp / "minimal")
    prepare()
    run("cargo", "test", "--locked", "--offline", "-p", "plugin-host", "--test", "commands",
        "--", "--ignored", "--test-threads=1")
    check("dynamic_assembly")
    check("commands")
    for name in ("host_entry", "host_upgrade", "embedded_host", "delivery", "discovery"):
        check(name)
    for example in ("late_memory", "scoped_memory"):
        check(example)
    for name in ("scopes", "late_init", "optional_init", "public_hooks", "async_features",
                 "provision", "groups", "addons", "children", "replicas", "default_admission",
                 "combined_admission", "backpressure"):
        check(name)
    check("project_name", "--image")
    if cordis:
        run(node, LAB / "tests/scoped_reference.mjs")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeat", type=int, default=8, help="swaps for each provider and listener")
    parser.add_argument("--cordis", action="store_true", help="also compare the installed Cordis SDK")
    args = parser.parse_args()
    if args.repeat < 1:
        parser.error("--repeat must be positive")
    with tempfile.TemporaryDirectory(prefix="kernel-check-") as tmp:
        verify(Path(tmp), args.repeat, args.cordis)
