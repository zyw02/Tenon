"""Build an independent consumer, rename the implementation, and run again.

The kernel is renamed only in a disposable directory. Plugin code and its
Cargo dependency stay unchanged. The image test moves both runtime and driver.
"""
import hashlib
import json
import os
import re
import tomllib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(HERE.parent))
import lab


def public_names():
    manifests = {
        "sdk/Cargo.toml": "plugin-sdk",
        "sdk/macros/Cargo.toml": "plugin-macros",
        "native/dylib/sdk/Cargo.toml": "plugin-abi",
        "sdk/interop/contracts/Cargo.toml": "plugin-contracts",
        "host/Cargo.toml": "plugin-host",
    }
    for relative, name in manifests.items():
        file = ROOT / relative
        assert tomllib.loads(file.read_text())["package"]["name"] == name, relative

    # Check Cargo targets and actual normal dependencies, not a filename count.
    raw = subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--no-deps", "--offline",
        "--locked", "--manifest-path", ROOT / "host/Cargo.toml",
    ], text=True)
    package, = [p for p in json.loads(raw)["packages"]
                if Path(p["manifest_path"]) == ROOT / "host/Cargo.toml"]
    assert any("lib" in t["kind"] for t in package["targets"]), package["targets"]
    binaries = [(t["name"], Path(t["src_path"])) for t in package["targets"] if "bin" in t["kind"]]
    assert binaries == [("plugin-host", ROOT / "host/src/main.rs")], binaries
    tree = subprocess.check_output([
        "cargo", "tree", "--offline", "--locked", "--edges", "normal",
        "--prefix", "none", "-p", "plugin-host", "--manifest-path", ROOT / "host/Cargo.toml",
    ], text=True)
    linked = {row.split()[0] for row in tree.splitlines() if row.strip()}
    kernel = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["name"]
    assert {"plugin-sdk", kernel, "plugin-dylib-host"} <= linked, linked
    assert not ({"aios-agent", "plugin-contracts", "greeting-plugin"} & linked), linked
    for manifest in ("host/Cargo.toml", "native/dylib/Cargo.toml"):
        graph = subprocess.check_output([
            "cargo", "tree", "--offline", "--locked", "--all-features",
            "--edges", "normal,build,dev", "--prefix", "none", "--manifest-path", ROOT / manifest,
        ], text=True)
        assert not any(line.split()[0] == "aios-agent" for line in graph.splitlines() if line.strip()), manifest
    print("One plugin-host binary. Host and loader are independent of the Agent even with all features.")

    # Keep the dependency graph and author examples independent of the
    # product. The examples can reference each other only through contracts.
    authors = [ROOT / "examples/greeting-plugin", ROOT / "sdk/consumer",
               HERE.parent / "basic", HERE.parent / "contracts",
               *sorted(HERE.parent.glob("unit-*"))]
    for folder in authors:
        dependencies = tomllib.loads((folder / "Cargo.toml").read_text())["dependencies"]
        assert "plugin-sdk" in dependencies, folder
        assert not (dependencies.keys() - {"plugin-sdk", "plugin-contracts", "tokio"}), folder
        assert (folder / dependencies["plugin-sdk"]["path"]).resolve() == ROOT / "sdk", folder
    for folder in [*authors, HERE.parent / "tutorial"]:
        for file in [*folder.glob("*.rs"), *folder.glob("src/**/*.rs")]:
            assert not re.search(r"\b(?:aios_\w+|plugin_abi|plugin_macros|plugin_dylib_host|kernel)::",
                                 file.read_text()), file
    print("One Rust author crate for all examples: plugin-sdk")



def copy_sources(folder):
    for path in ("Cargo.toml", "src", "sdk/Cargo.toml", "sdk/src",
                 "sdk/macros", "sdk/examples"):
        source, destination = ROOT / path, folder / path
        destination.parent.mkdir(parents=True, exist_ok=True)
        if source.is_dir():
            shutil.copytree(source, destination, ignore=shutil.ignore_patterns("target", ".*"))
        else:
            shutil.copyfile(source, destination)


def substitute(path, before, after):
    text = path.read_text()
    assert text.count(before) == 1, (path, before)
    path.write_text(text.replace(before, after))


def fingerprint(path):
    return {file.name: hashlib.sha256(file.read_bytes()).hexdigest()
            for file in path.rglob("*") if file.name == "Cargo.toml" or file.suffix == ".rs"}


def resident(folder):
    # The whole application only has a direct dependency on the public SDK.
    # A macro accidentally expanding to an internal crate path fails here.
    product = folder / "runtime"
    team = folder / "team"
    copy_sources(product)
    (team / "src").mkdir(parents=True)
    (team / "Cargo.toml").write_text('''[package]
name = "independent-plugin"
edition = "2024"
version = "0.1.0"
[workspace]
[dependencies]
plugin-sdk = { path = "../runtime/sdk", features = ["wire"] }
tokio = { version = "1", features = ["rt", "macros"] }
''')
    (team / "src" / "main.rs").write_text('''use plugin_sdk::{host, prelude::*};
#[plugin_sdk::service(key="probe",version="1.0",wire)]
pub trait Probe { async fn read(&self) -> Result<u32>; }
struct Live;
impl Probe for Live { async fn read(&self) -> Result<u32> { Ok(17) } }
#[event(topic="probe/loaded",version="1.0",dispatch="emit",payload=u32,wire)]
pub struct Loaded;
#[plugin(name="probe",provide(ProbeService),observes(Loaded))]
pub async fn apply(ctx:&mut Ctx<'_,Setup>)->StartResult{
    std::future::ready(()).await;
    ctx.on::<Loaded>(|_|Ok(()))?;
    ctx.provide::<ProbeService>(Live)
}
#[tokio::main(flavor="current_thread")]
async fn main()->Result<()>{
    let mut builder=host::builder();
    register(&mut builder)?;
    let k=builder.build();
    k.set_target_async("product",host::Target::from_ids(&["probe"])).await?;
    let service=k.service::<ProbeService>("product").unwrap();
    assert_eq!(ProbeService::bind(&service).read().await?,17);
    k.set_target_async("product",host::Target::default()).await?;
    Ok(())
}
''')
    before = fingerprint(team)
    for rename in (False, True):
        if rename:
            substitute(product / "Cargo.toml", 'name = "aios-kernel"', 'name = "test-runtime"')
            substitute(product / "sdk/Cargo.toml", 'package = "aios-kernel"',
                       'package = "test-runtime"')
        subprocess.run(["cargo", "run", "--offline", "--quiet"], cwd=team, check=True, timeout=300)
        assert fingerprint(team) == before
        print(f"resident consumer started and called probe, renamed={rename}, unchanged files={len(before)}")


def image(folder):
    # Move both launcher and SDK. A separate consumer only sees plugin_sdk.
    runtime = folder / "another-project-name"
    shutil.copytree(lab.HOME, runtime)
    launcher = folder / "build.py"
    shutil.copy(lab.HERE / "lab.py", launcher)
    # Independently compiled imports must not rely on Cargo's workspace.
    source = folder / "probe.rs"
    text = '''use plugin_sdk::prelude::*;
#[service(key="probe",version="1.0",wire)]
pub trait Probe { async fn read(&self) -> Result<u32>; }
struct Live;
impl Probe for Live { async fn read(&self) -> Result<u32> { Ok(17) } }
#[event(topic="probe/loaded",version="1.0",dispatch="emit",payload=u32,wire)]
pub struct Loaded;
#[plugin(name="probe",provide(ProbeService),observes(Loaded))]
pub async fn apply(ctx:&mut Ctx<'_,Setup>)->StartResult {
    std::future::ready(()).await;
    ctx.on::<Loaded>(|_| Ok(()))?;
    ctx.provide::<ProbeService>(Live)
}
'''
    images = folder / "outputs"
    env = dict(os.environ, PLUGIN_SDK_HOME=str(runtime))
    def run(*args):
        proc = subprocess.run([sys.executable, launcher, *args], cwd=folder, env=env,
                              timeout=90, capture_output=True, text=True)
        assert proc.returncode == 0, (args, proc.stderr)
        return proc
    # Test both normal import styles, not aliases for backend crates.
    forms = (text, text.replace("use plugin_sdk::prelude::*;",
             "use plugin_sdk::{plugin, service, event, Setup, Ctx, Result, StartResult};"))
    docs = []
    lab.write_profile(runtime / "plugins", [{"id": "probe", "name": "probe", "disabled": True}], "probe")
    for body in forms:
        source.write_text(body)
        run("build","probe","--src",source,"--dist",images)
        doc = lab.read(images / "probe/plugin.json")
        sha = hashlib.sha256((images / "probe/probe.so").read_bytes()).hexdigest()
        assert doc["dylib"].pop("sha256") == sha
        docs.append(doc)
        run("--profile","probe","approve","probe","--dist",images,"--sha256",sha,"--shared")
        result = subprocess.run([sys.executable,launcher,"--profile","probe","console"],cwd=folder,
             input="load probe\ncall probe read null\nremove probe\nstop\n",text=True,env=env,
             check=True,timeout=30,capture_output=True)
        messages=[json.loads(r) for r in result.stdout.splitlines()]
        assert messages[2]["result"]==17 and not messages[-1]["mapped"],messages
    assert docs[0]==docs[1],docs
    print("renamed runtime: prelude and selective imports produce identical manifests, calls, and clean unloads")


if __name__ == "__main__":
    public_names()
    with tempfile.TemporaryDirectory() as root:
        if "--image" not in sys.argv:
            resident(Path(root))
        if "--resident" not in sys.argv:
            image(Path(root))
