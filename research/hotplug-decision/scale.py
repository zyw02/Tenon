"""Measure PSS after actually calling each instance. Never run untrusted code."""
from pathlib import Path
from time import monotonic, sleep
import json
import os
import random
import shutil
from statistics import median
import subprocess
import tempfile

from build_guest import WORK, HERE, TARGET, args_for, cargo
from engines import process_stats, ask, receive

ENGINES = WORK / "engines"
# Each process is new. Only a shared Wasmtime Module deliberately stays cached
# when its Stores are released. Each backend still uses its own linear memory.
CASES = {"native": "plain", "worker": "plain", "interpreter": "fuel",
         "aot": "fuel", "cached": "fuel", "compact": "tight", "limited": "plain"}


def build(base, driver="scale.rs", cases=CASES):
    src = HERE / "engines/src"
    for file in src.glob("*.rs"):
        shutil.copyfile(file, base / file.name)
    header = (src/"main.rs").read_text().split("fn main() {")[0]
    main = base / "main.rs"
    main.write_text(header + (HERE/driver).read_text())
    for case in cases:
        if case == "limited":
            continue
        mode = "aot" if case in ("cached", "compact") else case
        libs = cargo(HERE/"engines/Cargo.toml", "--bin", "aios-hotplug-engines", "--features", mode)
        extern = {"aot":["wasmtime"], "interpreter":["wasmi"], "native":["aios_native"],
                  "worker": []}[mode]
        if case in ("cached", "compact"):
            text = (src/"wasmtime.rs").read_text()
            start = text.index("        let engine = Engine::new", text.index("pub fn start"))
            end = text.index("        let limits =", start)
            text = text[:start] + """
        static CACHE: std::sync::OnceLock<(Engine,Module)> = std::sync::OnceLock::new();
        let (engine,module) = CACHE.get_or_init(|| {
            let engine = Engine::new(&timecfg::config(policy)).unwrap();
            let bytes = check_file(&format!("module-{policy}.cwasm"));
            // SAFETY: pinned output of the same trusted local precompiler.
            let module = unsafe { Module::deserialize(&engine,bytes) }.unwrap();
            (engine,module)
        }).clone();
""" + text[end:]
            (base/"wasmtime.rs").write_text(text)
        subprocess.run(["rustc","--edition=2024","-O","-Cstrip=symbols","-Aunused",
                        "--cfg", f'feature="{mode}"', "-L", "dependency="+str(TARGET/"release/deps"),
                        *args_for(libs,["ring","serde_json",*extern]), main, "-o",base/case], check=True)


def measure(base, name):
    kind = "native" if name=="limited" else name
    env=dict(os.environ)
    for key in ("GLIBC_TUNABLES","MALLOC_ARENA_MAX"):
        env.pop(key,None)
    if name=="limited":
        env["GLIBC_TUNABLES"]="glibc.malloc.arena_max=2"
    with subprocess.Popen([base/kind, CASES[name]], cwd=ENGINES, text=True,env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as p:
        assert receive(p) == "ready"
        stats = {"idle":process_stats(p)}
        from restart import mapped, open_images
        count = 10 if kind == "native" else 1
        for pos,n in enumerate([1,4,8,16,0]+[16,0]*(count-1)):
            assert ask(p,str(n)) == str(n)
            value = process_stats(p)
            assert value["children"] == (n if name=="worker" else 0)
            if kind=="native":
                # A supervisor can briefly finish after the close reply.
                end = monotonic()+2
                while not n and value["threads"]>1 and monotonic()<end:
                    sleep(.001)
                    value = process_stats(p)
                assert value["threads"] == 1+n, (name,n,value)
                assert len(mapped(p)) == n and open_images(p) == mapped(p)
            if pos<5:
                stats[str(n)] = value
            elif n==0:
                stats[f"empty-{pos//2-1}"] = value
        if kind=="native":
            assert ask(p,"trim")=="trimmed"
            stats["after_trim"] = process_stats(p)
        p.stdin.close()
        assert p.wait(timeout=5)==0
    return stats


def summarize(rows):
    return {k:{state:{field:median(r[state][field] for r in data)
                      for field in data[0][state]} for state in data[0]} for k,data in rows.items()}


def main():
    os.environ["HP_DIGESTS"] = str(ENGINES/"pinned.txt")
    assert (ENGINES/"in-6").stat().st_size==42771
    cases=list(CASES)
    data={k:[] for k in cases}
    rng=random.Random(43104)
    with tempfile.TemporaryDirectory(dir=WORK/"tmp",prefix="scale-") as folder:
        base=Path(folder)
        build(base)
        for rep in range(10):
            rng.shuffle(cases)
            for name in cases:
                row=measure(base,name)
                if rep:
                    data[name].append(row)
    report={"data":data,"summary":summarize(data)}
    (WORK/"scale.json").write_text(json.dumps(report, separators=(",",":"))+"\n")
    for name,rows in report["summary"].items():
        print(name,{k:(f["pss"],f["threads"],f["children"],f["virtual"]) for k,f in rows.items()})


if __name__=="__main__":
    main()
