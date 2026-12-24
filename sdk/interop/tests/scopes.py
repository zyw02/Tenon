"""Exercise conditional children, private bindings, live edits and teardown on real dylibs."""
import json
from pathlib import Path
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def probe(work, events, shared):
    with Session(work) as app:
        source = (HERE / "scoped_feature.rs").read_text()
        # Keep the same implementation in both call paths and vary declarations only.
        source = source.replace('../basic/', (HERE.parent / "basic").as_posix() + "/")
        path = work / "probe.rs"
        path.write_text(source.replace("with_events", "all()" if events else "any()"))
        app.install("probe", path, shared=shared)
        app.send("load probe")
        identity = app.identity("probe")
        observations = []

        def expect(command, expected):
            actual = app.send("call feature run " + json.dumps(command))["result"]
            lab.require(actual == expected, (command, actual, expected))
            if command in {"read", "forbidden", "swap"}:
                observations.append(actual)
            lab.require(app.identity("probe") == identity, "a child edit replaced the parent")

        def counts(state, starts, stops, pair, live, tick):
            expect("trace", f"{state}/{starts}/{stops}/{pair}/1/{live}/1/{tick if events else 0}")

        counts("Pending", 0, 0, 0, 0, 0)
        expect("read", "absent/private/1")
        expect("forbidden", "denied")
        expect("effect", "once")
        expect("mount", "Active")
        counts("Pending", 0, 0, 0, 1, 0)
        expect("unmount", "disposed")
        expect("watch", "Pending")
        counts("Pending", 0, 0, 0, 0, 0)
        app.install("memory", HERE.parent / "basic/memory.rs")
        app.send("load memory")
        counts("Active", 1, 0, 0, 1, 1)
        expect("read", "AIOS/private/1")
        expect("forbidden", "denied")
        app.install("echo", HERE.parent / "basic/echo.rs")
        app.send("load echo")
        counts("Active", 1, 0, 1, 1, 2)
        expect("restart", "Active")
        # A restart initiated during a call must drain that admitted view.
        app.send("load probe")
        counts("Active", 2, 1, 1, 1, 3)
        expect("swap", "old-1")
        expect("released", "1")
        expect("read", "AIOS/second/2")
        lab.require(app.send('call memory search "project"')["result"] == "AIOS", "public service changed")
        app.send("remove memory")
        counts("Pending", 2, 2, 1, 0, 3)
        expect("read", "absent/second/2")
        observed = observations.copy()
        app.send("load memory")
        counts("Active", 3, 2, 2, 1, 4)
        expect("unmount", "disposed")
        expect("dispose", "true")
        app.send("load probe")
        counts("Disposed", 3, 3, 2, 0, 4)
        app.send("remove memory")
        app.send("load memory")
        counts("Disposed", 3, 3, 3, 0, 4)
        expect("dispose", "false")
        # This revision has the same service declarations, but local
        # registrations require a complete kernel edit, including on failure.
        path.write_text(path.read_text().replace('Probe(state, 1)', 'Probe(state, 3)'))
        app.install("probe2", path, shared=shared)
        app.send("load probe2")
        previous, identity = identity, app.identity("probe")
        lab.require(previous != identity, "no image replacement")
        expect("read", "AIOS/private/3")
        counts("Active", 1, 0, 1, 0, 1)
        app.send("remove probe")
        lab.require(sorted(m["id"] for m in app.send("status")["mapped"]) == ["echo", "memory"],
                    "scope retained old image")
        print(f"events={events} shared={shared} | local and live children, disposal, isolation, set and replacement OK")
        return observed


if __name__ == "__main__":
    variants = [(False, True), (True, True), (False, False), (True, False)]
    if sys.argv[1:] == ["--reference"]:
        variants = variants[:1]
    for events, shared in variants:
        with tempfile.TemporaryDirectory() as folder:
            print("observations", json.dumps(probe(Path(folder), events, shared)))
