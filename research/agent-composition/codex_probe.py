"""Use a private CODEX_HOME, temporary marketplace, no authentication and no inference."""
import json
import os
from pathlib import Path
import select
import subprocess as sp
import sys
import time

BASE = Path(sys.argv[1]).resolve()
BASE.mkdir(parents=True)
HOME = BASE / "home"
CODEX = HOME / ".codex"
CODEX.mkdir(parents=True)
os.environ.update(HOME=str(HOME),CODEX_HOME=str(CODEX),RUST_LOG="warn")
MARKET = BASE / "stock"
INDEX = MARKET / ".agents/plugins/marketplace.json"
WORK = BASE / "workspace"
WORK.mkdir()
COUNT = int(sys.argv[2])
names = [f"sample-{n:03}" for n in range(COUNT)] + ["twoservers"]
journal = BASE/"mcp.jsonl"


def dump(path, obj):
    path.parent.mkdir(parents=True,exist_ok=True)
    path.write_text(json.dumps(obj,indent=2)+"\n")


def fixtures():
    plugins = []
    for name in names:
        pkg = MARKET / "plugins" / name
        plugins.append({"name":name,"source":{"source":"local","path":"./plugins/"+name}})
        dump(pkg/".codex-plugin/plugin.json",{"name":name,"version":"1.0.0",
             "description":"Local integration fixture "+name})
        if name == "twoservers":
            dump(pkg / ".mcp.json", {"mcpServers":{
                "sample"+i: {"command":sys.executable,
                            "args":[str(Path(__file__).with_name("codex_mcp.py").resolve()), i, str(journal)]}
                for i in ["a","b"]}})
        else:
            s = pkg / "skills" / name
            s.mkdir(parents=True)
            (s/"SKILL.md").write_text("---\nname: "+name+"\ndescription: Inspect the local test label "+name+
                                      ".\n---\n\nReturn the test label "+name+".\n")
    dump(INDEX,{"name":"local-check","plugins":plugins})
    log = sp.run(["codex","plugin","marketplace","add",str(MARKET),"--json"],cwd=WORK,capture_output=True)
    (BASE/"add.log").write_bytes(log.stdout+log.stderr)
    print("local index",log.returncode,log.stdout[:220],log.stderr[:280],flush=True)
    log.check_returncode()


def processes(child):
    # Enumerate only the process tree of the isolated app server.
    todo = [child.pid]
    known = set(todo)
    rows = []
    while todo:
        pid = todo.pop()
        for path in Path(f"/proc/{pid}/task/").glob("*/children"):
            try:
                current = path.read_text().split()
            except FileNotFoundError:
                continue
            for raw in current:
                sub = int(raw)
                if sub in known:
                    continue
                known.add(sub)
                try:
                    cmd = Path(f"/proc/{sub}/cmdline").read_bytes().split(b"\0")
                    procname = Path(f"/proc/{sub}/comm").read_text().strip()
                    state = Path(f"/proc/{sub}/stat").read_text().rsplit(")",1)[1].strip()[0]
                except FileNotFoundError:
                    continue
                rows.append([sub, procname, "mcp" if any(
                    b"codex_mcp.py" in a for a in cmd) else "other",state,pid])
                todo.append(sub)
    return sorted(rows)


class App:
    def __init__(self):
        self.seq = 0
        self.proc = sp.Popen(["codex","app-server","--stdio"],cwd=WORK,stdin=sp.PIPE,stdout=sp.PIPE,
                             stderr=open(BASE/"stderr.log","ab"),bufsize=0)
        self.buf = b""

    def send(self,data):
        self.proc.stdin.write((json.dumps(data)+"\n").encode())

    def get(self,method,params):
        self.seq += 1
        self.send({"method":method,"params":params,"id":self.seq,"jsonrpc":"2.0"})
        end=time.monotonic()+32
        while True:
            while b"\n" not in self.buf:
                left=end-time.monotonic()
                if left<=0 or not select.select([self.proc.stdout],[],[],left)[0]:
                    raise TimeoutError(method)
                raw=os.read(self.proc.stdout.fileno(),65536)
                if not raw:
                    raise RuntimeError(("exit", self.proc.poll(),method))
                self.buf+=raw
            line,self.buf=self.buf.split(b"\n",1)
            msg=json.loads(line)
            if "method" in msg:
                if "id" in msg:
                    self.send({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"not enabled"}})
                continue
            assert msg["id"] == self.seq
            if "error" in msg:
                raise RuntimeError((method,msg["error"]))
            return msg["result"]

    def close(self):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=4)
        except sp.TimeoutExpired:
            self.proc.terminate()
            self.proc.wait(timeout=4)


def run():
    fixtures()
    report = {"version":sp.check_output(["codex","--version"],text=True).strip()}
    app=App()
    try:
        print("initialize",app.get("initialize",{"clientInfo":{"name":"aios_placement_test","version":"1"},
              "capabilities":{"experimentalApi":True}}).get("userAgent"),flush=True)
        app.send({"jsonrpc":"2.0","method":"initialized","params":{}})
        time.sleep(.4)
        report["initial"]=processes(app.proc)
        for i,name in enumerate(names[:-1]):
            app.get("plugin/install",{"marketplacePath":str(INDEX),"pluginName":name})
            if not i or (i+1)%8 == 0:
                print("installed",i+1,flush=True)
        listing=app.get("plugin/installed",{"cwds":[str(WORK)]})
        dump(BASE/"installed.json",listing)
        skills=app.get("skills/list",{"cwds":[str(WORK)],"forceReload":True})
        dump(BASE/"skills.json",skills)
        report["enabled"]=[p["id"] for m in listing["marketplaces"] for p in m["plugins"]
                           if p["enabled"] and p["installed"] and p["name"] in names]
        report["skills"]=[s["name"] for page in skills["data"] for s in page["skills"]
                          if s.get("pluginId") in report["enabled"] and s["enabled"]]
        time.sleep(.4)
        report["afterSkills"]=processes(app.proc)
        report["appPid"]=app.proc.pid
        assert set(report["enabled"])=={s+"@local-check" for s in names[:-1]}
        assert len(set(report["skills"]))==COUNT
        print("skills",len(report["enabled"]),len(report["skills"]),report["initial"],report["afterSkills"],flush=True)
        dump(BASE/"report.json",report)
        baseline=app.get("thread/start",{"ephemeral":True,"cwd":str(WORK),"approvalPolicy":"never"})
        none=app.get("mcpServerStatus/list",{"threadId":baseline["thread"]["id"]})
        assert not any(k.get("pluginId") in report["enabled"] for k in none["data"])
        time.sleep(.4)
        report["skillsThread"]=processes(app.proc)
        print("skills thread",report["skillsThread"],flush=True)
        app.get("plugin/install",{"marketplacePath":str(INDEX),"pluginName":names[-1]})
        thread=app.get("thread/start",{"ephemeral":True,"cwd":str(WORK),"approvalPolicy":"never"})
        tid=thread["thread"]["id"]
        print("thread opened for tool enumeration",flush=True)
        services=app.get("mcpServerStatus/list",{"threadId":tid})
        dump(BASE/"services.json",services)
        report["servers"]=[{"name":s["name"],"plugin":s.get("pluginId"),"tools":list(s["tools"])}
                         for s in services["data"] if s.get("pluginId")=="twoservers@local-check"
                         or "sample" in s["name"]]
        print("services", [(k["name"],k["plugin"],len(k["tools"])) for k in report["servers"]], flush=True)
        report["withServers"]=processes(app.proc)
        dump(BASE/"report.json",report)
        report["calls"]=[]
        for server in report["servers"]:
            for tool in server["tools"]:
                answer=app.get("mcpServer/tool/call",{"threadId":tid,"server":server["name"],
                                                      "tool":tool,"arguments":{}})
                response=json.loads(answer["content"][0]["text"])
                assert response["name"]==tool
                report["calls"].append(response)
        time.sleep(.4)
        report["afterCalls"]=processes(app.proc)
        report["serviceLog"]=[json.loads(s) for s in journal.read_text().splitlines()]
        dump(BASE/"report.json",report)
        print("called",len(report["calls"]),"tools",report["withServers"],report["afterCalls"],flush=True)
        assert len(report["servers"]) == 2
        assert all(s["plugin"]=="twoservers@local-check" and len(s["tools"])==16 for s in report["servers"])
        assert len({r["name"] for r in report["calls"]})==32
        assert len({r["pid"] for r in report["calls"]})==2
        assert all(len({r["pid"] for r in report["calls"] if r["index"]==k})==1 for k in ("a","b"))
        # Establish whether the earlier, already-open thread uses the same servers.
        report["earlierThread"] = []
        for server in report["servers"]:
            answer=app.get("mcpServer/tool/call",{"threadId":baseline["thread"]["id"],
                           "server":server["name"],"tool":server["tools"][0],"arguments":{}})
            report["earlierThread"].append(json.loads(answer["content"][0]["text"]))
        dump(BASE/"report.json",report)
    finally:
        app.close()
    # Start with a fresh process and the same plugin installation, without a
    # metadata probe this time. Only count children that actually served calls.
    app=App()
    try:
        app.get("initialize",{"clientInfo":{"name":"aios_placement_test","version":"1"},
               "capabilities":{"experimentalApi":True}})
        app.send({"jsonrpc":"2.0","method":"initialized","params":{}})
        report["fresh"]={"appPid":app.proc.pid,"beforeThreads":processes(app.proc),"threads":[]}
        for step in range(3):
            thread=app.get("thread/start",{"ephemeral":True,"cwd":str(WORK),"approvalPolicy":"never"})
            tid=thread["thread"]["id"]
            sample={"calls":[]}
            for k in ("a","b"):
                for n in range(1,17):
                    name = f"fixture_{k}_{n}"
                    answer=app.get("mcpServer/tool/call",{"threadId":tid,"server":"sample"+k,
                                                          "tool":name,"arguments":{}})
                    r=json.loads(answer["content"][0]["text"])
                    assert r["name"]==name
                    sample["calls"].append(r)
            time.sleep(.2)
            sample["atRest"]=processes(app.proc)
            report["fresh"]["threads"].append(sample)
            print("sessions",step+1, "serving",sorted({r["pid"] for r in sample["calls"]}),
                  "observed",sample["atRest"],flush=True)
            dump(BASE/"report.json",report)
        report["serviceLog"]=[json.loads(s) for s in journal.read_text().splitlines()]
        dump(BASE/"report.json",report)
    finally:
        app.close()


if __name__=="__main__":
    run()
