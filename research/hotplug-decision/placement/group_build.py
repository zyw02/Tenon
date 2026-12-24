"""Build eight distinct, reviewed Rust fixture plugins plus two revisions."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
WORK = Path(os.environ["PL_WORK"])
FOLDER = WORK / "fixture"
MEMBERS = ["counter"] + [f"counter{i}" for i in range(2,9)]


def digest(p):
    return sha256(p.read_bytes()).hexdigest()


def build():
    assert WORK.resolve() == ROOT/"target/hotplug-placement"
    FOLDER.mkdir(exist_ok=True)
    cargo = ["cargo","build","--release","--offline","--locked"]
    out = subprocess.check_output([*cargo,"--message-format=json","--lib"],cwd=HERE,text=True)
    libs = {}
    for artifact in map(json.loads,out.splitlines()):
        if artifact["reason"]=="compiler-artifact":
            for lib in artifact["filenames"]:
                if lib.endswith(".rlib"):
                    libs[artifact["target"]["name"]] = lib
    deps = WORK/"build/release/deps"
    template = (ROOT/"agent/examples/native_tool.rs").read_text()
    pins = {k:[] for k in MEMBERS}
    with tempfile.TemporaryDirectory(dir=WORK/"tmp") as d:
        src = Path(d)/"member.rs"
        for i,name in enumerate(MEMBERS):
            tool = "echo" if not i else f"echo{i+1}"
            for version in (("v1","v2","exit") if not i else ("v1",)):
                code = template.replace('"counter"', json.dumps(name)).replace('"echo"', json.dumps(tool))
                if version=="exit":
                    label='            "describe" =>'
                    assert code.count(label)==1
                    code=code.replace(label,'''
            "describe" if std::path::Path::new(".simulate-exit").is_file() => {
                std::fs::write(".probe-ran","yes").unwrap();
                std::process::exit(86);
            }
'''+label)
                src.write_text(code)
                image = Path(d)/f"{name}-{version}.so"
                subprocess.run(["rustc","--edition=2024","-O","--crate-type","cdylib",
                                "--crate-name",name,"-Cstrip=symbols","-L","dependency="+str(deps),
                                "--extern","plugin_native_abi="+libs["plugin_native_abi"],
                                "--extern","serde_json="+libs["serde_json"],src,"-o",image],
                               check=True,env={**os.environ,"AIOS_TOOL_VERSION":version})
                image.chmod(0o500)
                pins[name].append(digest(image))
                image.replace(FOLDER/image.name)
    pinned = FOLDER/"allowed.json"
    pinned.write_text(json.dumps(pins,indent=2)+"\n")
    subprocess.run([*cargo,"--manifest-path",HERE/"group/Cargo.toml"],cwd=HERE,
                   env={**os.environ,"PL_PINS":str(pinned)},check=True)
    new_host = FOLDER/"host.pending"
    shutil.copyfile(WORK/"build/release/hp-group",new_host)
    new_host.chmod(0o500)
    new_host.replace(FOLDER/"host")


if __name__=="__main__":
    build()
