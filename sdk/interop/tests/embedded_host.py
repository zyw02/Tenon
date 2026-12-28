"""Exercise the typed host library with real, independently built Rust images."""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile

HERE = Path(__file__).resolve().parent
import lab


def build_test(work, name):
    sdk = lab.check_sdk()
    lab.require(sdk["contract"] is None, "run kernel prepare first")
    # An application must use its own matching build of the ABI. Never load a
    # plugin on the strength of the toolchain version or source ID alone.
    target = lab.CARGO / "portable-v2"
    sysroot = Path(sp.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    cargo = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    paths = [(lab.ROOT, "kernel"), (target, "build"), (cargo, "cargo"), (sysroot, "toolchain")]
    remap = [f"--remap-path-prefix={p}=/rust/{label}"
             for p, label in sorted(paths, key=lambda pair: len(pair[0].parts))]
    script = work/"abi.ld"
    script.write_text("SECTIONS { /DISCARD/ : { *(.comment) } } INSERT AFTER .text;\n")
    env = dict(os.environ, RUSTC_WRAPPER=str(lab.PROGRAM), PLUGIN_BUILD_REMAP=json.dumps(remap),
               PLUGIN_BUILD_ABI_SCRIPT=str(script), CARGO_TARGET_DIR=str(target),
               PLUGIN_PORTABLE_HOST="1", RUSTFLAGS="-Cprefer-dynamic", CARGO_INCREMENTAL="0")
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    output = sp.check_output([
        "cargo", "test", "--locked", "--offline", "--release", "--no-run", "--message-format=json",
        "-p", "plugin-host", "--test", name,
    ], cwd=lab.ROOT, env=env, text=True)
    artifacts = [json.loads(line) for line in output.splitlines()]
    abi, = [Path(f) for row in artifacts for f in row.get("filenames", [])
            if Path(f).name == lab.ABI.name]
    lab.require(lab.sha(abi) == sdk["abi"], "different ABI build in the test executable")
    executable, = [row["executable"] for row in artifacts
                   if row.get("executable") and row["target"]["name"] == name]
    return executable


def exercise(work):
    executable = build_test(work, "embedding")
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
                             timeout=30, text=True, env=dict(lab.ENV, LD_LIBRARY_PATH=str(lab.HOME), PLUGIN_TEST_IMAGES=str(images)))
    lab.require("test embedded_hot_swap ... ok" in result, result)
    print(result, end="")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp))
