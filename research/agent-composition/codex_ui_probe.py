"""Exercise the packaged experimental UI helper directly, outside marketplace plugins."""
from pathlib import Path
import json
import shutil
import struct
import subprocess
import sys

program = Path(shutil.which("codex-code-mode-host")).resolve()
p = subprocess.Popen([program,"--codex-ui-plugin-process"],cwd=program.parent,env={},
                     stdin=subprocess.PIPE,stdout=subprocess.PIPE)


def recv():
    prefix = p.stdout.read(4)
    assert len(prefix)==4, ("helper quit",p.poll())
    size=struct.unpack("<I",prefix)[0]
    assert 0 < size <= 1024 * 1024
    buf=p.stdout.read(size)
    assert len(buf)==size
    return buf


def message(key,kind,**params):
    data=json.dumps({"instance":key,"message":{"type":kind,**params}}).encode()
    p.stdin.write(struct.pack("<I",len(data))+data)
    p.stdin.flush()
    packet=json.loads(recv())
    assert packet["instance"]==key
    return packet["message"]


def create(key):
    script=f"let calls=0; export default () => '{key}:' + String(++calls);"
    return message(key,"initialize",source=script)["type"]


def call(key,num):
    data=message(key,"dispatch",id=num,export="default",returnMode="sync")
    assert data=={"type":"reply","id":num,"value":f"{key}:{num}"},data
    return data["value"]


try:
    assert recv()==b"codex-ui-plugin-process/3"
    measurements={"pid":p.pid,"first":[], "afterReplacement":[]}
    for i in range(1,33):
        assert create(i)=="initialized"
        measurements["first"].append(call(i,1))
    measurements["atCapacity"]=create(33)
    assert measurements["atCapacity"]=="closed"
    assert message(7,"close")["type"]=="closed"
    assert create(34)=="initialized"
    measurements["new"]=call(34,1)
    for i in range(1,33):
        if i!=7:
            measurements["afterReplacement"].append(call(i,2))
    for i in [n for n in range(1,33) if n!=7]+[34]:
        assert message(i,"close")["type"]=="closed"
    assert p.poll() is None
    Path(sys.argv[1]).write_text(json.dumps(measurements,indent=2)+"\n")
    print("32 UI instances, full capacity checked, replaced 1 instance, kept 31 counters")
finally:
    # The helper exposes per-instance close. The parent ends the process.
    if p.poll() is None:
        p.kill()
    p.wait(timeout=3)
    p.stdin.close()
