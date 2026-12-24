"""Build isolated CLI test copies; keep the real Counter::call implementation."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess

HERE=Path(__file__).resolve().parent
ROOT=HERE.parents[1]
WORK=ROOT/"target/hotplug-evidence"
TARGET=WORK/"build"
BIN=WORK/"bin"
TEMP=WORK/"guest-cli"
records={}


def cargo(manifest, *flags):
    rows=subprocess.check_output(["cargo","build","--offline","--locked","--release",
                                  "--message-format=json","--manifest-path",manifest,*flags],text=True)
    libs={}
    for j in map(json.loads,rows.splitlines()):
        if j["reason"]=="compiler-artifact":
            for f in j["filenames"]:
                if f.endswith(".rlib"):
                    libs[j["target"]["name"]]=f
    return libs


def args_for(libs,names):
    return [x for name in names for x in ("--extern", name+"="+libs[name])]


def note(path):
    records[path.name]={"size":path.stat().st_size,"sha256":sha256(path.read_bytes()).hexdigest()}


def build_guests():
    deps=TARGET/"wasm32-unknown-unknown"/"release"/"deps"
    crates=cargo(HERE/"engines/Cargo.toml","-p","hp-payload","--lib","--target","wasm32-unknown-unknown")
    base=["rustc","--target","wasm32-unknown-unknown","-O","--edition=2024","-Cstrip=symbols"]
    sdk=TEMP/"libsdk.rlib"
    subprocess.run([*base,"--crate-name","plugin_native_abi","--crate-type","rlib",
                    ROOT/"native/sdk/src/lib.rs","-o",sdk],check=True)
    actual=ROOT/"agent/examples/native_tool.rs"
    code=actual.read_text()
    macro="plugin_native_abi::export!(Counter);"
    assert code.count(macro)==1
    (TEMP/"counter.rs").write_text(code.replace(macro,(HERE/"guest_entry.rs").read_text()))
    cmd=[*base,"--crate-type","cdylib","-L","dependency="+str(deps),"--extern","plugin_native_abi="+str(sdk),
         *args_for(crates,["serde_json"])]
    negative=subprocess.run([*cmd,actual,"-o",TEMP/"old.wasm"],text=True,capture_output=True)
    assert negative.returncode and "native plugin SDK requires panic=unwind" in negative.stderr,negative
    records["unmodified_macro"]="native plugin SDK requires panic=unwind"
    cargo(HERE/"engines/Cargo.toml","--features","package","--bin","pack")
    for version in ("v1","v2"):
        path=BIN/(version+".wasm")
        subprocess.run([*cmd,TEMP/"counter.rs","-o",path],check=True,
                       env={**os.environ,"AIOS_TOOL_VERSION":version})
        subprocess.run([TARGET/"release"/"pack",path],check=True)
        note(path)
        note(path.with_suffix(".cwasm"))


def build_hosts():
    # Only the research copy's backend and artifact extension change. Use
    # the product Agent's real loader transaction, hook/catalog and CLI.
    base=ROOT/"agent"
    deps=cargo(base/"Cargo.toml","--bin","aios-agent","--features","provider-http,native-plugins")
    main="mod guest_runtime;\n"+(base/"examples/cli/agent.rs").read_text()
    (TEMP/"main.rs").write_text(main)
    shutil.copyfile(HERE/"guest_runtime.rs",TEMP/"guest_runtime.rs")
    source=(base/"examples/cli/native.rs").read_text()
    source=source.replace("use aios_native::{Instance, Loader};","use aios_native::Loader;\nuse crate::guest_runtime::Instance;")
    old=source.index("                    // SAFETY: the operator opts")
    end=source.index("                    let cleanup = instance.clone();",old)
    source=source[:old]+"""                    let instance = Arc::new(Instance::load(&id, file, digest, config.clone())?);
""" + source[end:]
    source=source.replace('        report["native"] = json!({','''        report["test_guest_count"] = json!(crate::guest_runtime::LIVE.load(std::sync::atomic::Ordering::SeqCst));
        report["native"] = json!({''')
    exe=TARGET/"release"/"deps"
    for kind in ("interpreter","aot","jit"):
        suffix="cwasm" if kind=="aot" else "wasm"
        (TEMP/"native.rs").write_text(source.replace("{id}.so","{id}."+suffix))
        libs=cargo(HERE/"engines/Cargo.toml","--bin","aios-hotplug-engines","--features",kind)
        out=BIN/("agent-"+kind)
        subprocess.run(["rustc","--edition=2024","-O","-Cstrip=symbols","--crate-name","aios_guest_cli",
                        "--cfg",'feature="provider-http"',"--cfg",'feature="native-plugins"',
                        "--cfg","hp_"+kind,"-L","dependency="+str(exe),
                        *args_for(deps,["aios_agent","aios_kernel","aios_native","serde","serde_json","ring"]),
                        *args_for(libs,["wasmi" if kind=="interpreter" else "wasmtime"]),
                        TEMP/"main.rs","-o",out],check=True,
                       env=dict(os.environ,HP_V1=records["v1."+suffix]["sha256"],
                                 HP_V2=records["v2."+suffix]["sha256"],
                                 HP_DIGESTS=str(WORK/"engines/pinned.txt")))
        note(out)


if __name__=="__main__":
    TEMP.mkdir(mode=0o700,exist_ok=True)
    assert Path(os.environ["CARGO_TARGET_DIR"]).resolve()==TARGET
    os.environ["HP_DIGESTS"]=str(WORK/"engines/pinned.txt")
    build_guests()
    build_hosts()
    (WORK/"guest-artifacts.json").write_text(json.dumps(records,indent=2)+"\n")
