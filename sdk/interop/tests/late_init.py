"""Startup sees the selected dependency, not the previous active snapshot."""
from pathlib import Path
import sys
import tempfile

HERE=Path(__file__).resolve().parent
sys.path.insert(0,str(HERE.parent))
import lab
from scoped_memory import Session


def run(work,shared):
    with Session(work) as app:
        trace=work/"cleanup.log"
        app.install("summary",HERE/"late_init.rs",shared=shared,config=f"original|{trace}")
        app.send("load summary")
        app.send("call summary read null",error="unavailable")
        app.install("memory",HERE.parent/"basic/memory.rs",shared=shared)
        app.send("load memory")
        def expect():
            answer=app.send("call summary read null")
            lab.require(answer["result"]=="AIOS@1.0",answer)
        expect()
        old=app.identity("summary")
        app.rows["summary"]["config"]=f"decline|{trace}"
        lab.write_profile(app.images, list(app.rows.values()), app.profile)
        app.send("load summary",error="declined after dependency check")
        lab.require(old==app.identity("summary"),"failed candidate replaced live client")
        expect()
        app.rows["summary"]["config"]=f"ready|{trace}"
        lab.write_profile(app.images, list(app.rows.values()), app.profile)
        app.send("load summary")
        lab.require(old!=app.identity("summary"),"expected new client")
        expect()
        app.send("remove memory")
        app.send("call summary read null",error="unavailable")
        lab.require(trace.read_text().splitlines()==["rollback","AIOS@1.0","sync","AIOS@1.0","sync"],trace.read_text())
        app.send("load memory")
        expect()
        app.send("remove summary")
        lab.require(trace.read_text().splitlines()==["rollback"]+["AIOS@1.0","sync"]*3,trace.read_text())
        print("get in apply, call and cleanup: rollback, replacement, original imports after withdrawal OK",shared)


if __name__=="__main__":
    for shared in [False,True]:
        with tempfile.TemporaryDirectory() as root:
            run(Path(root),shared)
