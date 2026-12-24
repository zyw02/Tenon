"""Marginal cost after all dependencies are built. No incremental compilation.
Outputs are private scratch artifacts and are never loaded into the product.
"""
from hashlib import sha256
import json
import os
from pathlib import Path
import random
import subprocess
import tempfile
from time import monotonic_ns

from build_guest import ROOT, HERE, WORK, TARGET, TEMP, args_for, cargo
from restart import describe


def run(folder, args, out):
    stats = folder/"resources"
    start = monotonic_ns()
    subprocess.run(["/usr/bin/time", "-o", stats, "-f", "%M", *args], cwd=folder, check=True)
    return {"ms":round((monotonic_ns()-start)/1e6, 4), "peak_rss_kib":int(stats.read_text()),
            "bytes":out.stat().st_size, "digest":sha256(out.read_bytes()).hexdigest()}


def main():
    manifest = ROOT/"agent/Cargo.toml"
    host = cargo(manifest,"--bin","aios-agent","--features","provider-http")
    so = cargo(manifest,"--example","native_tool","--features","provider-http,native-plugins")
    guest = cargo(HERE/"engines/Cargo.toml","-p","hp-payload","--lib","--target","wasm32-unknown-unknown")
    target = "wasm32-unknown-unknown"
    release = TARGET/"release"
    deps = ["-L","dependency="+str(release/"deps")]
    common = ["rustc","-O","--edition=2024","-Cstrip=symbols"]
    macro = "plugin_native_abi::export!(Counter);"
    tool = (ROOT/"agent/examples/native_tool.rs").read_text()
    embed = (HERE/"embedded.rs").read_text()
    anchor = "        let mut code = CodeUpdates::new(config.code_update)?;"
    src = (ROOT/"agent/examples/cli/agent.rs").read_text()
    assert src.count(anchor)==1 and tool.count(macro)==1
    src = "mod embedded;\n"+src.replace(anchor, '''        embedded::register(&mut builder)?;
        bindings.insert("counter".into(), Binding {component:"counter",address:"counter"});
''' + anchor)
    rng = random.Random(12064)
    rows = {k:[] for k in ["static","native","wasm","precompile"]}
    order = ["static","native","wasm"]
    with tempfile.TemporaryDirectory(prefix="cost-",dir=WORK/"tmp") as tmp:
        d = Path(tmp)
        (d/"main.rs").write_text(src)
        for i in range(8):
            version = f'r{i}'
            plugin = tool.replace('option_env!("AIOS_TOOL_VERSION").unwrap_or("local")',f'"{version}"')
            assert plugin != tool and '"v2"' in embed
            (d/"native_tool.rs").write_text(plugin)
            (d/"guest.rs").write_text(plugin.replace(macro,(HERE/"guest_entry.rs").read_text()))
            (d/"embedded.rs").write_text(embed.replace('"v2"',f'"{version}"'))
            commands = {
                "static":[*common,"--cfg",'feature="provider-http"',*deps,
                    *args_for(host,["aios_agent","aios_kernel","serde","serde_json","ring"]),
                    "main.rs","-o","agent"],
                "native":[*common,"--crate-type","cdylib",*deps,*args_for(so,["plugin_native_abi","serde_json"]),
                    "native_tool.rs","-o","tool.so"],
                "wasm":[*common,"--target",target,"--crate-type","cdylib",
                    "-L","dependency="+str(TARGET/target/"release/deps"),
                    "--extern","plugin_native_abi="+str(TEMP/"libsdk.rlib"),
                    *args_for(guest,["serde_json"]),"guest.rs","-o","tool.wasm"]}
            rng.shuffle(order)
            for key in order:
                args = commands[key]
                item = run(d,args,d/args[-1])
                if i:
                    rows[key].append(item)
                if key=="wasm":
                    aot = run(d,[release/"pack","tool.wasm"],d/"tool.cwasm")
                    if i:
                        rows["precompile"].append(aot)
            print("round",i,flush=True)
    for records in rows.values():
        assert len(set(r["digest"] for r in records))==7
    summary = {k:{metric:describe([r[metric] for r in rs]) for metric in ("ms","peak_rss_kib","bytes")}
               for k,rs in rows.items()}
    (WORK/"source-build.json").write_text(json.dumps(dict(rows=rows,summary=summary),indent=2)+"\n")
    print(summary,flush=True)


if __name__ == "__main__":
    main()
