"""Compile only author-facing sources against a host with no application contracts.

The shared definitions are linked into each independently built consumer. No
precompiled fixture contracts, host-private names or manual ABI entrypoints.
"""
import json
from pathlib import Path
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work):
    lab.require(lab.check_sdk()["contract"] is None, "prepare --minimal first")
    with Session(work) as app:
        def install(name, path):
            # Use exactly the public SDK, directly including only the shared
            # API definitions. The provider is never linked into the caller.
            src = HERE.parent / path
            text = src.read_text()
            if "include!(" in text:
                text = text.split("include!(")[0] + (HERE.parent / "unit-guard/src/rules.rs").read_text()
            source = work / (name + ".rs")
            contracts = HERE.parent / "contracts/src/lib.rs"
            text = text.replace("//!", "//")
            source.write_text(f'#[allow(dead_code, unused_imports)]\n#[path = {json.dumps(str(contracts), ensure_ascii=False)}]\nmod plugin_contracts;\n' + text)
            app.install(name, source)
            app.send("load " + name)

        for unit in ["unit-a", "unit-b", "unit-flow"]:
            install(unit, unit + "/src/lib.rs")
        identity = app.identity("flow")
        def probe(n, expected):
            received = app.send(f"call flow run {n}")["result"]
            lab.require(received == expected, (n, received, expected))
            lab.require(app.identity("flow") == identity, "emitter was reloaded")
            print(n, received)

        probe(42, "not-approved")
        install("unit-guard", "unit-guard/src/lib.rs")
        probe(13, "denied/v1")
        probe(14, "not-approved")
        probe(15, "v1/ready|blocked")
        probe(42, "v1/ready|v1/Report/item-42")
        stats = app.send("call flow stats null")["result"]
        lab.require(stats == "executed=1;v1;requested=4;once=1;reviewed=3", stats)
        print(stats)
        install("guard2", "tests/guard2.rs")
        probe(42, "v2/ready|v2/Report/item-42")
        app.send("remove guard")
        probe(42, "not-approved")
        print("emit / once / parallel / bail / serial / waterfall / waterfall_async OK")
        app.install("signals", HERE / "listeners.rs")
        for _ in range(2):
            app.send("load signals")
            for n, expected in enumerate(["G", "GO", "", "PG", "", "G", "mailbox"], 1):
                actual = app.send(f"call signalprobe run {n}")["result"]
                lab.require(actual == expected, (n, actual, expected))
            app.send("remove signals")
        print("global/once, receiver, filter, dispatch, live prepend/dispose, mailbox, reload OK")

if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
