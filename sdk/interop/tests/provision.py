"""Verify reserve/publish/revoke on an independent dylib and the same caller."""
import json
from pathlib import Path
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session

def run(work, shared):
    with Session(work) as app:
        app.install("switch", HERE / "provision.rs", shared=shared)
        app.send("load switch")
        activation = app.identity("switch")
        for action, state, number in [
            ("state", "Reserved/Registered", None),
            ("enable", "Reserved/Ready", None),
            ("publish", "Ready/Ready", 42),
            ("replace", "Ready/Ready", 53),
            ("disable", "Ready/Registered", 53),
            ("unset", "Reserved/Registered", None),
            ("publish", "Ready/Registered", 42),
            ("dispose", "Disposed/Registered", None),
        ]:
            got = app.send("call activation edit " + json.dumps(action))["result"]
            lab.require(state == got, (action, got, state))
            if number is None:
                app.send("call pending read null", error="unavailable")
            else:
                lab.require(app.send("call pending read null")["result"] == number, action)
            lab.require(app.identity("switch") == activation, action)
        lab.require(not app.send("remove switch")["state"]["mapped"], "stale registration")
        print("service registration, readiness, update and withdrawal OK", shared)

if __name__ == "__main__":
    for shared in (True, False):
        with tempfile.TemporaryDirectory() as root:
            run(Path(root), shared)
