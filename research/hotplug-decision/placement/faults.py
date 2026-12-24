"""Faults confined to our temporary test CLIs. No product binaries are edited."""
from pathlib import Path
import json
import os
import shutil
import subprocess
import tempfile

from paired import HERE, model, blocked
from restart import (call, echo, follow, instance, request, write)

ROOT = HERE.parents[2]
WORK = Path(os.environ["PL_WORK"])
assert WORK.resolve() == ROOT/"target/hotplug-placement"


def build(folder):
    src = (ROOT/"agent/examples/native_tool.rs").read_text()
    label = '            "describe" =>'
    assert src.count(label) == 1
    candidate = src.replace(label, '''
            "describe" if std::path::Path::new(".placement-fixture").is_file() => {
                // Reached only during the temporary Agent's private candidate check.
                std::fs::write(".probe-ran", "yes").unwrap();
                if std::path::Path::new(".simulate-exit").is_file() {
                    std::process::exit(86);
                }
                return Err("deliberate candidate refusal".into());
            }
''' + label)
    (folder/"counter.rs").write_text(candidate)
    original = "../../../agent/examples/native_tool.rs"
    cargo = (HERE/"Cargo.toml").read_text().replace(original,"counter.rs")
    cargo = cargo.replace("../../../native/sdk",str(ROOT/"native/sdk"))
    (folder/"Cargo.toml").write_text(cargo)
    shutil.copyfile(HERE/"Cargo.lock", folder/"Cargo.lock")
    worker = (HERE/"worker.rs").read_text().replace(original,"counter.rs")
    # Map the intentionally returned error into the host worker protocol.
    hook = '    assert!(\n        len >= 0'
    assert worker.count(hook)==1
    worker = worker.replace(hook,'''    if len < 0 && method == "describe" {
        let why=std::str::from_utf8(&output[..(-len-1) as usize]).unwrap();
        return json!({"test_error":why});
    }
'''+hook)
    head = worker.index('        println!')
    tail = worker.index('        io::stdout()',head)
    worker = worker[:head]+'''        let response = if let Some(msg) = result.get("test_error") {
            json!({"v":1,"id":request["id"],"error":msg})
        } else {
            json!({"v":1,"id":request["id"],"value":result})
        };
        println!("{response}");
''' + worker[tail:]
    (folder/"worker.rs").write_text(worker)
    subprocess.run(["cargo", "build", "--release","--offline","--locked"],cwd=folder,check=True,
                   env={**os.environ, "AIOS_TOOL_VERSION":"broken"})
    for name in ("hp-counter-worker","libhp_counter.so"):
        shutil.copyfile(WORK/"build/release"/name,folder/name)


def trial(server, folder, mode, fault):
    with instance(server, mode) as h:
        if mode=="worker":
            h.new["hooks"]=["counter"]
            h.config["workers"][0]["capabilities"]=["tool","guard_tool"]
            write(h.profile,h.config)
        _, view = h.start()
        proc = h.p
        echo(proc, "native", "v1", key="old")
        (h.root/".placement-fixture").touch()
        if fault=="exit":
            (h.root/".simulate-exit").touch()
        source, dest = (("libhp_counter.so","counter.so") if mode=="native"
                        else ("hp-counter-worker","counter"))
        stage = h.root/"next"
        shutil.copyfile(folder/source,stage)
        stage.chmod(0o500)
        stage.replace(h.root/dest)
        if mode=="native" and fault=="exit":
            proc.stdin.write(json.dumps({"operation":"reload_code",
                                      "expected_revision":view["revision"]})+"\n")
            proc.stdin.flush()
            assert proc.wait(timeout=8)==86
            assert (h.root/".probe-ran").read_text()=="yes"
            return {"host_alive":False,"host_exit_code":86,"candidate_probe_ran":True}
        error=request(proc,"reload_code",expected_revision=view["revision"],error=True)
        assert (h.root/".probe-ran").read_text()=="yes"
        assert error and proc.poll() is None
        if fault=="return_error":
            assert "deliberate candidate refusal" in error,error
        assert request(proc,"inspect")==view
        blocked(proc, "still-guarded")
        out=json.loads(follow(proc,call(proc,"second","live echo")))
        assert out == {"failed":False,"data":{"version":"v1","calls":2}},out
        h.publish("v2")
        h.live(view)
        echo(proc,"native","v2",key="after-repair")
        return {"candidate_probe_ran":True,"host_alive":True,"guard_retained":True,
                "continued_count":2,"repair_accepted":True}


def main():
    if not __debug__:
        raise RuntimeError("Enable assertions")
    outcome={}
    with tempfile.TemporaryDirectory(dir=WORK/"tmp",prefix="controlled-failure-") as tmp:
        folder=Path(tmp)
        build(folder)
        with model() as server:
            for fault in ("return_error","exit"):
                for mode in ("native","worker"):
                    rows=[trial(server,folder,mode,fault) for _ in range(5)]
                    assert rows==[rows[0]]*len(rows)
                    outcome[mode+"/"+fault]={**rows[0],"trials":len(rows)}
    (WORK/"faults.json").write_text(json.dumps(outcome,indent=2)+"\n")
    print(outcome)


if __name__=="__main__":
    main()
