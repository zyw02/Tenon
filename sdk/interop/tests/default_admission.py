"""Exercise default, serial, limited and mixed plugins through two real dylibs."""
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
    # Only change the entry declaration in temporary copies. Same handler,
    # service key, runtime, caller, and input across all modes.
    shutil.copyfile(HERE / "pressure_api.rs", root / "pressure_api.rs")
    template = (HERE / "pressure_provider.rs").read_text()
    attribute = '#[plugin(name = "provider", provide(ProbeService))]'
    lab.require(template.count(attribute) == 1, "provider must be unconfigured")
    variants = {
        "auto": attribute,
        "single": attribute[:-2] + ', scheduling = Scheduling::SINGLE)]',
        "limited": attribute[:-2] + ', scheduling = Scheduling {'
            'concurrency: Concurrency::Limited(std::num::NonZeroUsize::new(2).unwrap()),'
            '..Scheduling::SINGLE })]',
        "listener": '#[event(topic="observe",version="1.0",dispatch="emit",payload=u64)]'
            'struct Observe;\n' + attribute[:-2] + ', observes(Observe))]',
        "hook": '#[event(topic="around",version="1.0",dispatch="waterfall",'
            'asynchronous=true,payload=u64,result=String,wire)]struct Wrap;\n'
            + attribute[:-2] + ', hook_phase(Wrap, "around"))]',
        "publisher": '#[event(topic="notice",version="1.0",dispatch="emit",payload=u64)]'
            'struct Notice;\n' + attribute[:-2] + ', emits(Notice))]',
    }
    dist = root / "build"
    caller = lab.build("caller", HERE / "pressure_caller.rs", dist)
    providers = {}
    for name, declaration in variants.items():
        src = root / (name + ".rs")
        src.write_text(template.replace(attribute, declaration))
        providers[name] = lab.build(name, src, dist)
        manifest = lab.read(dist / (name + ".plugin.json"))
        settings = manifest.get("scheduling")
        limit = {"single": "single", "limited": {"limited": 2}}.get(name, "unlimited")
        lab.require(settings == dict(execution="async", replication="singleton",
                                     concurrency=limit), manifest)

    for mode, budget, maximum in [
        ("auto", None, None), ("auto", 3, 3), ("publisher", 3, 3),
        ("single", None, 1), ("single", 3, 1), ("listener", 3, 3),
        ("hook", 3, 3), ("limited", 3, 2), ("limited", 1, 1),
    ]:
        app = Session(root / f"{mode}-{budget}")
        rows = [dict(id="caller", name="caller", disabled=True),
                dict(id="provider", name=mode, disabled=True)]
        if budget is not None:
            rows[1]["scheduling"] = dict(maxInFlight=budget, queueCapacity=0,
                queueBytes=0, timeoutMs=3000, replicas=dict(min=1, max=1), scaling="fixed")
        lab.write_profile(app.images, rows, app.profile)
        lab.approve(dist, "caller", caller, False, app.images, app.profile)
        lab.approve(dist, mode, providers[mode], False, app.images, app.profile)
        with app as client:
            client.send("load " + mode)
            client.send("load caller")
            ident = client.identity("provider")
            batch = 37
            for cycle in range(2):
                values = client.send(f"call fanout run {batch}")["result"]
                lab.require(values[:batch] == list(range(batch)), values)
                count, first, peak, active = client.send("call probe count null")["result"]
                lab.require(count == (cycle+1)*batch and active == 0, (count, active))
                lab.require(0 < first <= peak <= batch, (mode, first, peak))
                if maximum is not None:
                    lab.require(peak == maximum, (mode, budget, peak))
                lab.require(ident == client.identity("provider"), "provider was reloaded")
            print(json.dumps(dict(mode=mode, budget=budget, first=first,
                                  peak=peak, completed=count, active=active)))
            client.send("remove caller")
            lab.require(not client.send("remove provider")["state"]["mapped"], "stale image")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
