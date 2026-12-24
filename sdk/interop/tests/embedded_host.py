"""Exercise the typed host library with real, independently built Rust images."""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab


def exercise(work):
    sdk = lab.check_sdk()
    lab.require(sdk["contract"] is None, "run lab.py prepare --minimal first")
    # An application must use its own matching build of the ABI. Never load a
    # plugin on the strength of the toolchain version or source ID alone.
    env = dict(lab.TOOLS, RUSTFLAGS="-Cprefer-dynamic", CARGO_TARGET_DIR=str(lab.CARGO))
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    output = sp.check_output([
        "cargo", "test", "--locked", "--offline", "--release", "--no-run", "--message-format=json",
        "-p", "plugin-host", "--test", "embedding",
    ], cwd=lab.ROOT, env=env, text=True)
    artifacts = [json.loads(line) for line in output.splitlines()]
    abi, = [Path(f) for row in artifacts for f in row.get("filenames", [])
            if Path(f).name == lab.ABI.name]
    lab.require(lab.sha(abi) == sdk["abi"], "different ABI build in the test executable")
    executable, = [row["executable"] for row in artifacts
                   if row.get("executable") and row["target"]["name"] == "embedding"]
    images = work / "plugins"
    lab.write_profile(images, [{"id": "site-provider", "name": "provider-v1", "disabled": True}], "embedded")
    for name in ("provider-v1", "provider-v2"):
        digest = lab.build(name, HERE / "site_provider.rs", work)
        lab.approve(work, name, digest, True, images, "embedded")
    v2 = images / "provider-v2.approved.json"
    lab.write_json(v2, dict(lab.read(v2), config="updated"))
    shutil.copyfile(images / "provider-v2.so", images / "bad.so")
    lab.write_json(images / "bad.approved.json", dict(lab.read(v2), digest="00" * 32))
    result = sp.check_output([executable, "--ignored", "--exact", "embedded_hot_swap"],
                             timeout=30, text=True, env=dict(lab.ENV, PLUGIN_TEST_IMAGES=str(images)))
    lab.require("test embedded_hot_swap ... ok" in result, result)
    print(result, end="")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp))
