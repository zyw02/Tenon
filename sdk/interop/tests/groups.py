"""Real plugin images must obey profile order without leaking a group grant."""
import json
from pathlib import Path
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import lab
from scoped_memory import Session


def run(work, direct):
    with Session(work) as app:
        app.install("formats", HERE / "group_provider.rs")
        source = HERE / "group_consumer.rs"
        if direct:
            text = source.read_text().replace('"group_api.rs"', json.dumps(str(HERE / "group_api.rs"), ensure_ascii=False))
            text = text.replace('#[plugin(', '#[event(topic="pipeline/started",version="1.0",dispatch="emit",payload=u64,wire)]\npub struct Started;\n#[plugin(emits(Started),')
            source = work / "direct.rs"
            source.write_text(text)
        app.install("pipeline", source)
        for key in ("formats", "pipeline"):
            doc = lab.read(app.images / (key + ".plugin.json"))
            lab.require("#" not in json.dumps(doc), doc)
            if key == "formats":
                lab.require(doc["provide"] == "format", doc)
                lab.require([s["name"] for s in doc["contracts"]["provide"]] == ["a", "b"], doc)
            else:
                lab.require(doc["inject"] == ["format"], doc)
                lab.require([(s["name"], s["multiple"]) for s in doc["contracts"]["inject"]] ==
                            [("a", False), ("steps", True)], doc)
        def configure(names, name="steps"):
            app.rows["pipeline"]["groups"] = [dict(service="format", name=name, members=names)]
            lab.write_profile(app.images, list(app.rows.values()), app.profile)

        configure(["a"], "invalid")
        app.send("load pipeline", error="undeclared group")
        configure(["b", "a"])
        app.send("load pipeline")
        app.send("call pipeline render null", error="unavailable")
        app.send("load formats")
        identity = app.identity("formats")
        for group, expected in [(["b","a"],"A/BA"), (["a","b"],"A/AB"), ([], "A/")]:
            configure(group)
            app.send("load pipeline")
            lab.require(app.send("call pipeline render null")["result"] == expected, group)
            configure(["a", "a"])
            app.send("load pipeline", error="duplicate group member")
            lab.require(app.send("call pipeline render null")["result"] == expected, group)
            lab.require(app.identity("formats") == identity, "supplier was needlessly restarted")
        app.send("remove formats")
        app.send("call pipeline render null", error="unavailable")
        app.send("load formats")
        lab.require(app.send("call pipeline render null")["result"] == "A/", "recovery")
        print("ordered groups: late provider, reorder, isolated grants, rollback, reactivation OK", direct)

if __name__ == "__main__":
    for direct in (False, True):
        with tempfile.TemporaryDirectory() as work:
            run(Path(work), direct)
