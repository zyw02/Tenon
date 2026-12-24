"""The profile chooses the replica count. One plugin image and source are used."""
from pathlib import Path
import subprocess
import sys
import tempfile
import json

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work):
    app = Session(work)
    app.install("workers", HERE.parent / "basic/replicas.rs")
    row = app.rows["workers"]
    row["disabled"] = False
    for n in (1, 3, 1):
        row["scheduling"] = dict(maxInFlight=n, queueCapacity=8, queueBytes=8192,
                                 timeoutMs=3000, replicas={"min": n, "max": n}, scaling="fixed")
        lab.write_profile(app.images, [row], app.profile)
        raw = subprocess.check_output([lab.PROGRAM, app.images, "--profile", app.profile],
                                      input="call worker index null\n"*12 + "stop\n",
                                      env=lab.ENV, text=True, timeout=15)
        start, *results, stop = map(json.loads, raw.splitlines())
        indices = {r["result"] for r in results}
        lab.require(len(start["mapped"]) == n and not start["children"], start)
        lab.require(len(results) == 12 and indices == set(range(n)), results)
        lab.require(not stop["mapped"], stop)
        print("same artifact, profile replicas", n, "returned indices", sorted(indices))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        run(Path(work))
