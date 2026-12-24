"""Build 32 separate local SDK libraries and one host pinned to their hashes."""
import json
import os
import shutil
import subprocess as sp
from hashlib import sha256
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORK = Path(os.environ["PL_WORK"])
assert WORK.resolve() == HERE.parents[3]/"target/hotplug-placement/scale"
OUT = WORK / "fixture"
IDS = ["counter"] + [f"counter{i}" for i in range(2,33)]


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def main(*, all_versions=False):
    OUT.mkdir(exist_ok=True)
    work_deps = WORK/"build/release/deps"
    cmd = ["cargo", "build", "--release", "--offline", "--locked"]
    artifacts = sp.check_output([*cmd,"--lib","--message-format=json"],text=True, cwd=HERE.parent)
    libs = {data["target"]["name"]:lib for data in map(json.loads,artifacts.splitlines())
            if data["reason"]=="compiler-artifact" for lib in data["filenames"] if lib.endswith(".rlib")}
    pins = {}
    for i, name in enumerate(IDS):
        pins[name] = []
        for version in (["v1", "v2"] if i == 0 or all_versions else ["v1"]):
            file = OUT / f"{name}-{version}.so"
            file.unlink(missing_ok=True)
            sp.run(["rustc","--edition=2024","-O","--crate-type","cdylib","--crate-name",name,
                    "-Cstrip=symbols","-L","dependency="+str(work_deps),
                    "--extern","plugin_native_abi="+libs["plugin_native_abi"],
                    "--extern","serde_json="+libs["serde_json"], HERE/"plugin.rs","-o",file],
                   check=True,env=dict(os.environ,TEST_PLUGIN_ID=name,TEST_FIRST=str(1+4*i),AIOS_TOOL_VERSION=version))
            file.chmod(0o500)
            pins[name].append(digest(file))
    pinned = OUT/"allowed.json"
    pinned.write_text(json.dumps(pins))
    # Retain the dependency versions used in the 8-plugin comparison.
    w = WORK/"group"
    w.mkdir(exist_ok=True)
    for f in ["main.rs","catalog.rs"]:
        shutil.copyfile(HERE/f,w/f)
    package = HERE.parent/"group"
    shutil.copyfile(package/"Cargo.lock", w/"Cargo.lock")
    (w/"Cargo.toml").write_text((package/"Cargo.toml").read_text().replace(
        "../../../../native",str(HERE.parents[3]/"native")))
    sp.run(cmd,cwd=w,env=dict(os.environ,PL_PINS=str(pinned)),check=True)
    (OUT/"host").unlink(missing_ok=True)
    shutil.copyfile(WORK/"build/release/hp-group", OUT/"host")
    (OUT/"host").chmod(0o500)


if __name__=="__main__":
    main()
