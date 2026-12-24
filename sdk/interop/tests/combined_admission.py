"""Observe shared admission inside real service, event and Hook handlers."""
import json
from pathlib import Path
import shutil
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(root):
    lab.require(lab.check_sdk()["contract"] is None, "prepare --minimal first")
    dist = root / "build"
    shutil.copyfile(HERE / "combined_api.rs", root / "combined_api.rs")
    caller = lab.build("caller", HERE / "combined_caller.rs", dist)
    source = (HERE / "combined_provider.rs").read_text()
    for shape in ("mixed", "callbacks", "single"):
        variant = source
        if shape == "callbacks":
            variant = variant[:variant.index("struct Provider(")] + variant[variant.index("#[plugin("):]
            variant = variant.replace("provide(MixedService),", "").replace(
                "ctx.provide::<MixedService>(Provider(state))", "Ok(())")
        if shape == "single":
            variant = variant.replace("provide(MixedService),",
                                      "provide(MixedService), scheduling = Scheduling::SINGLE,")
        path = root / (shape + ".rs")
        path.write_text(variant)
        provider = lab.build(shape, path, dist)
        meta = lab.read(dist / (shape + ".plugin.json"))
        policy = "single" if shape == "single" else "unlimited"
        lab.require(meta["scheduling"]["concurrency"] == policy, meta)
        lab.require(bool(meta.get("provide")) == (shape != "callbacks"), meta)
        for budget in (None, 3):
            app = Session(root / f"{shape}-{budget}")
            rows = [dict(id="caller", name="caller", disabled=True),
                    dict(id="provider", name=shape, disabled=True)]
            if budget:
                rows[1]["scheduling"] = dict(maxInFlight=budget, queueCapacity=0,
                    queueBytes=0, timeoutMs=4000, replicas=dict(min=1, max=1), scaling="fixed")
            lab.write_profile(app.images, rows, app.profile)
            for name, digest in [("caller", caller), (shape, provider)]:
                lab.approve(dist, name, digest, True, app.images, app.profile)
            with app as client:
                client.send("load " + shape)
                client.send("load caller")
                identity = client.identity("provider")
                kinds = 3 if shape == "callbacks" else 4
                for cycle in (1, 2):
                    stats = client.send("call fanout run 48")["result"]
                    counts = [cycle * 48 // kinds] * kinds + [0] * (4 - kinds)
                    lab.require(stats[:4] == counts, (shape, stats))
                    active, peak, once = stats[4:]
                    lab.require(active == 0 and once == 1, stats)
                    lab.require(1 <= peak <= 48, stats)
                    if shape == "single" or budget:
                        lab.require(peak == (1 if shape == "single" else budget), stats)
                    lab.require(identity == client.identity("provider"), "reloaded provider")
                print(json.dumps(dict(shape=shape, budget=budget, done=counts, active=active,
                                      peak=peak, once=once)))
                client.send("remove caller")
                lab.require(not client.send("remove provider")["state"]["mapped"], "image leaked")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
