"""One serial CLI vs its independent file watcher, while a JS module starts."""
import argparse
import json
import os
from pathlib import Path
import signal
from time import sleep
from restart import echo, fixture, instance, follow, ms, now, request, snapshot, children


def publish(h, marker):
    # The probe observer is outside the Agent. A new local JS module pauses
    # during top-level import before registering the very same tool Hook.
    candidate = h.root / "preparing"
    candidate.write_text('import {writeFileSync} from "node:fs";\n'
                         f'writeFileSync({json.dumps(str(marker))},"waiting");\n'
                         'await new Promise(resolve=>setTimeout(resolve,250));\n'
                         'export function apply(ctx){ctx.on("tools/execute", async(e,next)=>'
                         '({...await next(),value:"v2"}));}\n')
    os.replace(candidate,h.root / "guard.mjs")


def trial(server, watcher):
    with instance(server,"js",watch=50 if watcher else None) as h:
        _, before = h.start()
        first = echo(h.p,"js","v1",key="before")
        marker=h.root / "waiting"
        initial = snapshot(h.p)
        initial_children = children(h.p)
        assert len(initial_children)==1
        publish(h,marker)
        t=now()
        if not watcher:
            # A client has already written its read request when loading begins.
            for payload in ({"operation":"reload_code","expected_revision":before["revision"]},
                            {"operation":"follow","ticket":first}):
                h.p.stdin.write(json.dumps(payload)+"\n")
            h.p.stdin.flush()
        while not marker.exists():
            assert ms(t)<8000
            sleep(.001)
        prepare=ms(t)
        during=snapshot(h.p)
        assert during["children"]==2
        stats=dict(name="watch" if watcher else "explicit", import_started_ms=prepare,
                   before_pss_kib=initial["pss_kib"],overlap_pss_kib=during["pss_kib"])
        if watcher:
            latencies=[]
            while request(h.p,"inspect")["revision"] == before["revision"]:
                assert ms(t)<8000
                then=now()
                assert json.loads(follow(h.p,first))["data"]=="v1"
                latencies.append(ms(then))
                if len(latencies)==1:
                    stats["first_read_ms"]=ms(t)
                    echo(h.p,"js","v1",key="during",session="other")
                    stats["old_new_request_completed_ms"]=ms(t)
                    assert request(h.p,"inspect")["revision"]==before["revision"]
                sleep(.002)
            assert len(latencies)>1
            stats.update(ready_ms=ms(t),read_count=len(latencies),
                         max_read_ms=max(latencies),first_read_request_ms=latencies[0])
        else:
            ack=json.loads(h.p.stdout.readline())
            stats["ready_ms"]=ms(t)
            reply=json.loads(h.p.stdout.readline())
            stats["first_read_ms"]=ms(t)
            assert ack["ok"] and ack["result"]["revision"]==before["revision"]+1
            assert reply["ok"] and json.loads(reply["result"]["detail"])["data"]=="v1"
        echo(h.p,"js","v2",key="after")
        while children(h.p) & initial_children:
            assert ms(t)<9000
            sleep(.002)
        stats["retired_ms"]=ms(t)
        stats["after_pss_kib"]=snapshot(h.p)["pss_kib"]
        return stats


if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--rounds",type=int,default=13)
    args=ap.parse_args()
    def timeout(*_):
        raise TimeoutError("Agent did not answer the paired commands")
    signal.signal(signal.SIGALRM, timeout)
    samples=[]
    with fixture() as server:
        for index in range(args.rounds):
            for mode in (bool(index%2),not bool(index%2)):
                signal.alarm(25)
                samples.append(trial(server,mode))
                signal.alarm(0)
    print(json.dumps(samples,indent=2))
