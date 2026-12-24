"""Exercise a real plugin with no application contracts in the host."""
from pathlib import Path
import json
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work, shared):
    with Session(work) as app:
        app.install("startup", HERE / "async_feature.rs", shared=shared)
        app.send("load startup")
        activation = app.identity("startup")

        def expect(action, value):
            actual = app.send("call startup probe " + json.dumps(action))["result"]
            lab.require(actual == value, (action, actual, value))
            lab.require(app.identity("startup") == activation, "parent restarted")

        expect("status", "Pending/1/10/1/0")
        expect("resolve", "60")
        expect("reject", "Pending/1/10/1/0")
        expect("update", "Pending/2/20/1/1")
        expect("restart", "Pending/3/30/2/1")
        expect("mount", "Disposed")
        expect("effects", "1")
        app.install("memory", HERE.parent / "basic/memory.rs")
        app.send("load memory")
        expect("status", "Active/3/30/2/1")
        app.send("remove memory")
        expect("status", "Pending/3/30/2/1")
        lab.require(not app.send("remove startup")["state"]["mapped"], "stale generation")
        print(f"async + configured children, dependency changes, restart and cleanup OK shared={shared}")


if __name__ == "__main__":
    for shared in (True, False):
        with tempfile.TemporaryDirectory() as work:
            run(Path(work), shared)
