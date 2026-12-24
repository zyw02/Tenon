"""Build unchanged CLI, a linked replacement, and a controlled shutdown-only variant."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import time

repo = Path(__file__).resolve().parents[2]
out = Path(os.environ["HP_BINDIR"])
work = Path(os.environ["HP_WORK"])
assert out.resolve() == repo / "target/hotplug-evidence/bin"
scratch = work / "cli-ab"
target = Path(os.environ["CARGO_TARGET_DIR"]) / "release"
agent = repo / "agent"
src = (agent / "examples/cli/agent.rs").read_text()
records = {}


def run(directory, options, version="v1", native=True):
    features = "provider-http,native-plugins" if native else "provider-http"
    env = dict(os.environ, AIOS_TOOL_VERSION=version)
    start = time.monotonic_ns()
    subprocess.run(["cargo", "build", "--release", "--locked", "--offline",
                    "--manifest-path", str(directory / "Cargo.toml"),
                    "--features", features, *options], check=True, env=env)
    return round((time.monotonic_ns() - start)/1e6, 2)


def archive(source, name, elapsed):
    tmp = out / f"{name}.pending"
    shutil.copyfile(source, tmp)
    tmp.chmod(0o500)
    tmp.replace(out / name)
    records[name] = dict(bytes=source.stat().st_size, build_batch_ms=elapsed,
                         sha256=hashlib.sha256(source.read_bytes()).hexdigest())


def build_variant(name, *, fast, extended=False, embedded=False, native=True):
    # No change to the repository CLI, cleanup actions, or the 50ms steady-state timer.
    main = src
    if fast:
        marker = "                    let report = kernel.collect_retired(Duration::ZERO);"
        assert main.count(marker) == 1
        main = main.replace(marker, marker + """
                    let closed = kernel.registry(&scope).is_none();""")
        marker = """                }
            })?;
        agent.reaper = Some(reaper);"""
        assert main.count(marker) == 1
        main = main.replace(marker, """                    if closed { break; }
""" + marker)
    if extended:
        marker = '"characters":text.chars().count()'
        assert main.count(marker) == 1
        main = main.replace(marker, marker + ',"utf8_bytes":text.len()')
    if embedded:
        shutil.copyfile(Path(__file__).with_name("embedded.rs"), scratch / "src/embedded.rs")
        marker = "        let mut code = CodeUpdates::new(config.code_update)?;"
        assert main.count(marker) == 1
        main = 'mod embedded;\n' + main.replace(marker, '''        embedded::register(&mut builder)?;
        bindings.insert("counter".into(), Binding {component:"counter",address:"counter"});
''' + marker)
    (scratch / "src/main.rs").write_text(main)
    elapsed = run(scratch, ["--bin", "aios-agent"], native=native)
    archive(target / "aios-agent", name, elapsed)


def main():
    out.mkdir(exist_ok=True, parents=True)
    (scratch / "src").mkdir(exist_ok=True, parents=True)
    text = (agent/"Cargo.toml").read_text().split("[[example]]")[0]
    for old, new in [("..",repo),("../native",repo/"native"),("../native/sdk",repo/"native/sdk")]:
        text = text.replace(f'path = "{old}"',f'path = "{new}"')
    text += f'\n[lib]\npath = "{agent}/src/lib.rs"\n\n[workspace]\n'
    text += "\n[lints.rust]" + (agent/"Cargo.toml").read_text().split("[lints.rust]")[1]
    (scratch / "Cargo.toml").write_text(text)
    shutil.copyfile(agent / "Cargo.lock", scratch / "Cargo.lock")
    shutil.copyfile(agent / "examples/cli/native.rs", scratch / "src/native.rs")
    for v in ("v1","v2"):
        elapsed = run(agent, ["--example","native_tool","--example","reloadable_tool"],v)
        archive(target / "examples/libnative_tool.so",v+".so",elapsed)
        archive(target / "examples/reloadable_tool",v+"-worker",elapsed)
    for name, native in [("agent",True), ("plain",False)]:
        elapsed = run(agent, ["--bin","aios-agent"],native=native)
        archive(target / "aios-agent",name,elapsed)
    build_variant("plain-v2", fast=False, extended=True, native=False)
    build_variant("plain-fast-v2", fast=True, extended=True, native=False)
    build_variant("plain-fast", fast=True, native=False)
    build_variant("plain-add", fast=False, embedded=True, native=False)
    build_variant("plain-fast-add", fast=True, embedded=True, native=False)
    build_variant("agent-fast", fast=True)
    assert records["v1.so"]["sha256"] != records["v2.so"]["sha256"]
    (work/"artifacts.json").write_text(json.dumps(records, indent=2)+"\n")


if __name__ == "__main__":
    main()
