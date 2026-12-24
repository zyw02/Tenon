"""Connect the published OpenClaw Gateway to an unchanged DSH Agent factory."""
import argparse
import json
from pathlib import Path
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "agent" / "tests"))
from openclaw_gateway import gateway_rpc, prepare_gateway, ready


def start_dsh(args, root, ingress, workspace):
    log = root / "dsh.log"
    script = ROOT / "verification" / "dsh-native-insertion.mjs"
    with log.open("w") as output:
        proc = subprocess.Popen(
            [args.node, script, args.packages, args.cli.parent, workspace, args.claude_plugin, ingress],
            cwd=root, stdout=output, stderr=subprocess.STDOUT,
            env={"PATH": f"{args.node.parent}:/usr/bin:/bin", "HOME": str(root)},
        )
    deadline = time.monotonic() + 20
    while proc.poll() is None and time.monotonic() < deadline:
        if ingress.exists():
            return proc
        time.sleep(0.05)
    stop(proc)
    raise RuntimeError(log.read_text())


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=6)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def send_local(path, session, prompt):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(10)
        conn.connect(str(path))
        conn.sendall((json.dumps({"session": session, "text": prompt}) + "\n").encode())
        return json.load(conn.makefile())


def probe(args, root):
    workspace, ingress, _, port, env = prepare_gateway(args, root)
    gateway_log = root / "gateway.log"
    dsh = start_dsh(args, root, ingress, workspace)
    try:
        with gateway_log.open("w") as output:
            gateway = subprocess.Popen([args.node, args.cli, "gateway"], env=env, cwd=root,
                                       stdout=output, stderr=subprocess.STDOUT)
        try:
            ready(gateway, f"http://127.0.0.1:{port}/readyz")
            rpc = gateway_rpc(args, workspace, env)
            key = "agent:main:dsh-native-insertion"
            result = rpc("agent", {"sessionKey": key, "idempotencyKey": "first",
                                   "message": "native DSH gateway proof"}, final=True)
            assert result["status"] == "ok", result
            assert result["result"]["payloads"][0]["text"] == "DSH model history 1", result
            before = rpc("chat.history", {"sessionKey": key})
            native_id = before["sessionId"]
            assert "native DSH gateway proof" in json.dumps(before), before
            receipt = rpc("sessions.reset", {"key": key, "expectedSessionId": native_id})
            assert receipt["ok"], receipt
            after = rpc("chat.history", {"sessionKey": key})
            assert "native DSH gateway proof" not in json.dumps(after), after
            local = send_local(ingress, f"{native_id}/{key}", "probe the original DSH session")
            assert local["answer"] == "DSH model history 2", local
            print("PASS original OpenClaw Gateway reaches the DSH Agent through the explicit transport")
            print("PASS Gateway reset clears its history while the original DSH session retains it")
        except Exception:
            print("\n".join(gateway_log.read_text().splitlines()[-18:]), file=sys.stderr)
            print((root / "dsh.log").read_text(), file=sys.stderr)
            raise
        finally:
            stop(gateway)
    finally:
        stop(dsh)


def main():
    parser = argparse.ArgumentParser()
    for name in ("node", "cli", "packages", "claude_plugin"):
        parser.add_argument(name, type=lambda path: Path(path).resolve(strict=True))
    args = parser.parse_args()
    args.dsh_root = None
    with TemporaryDirectory(prefix="dsh-native-gateway-") as directory:
        probe(args, Path(directory))


if __name__ == "__main__":
    main()
