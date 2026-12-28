"""Run the same two-way bridge/1 test for every language runtime and both TLS roles."""
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def run(build, guest, program, certificates, dial, scheme):
    args = {"python": ["-ISB", str(ROOT / "examples/lang/worker.py")],
            "node": [str(ROOT / "examples/lang/worker.mjs")],
            "bun": ["--no-env-file", "--no-install", str(ROOT / "examples/lang/worker.mjs")]}
    config = {"id": "edge", "scope": "device", "peer": "control", "address": f"{scheme}://127.0.0.1:0",
              "tls": {"ca": "edge/ca.der", "chain": ["edge/edge.der"], "key": "edge/edge.key.der",
                      "peer": "edge/control.der"},
              "driver": {"program": os.path.abspath(program), "args": args.get(guest, [])}}
    settings = certificates / "worker.json"
    worker = [build / "bridge-worker", settings, "--once"]
    listen = "listen-wss" if scheme == "wss" else "listen"
    controller = [build / "examples/node", "control", listen if dial else scheme,
                  "127.0.0.1:0", certificates / "control"]
    env = {"BRIDGE_BURST": "1"}
    settings.write_text(json.dumps(config))
    server, client = (controller, worker) if dial else (worker, controller)
    with subprocess.Popen(server, stdout=subprocess.PIPE, text=True, env=env) as listener:
        try:
            if not select.select([listener.stdout], [], [], 10)[0]:
                raise TimeoutError("no bound port")
            line = listener.stdout.readline().strip()
            address = line.removeprefix("listening on ")
            assert address.startswith("127.0.0.1:"), line
            if dial:
                config["address"] = f"{scheme}://" + address
                config["tls"]["server"] = "control.test"
                settings.write_text(json.dumps(config))
            else:
                controller[3] = address
            output = subprocess.check_output(client, env=env, text=True, timeout=70)
            output += listener.communicate(timeout=15)[0]
            assert listener.returncode == 0, (listener.returncode, output)
            assert all(m in output for m in ("PASS control", "blue/item-42", "green/item-42", "unmounted",
                        "1000 outstanding requests, 1000 live callbacks, 1000 matched responses")), output
            role = "dial" if dial else "listen"
            print(f"PASS {guest} {role} over {scheme} (mTLS) | 1000 callbacks | update, rollback and unmount")
        finally:
            if listener.poll() is None:
                listener.terminate()
                listener.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="bridge-worker-") as tmp:
        base = Path(tmp) / "ephemeral"
        subprocess.run(["sh", ROOT / "verification/identities.sh", base], check=True, capture_output=True)
        for scheme in ("tls", "wss") if "--wss" in sys.argv[4:] else ("tls",):
            for outgoing in (False, True):
                run(Path(sys.argv[1]), sys.argv[2], sys.argv[3], base, outgoing, scheme)
