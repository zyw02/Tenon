"""Exercise a single-service hot swap, then an upgrade that adds cleanup."""
from pathlib import Path
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work, shared):
    with Session(work) as app:
        def read(expected):
            r = app.send("call preview read null")
            lab.require(r["result"] == expected, r)

        def switch(mode, error=None):
            app.rows["preview"]["config"] = mode
            lab.write_profile(app.images, list(app.rows.values()), app.profile)
            app.send("load preview", error=error)

        app.install("preview", HERE / "optional_init.rs", shared=shared)
        app.send("load preview")
        original = app.identity("preview")
        read("absent")
        app.install("memory", HERE.parent / "basic/memory.rs", shared=shared)
        app.send("load memory")
        memory = app.identity("memory")
        lab.require(original == app.identity("preview"), "optional arrival restarted preview")
        read("absent")
        switch("reject", error="reject after reading AIOS")
        lab.require(original == app.identity("preview"), "candidate leaked after rejection")
        switch("read")
        read("AIOS")
        lab.require(app.identity("preview") != original, "replacement stayed on the old image")
        lab.require(app.identity("memory") == memory, "replacement restarted the dependency")
        app.send("remove memory")
        read("AIOS")
        switch("empty")
        read("absent")
        app.send("load memory")
        trace = work / "adoption.log"
        switch(f"cleanup:{trace}")
        read("AIOS")
        lab.require(trace.read_text().splitlines() == ["setup"], "duplicate setup")
        app.send("remove preview")
        lab.require(trace.read_text().splitlines() == ["setup", "cleanup"], "wrong cleanup")
        print("optional import during replacement, rollback and one adoption OK", shared)


if __name__ == "__main__":
    for shared in [False, True]:
        with tempfile.TemporaryDirectory() as folder:
            run(Path(folder), shared)
