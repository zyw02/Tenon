"""One contract, owner and direct dispatch, private metadata, revocable aliases and alarms."""
import json
from pathlib import Path
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work, direct):
    with Session(work) as app:
        for name, role in (("formatters", "provider"), ("renderer", "consumer")):
            source=HERE / ("addons_" + role + ".rs")
            if direct:
                text=source.read_text().replace('"addons_api.rs"',json.dumps(str(HERE / "addons_api.rs"), ensure_ascii=False))
                text=text.replace('#[plugin(',f'#[event(topic="{name}/online",version="1.0",dispatch="emit",payload=u64,wire)]\npub struct Online;\n#[plugin(emits(Online),')
                source=work / (role + ".rs")
                source.write_text(text)
            app.install(name,source)
            app.send("load "+name)
        def invoke(action):
            return app.send("call render output " + json.dumps(action))["result"]
        def edit(action):
            return app.send("call alarms edit " + json.dumps(action))["result"]
        for key in ["read","alias","raw","wait","expired"]:
            result=invoke(key)
            expected=dict(read="renderer:outer/inner",alias="formatters:outer/inner",
                          raw="formatters:outer",wait="awake",expired="expired")
            lab.require(result==expected[key], (key,result))
        lab.require(invoke("scoped")=="42","task scope")
        lab.require(invoke("edit")=="17/18","property first edit")
        lab.require(invoke("edit")=="18/19","property second edit")
        lab.require(edit("arm")=="armed","alarms")
        end=time.monotonic()+3
        while (got:=edit("status"))!="1/true/5/7" and time.monotonic()<end:
            time.sleep(.015)
        lab.require(got=="1/true/5/7",got)
        lab.require(edit("stop")==got,"timer cancellation")
        lab.require(edit("revoke")=="revoked","mixin disposal")
        app.send('call render output "alias"',error="mixin")
        lab.require(invoke("raw")=="formatters:outer","original method revoked")
        app.send("remove formatters")
        app.send('call render output "raw"',error="unavailable")
        app.send("load formatters")
        lab.require(invoke("alias")=="formatters:outer/inner","mixin not renewed")
        lab.require(invoke("edit")=="17/18","property leaked after removal")
        print("Policy propagation, private metadata, aliases, limits, timers, reload OK",direct)

if __name__=="__main__":
    for direct in (False,True):
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp),direct)
