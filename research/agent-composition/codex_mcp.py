"""Test-only MCP stdio service. Each tool returns the process identity."""
import json
import os
import sys
from pathlib import Path

index = sys.argv[1]
log_path = Path(sys.argv[2])
tools = [{"name": f"fixture_{index}_{i}", "description": "Return the local lab process ID.",
          "inputSchema":{"type":"object","properties":{}}} for i in range(1,17)]
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    params = msg.get("params") or {}
    if "id" not in msg:
        continue
    with log_path.open("a") as out:
        out.write(json.dumps([index, os.getpid(), method, params.get("name")])+"\n")
    reply = {"jsonrpc":"2.0","id":msg["id"]}
    if method == "initialize":
        reply["result"] = {"protocolVersion":params["protocolVersion"], "capabilities":{"tools":{}},
                           "serverInfo":{"name":"lab"+index,"version":"1.0.0"}}
    elif method == "tools/list":
        reply["result"] = {"tools":tools}
    elif method == "tools/call" and params["name"] in {t["name"] for t in tools}:
        reply["result"] = {"content":[{"type":"text","text":json.dumps(
            {"index":index,"name":params["name"],"pid":os.getpid()})}]}
    elif method in ("ping","resources/list","resources/templates/list"):
        reply["result"] = {} if method=="ping" else (
            {"resources":[]} if method=="resources/list" else {"resourceTemplates":[]})
    else:
        reply["error"] = {"code":-32601,"message":"Unsupported test method"}
    print(json.dumps(reply),flush=True)
