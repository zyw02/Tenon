"""Verify saved test evidence. Uses the standard library and no network access."""
from collections import Counter
from pathlib import Path
import json

ROOT = Path(__file__).resolve().parent / "results"


def read(name):
    return json.loads((ROOT / (name + ".json")).read_text())


def dsh():
    configs = read("dsh-profiles")
    assert set(configs) == {"web","headless","acp","sdk","sdk-minimal"}
    assert {k:len(d["rootEntries"]) for k,d in configs.items()} == {
        "web":202, "sdk":115, "headless":101, "acp":101, "sdk-minimal":37}
    for key, data in configs.items():
        shared = {"session", "agent", "system-prompt", "tools", "tool-executor-native", "llm", "agent-loop"}
        assert shared.issubset(data["rootEntries"])
        assert data["bundles"][0] == ("@deepseek-ai/dsh-sdk-minimal" if key=="sdk-minimal" else "@deepseek-ai/dsh-base")
        if key != "web":
            assert not data["presets"]
    web = configs["web"]
    assert web["bundles"][1]=="@deepseek-ai/dsh-web-app"
    assert {key:len(val) for key,val in web["presets"].items()} == {
        "standard":23, "ptc":24, "minimal":4, "cordis":23}
    assert {"tool-bash","tool-fs","skill-filesystem"} <= set(web["disabledExplicitly"])
    assert {"tool-bash","tool-fs","skill-filesystem"} <= set(web["presets"]["standard"])
    print("DSH: 5 resolved profiles and 4 web presets. Counts include conditional declarations.")


def vscode(suffix):
    for name, affinity in [("vscode-default",0),("vscode-affinity",100)]:
        name += suffix
        d = read(name)
        assert d["version"]=="1.150.0" and d["initial"]==0 and d["afterFirst"]==1
        assert len(d["replies"])==d["activated"]==d["found"]==1000
        assert len(d["hosts"]) == 1 + bool(affinity)
        assert set(d["hosts"]) == {x["pid"] for x in d["replies"]}
        for i,row in enumerate(d["replies"]):
            assert row["id"]==f"aioslab.example-{i:03}"
            assert (row["pid"]!=d["driver"]) == (i<affinity)
        print(name, "extensions per host", sorted(Counter(r["pid"] for r in d["replies"]).values()))


def codex(name):
    d = read(name)
    assert d["version"] == "codex-cli 0.177.3"
    assert set(d["enabled"]) == {f"sample-{n:03}@local-check" for n in range(100)}
    assert len(set(d["skills"])) == len(set(d["enabled"])) == 100
    assert not d["initial"] and not d["afterSkills"] and not d["skillsThread"]
    assert len(d["servers"])==2
    assert {s["plugin"] for s in d["servers"]} == {"twoservers@local-check"}
    assert all(len(s["tools"])==16 for s in d["servers"])
    assert len({r["pid"] for r in d["calls"]}) == 2
    assert len({r["pid"] for r in d["earlierThread"]}) == 2
    assert {r["pid"] for r in d["calls"]}.isdisjoint(r["pid"] for r in d["earlierThread"])
    sessions = d["fresh"]["threads"]
    assert len(sessions)==3
    owners = set()
    counts = []
    for session in sessions:
        assert len(session["calls"])==32
        for letter in ("a","b"):
            results=[r for r in session["calls"] if r["index"]==letter]
            assert {r["name"] for r in results}=={f"fixture_{letter}_{i}" for i in range(1,17)}
            pid, = {r["pid"] for r in results}
            assert pid not in owners
            owners.add(pid)
            assert all([letter,pid,"tools/call",r["name"]] in d["serviceLog"] for r in results)
        live = {r[0] for r in session["atRest"] if r[2]=="mcp" and r[3]!="Z"}
        assert live==owners
        counts.append(len(live))
    assert counts==[2,4,6]
    print(name, "100 skill plugins and one two-server plugin, active stdio PIDs by thread count", counts)


def ui(name):
    r=read(name)
    assert r["first"] == [f"{x}:1" for x in range(1,33)]
    assert r["atCapacity"]=="closed" and r["new"]=="34:1"
    assert r["afterReplacement"] == [f"{x}:2" for x in range(1,33) if x!=7]
    print(name, "32 instances, 1 replaced, 31 preserved")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions required")
    dsh()
    vscode('')
    vscode('-2')
    for i in (1,2):
        codex("codex-"+str(i))
        ui("codex-ui-"+str(i))
