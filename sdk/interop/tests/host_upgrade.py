"""Check a host-only update in a copy of a trusted, prepared SDK."""
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab


def snapshot(home):
    return {path.relative_to(home): lab.sha(path) for path in home.rglob("*") if path.is_file()}


def exercise(home):
    lab.check_sdk()
    shutil.copytree(lab.HOME, home)
    program = home / "plugin-host"
    cli = [sys.executable, "-B", lab.HERE / "lab.py"]
    env = dict(os.environ, PLUGIN_SDK_HOME=str(home))
    # Without a marker a matching executable could mask a no-op update.
    program.write_bytes(b"replace this inactive test executable")
    before = snapshot(home)
    sp.run([*cli, "rebuild-host"], env=env, check=True)
    after = snapshot(home)
    lab.require(before.pop(Path("plugin-host")) != after.pop(Path("plugin-host")), "host not updated")
    lab.require(before == after, "host rebuild modified SDK, plugins or approvals")
    sp.run([program, "--help"], env=dict(lab.ENV, LD_LIBRARY_PATH=str(home)), check=True, timeout=10)

    # A valid local record for a *different* ABI must not authorize replacement.
    # This deliberately different fixture is never executed.
    abi = home / lab.ABI.name
    with abi.open("ab") as stream:
        stream.write(b"not the linked ABI")
    spec = home / "compiler.json"
    lab.write_json(spec, dict(lab.read(spec), abi=lab.sha(abi)))
    before = snapshot(home)
    failed = sp.run([*cli, "rebuild-host"], env=env, capture_output=True, text=True)
    lab.require(failed.returncode and "ABI library changed" in failed.stderr, failed.stderr)
    lab.require(snapshot(home) == before, "failed ABI check changed the deployment")
    print("Host-only rebuild preserves the SDK, approvals and profiles. ABI mismatch leaves every file intact.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp) / "runtime")
