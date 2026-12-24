"""Test late child grants with an empty host, both image execution paths."""
from pathlib import Path
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work, direct):
    with Session(work) as app:
        text = (HERE.parent / "basic/children.rs").read_text()
        if direct:
            text = text.replace('#[plugin(', '#[event(topic="parent/started",version="1.0",dispatch="emit",payload=u64,wire)]\npub struct Started;\n#[plugin(emits(Started),')
        for plugin in ("parent", "peer"):
            src = work / (plugin + ".rs")
            src.write_text(text.replace('"parent"', '"' + plugin + '"').replace('"manager"', '"manager"' if plugin == "parent" else '"peer_manager"'))
            app.install(plugin, src)
        app.install("memory", HERE.parent / "basic/memory.rs")

        def set_owner(owner):
            app.rows["memory"]["owner"] = owner
            lab.write_profile(app.images, list(app.rows.values()), app.profile)

        set_owner("bad")
        app.send("load memory", error="unknown child owner")
        set_owner("memory")
        app.send("load memory", error="child owner cycle")
        set_owner("parent")
        app.send("load memory")
        app.send("call memory search \"project\"", error="unavailable")
        app.send("load peer")
        app.send("load parent")
        app.send("call peer_manager switch true", error="cannot control child")
        app.send("call memory search \"project\"", error="unavailable")
        parent = app.identity("parent")
        for _ in range(2):
            lab.require(app.send("call manager switch true")["result"], "not enabled")
            child = app.identity("memory")
            app.send("call manager switch true")
            lab.require(app.identity("memory") == child, "repeat mount rebuilt the child")
            lab.require(app.send('call memory search "project"')["result"] == "AIOS", "wrong child")
            app.send("call peer_manager switch false", error="cannot control child")
            lab.require(app.send("call manager switch false")["result"], "not disabled")
            app.send('call memory search "project"', error="unavailable")
            lab.require(app.identity("parent") == parent, "restarted parent")
            lab.require({m["id"] for m in app.send("status")["mapped"]} == {"parent", "peer"}, "retained child")
        app.send("call manager switch true")
        app.send("remove parent")
        app.send('call memory search "project"', error="unavailable")
        app.send("load parent")
        app.send('call memory search "project"', error="unavailable")
        app.send("call manager switch true")
        lab.require(app.send('call memory search "project"')["result"] == "AIOS", "reactivation")
        app.send("remove memory")
        app.send("call manager switch true", error="cannot control child")
        print("child: owner grants, independent activation, idempotence, unmount, withdrawal OK", direct)


if __name__ == "__main__":
    for direct in (False, True):
        with tempfile.TemporaryDirectory() as work:
            run(Path(work), direct)
