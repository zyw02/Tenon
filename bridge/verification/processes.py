"""Exercise both directions between two independent OS processes."""
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile

def run(binary, mode, address, edge_arg, control_arg):
    edge = subprocess.Popen([binary, "edge", mode, address, str(edge_arg)],
                            stdout=subprocess.PIPE, text=True)
    try:
        if mode == "tls":
            if not select.select([edge.stdout], [], [], 10)[0]:
                raise TimeoutError("edge did not publish its bound address")
            first = edge.stdout.readline()
            print(first, end="")
            prefix, sep, address = first.strip().partition(" address=")
            if not sep or "transport=tls" not in prefix or not address.startswith("127.0.0.1:"):
                raise RuntimeError("expected the actual loopback listener address")
        # Failure of either process must fail this check.
        control = subprocess.run([binary, "control", mode, address, str(control_arg)],
                                 capture_output=True, text=True, timeout=70)
        print(control.stdout, end="")
        if control.returncode != 0:
            raise RuntimeError(control.stderr)
        out, _ = edge.communicate(timeout=12)
        print(out, end="")
        assert edge.returncode == 0 and "PASS edge" in out
        assert "PASS control" in control.stdout and "blue/item-42" in control.stdout
        assert "green/item-42" in control.stdout and "unmounted" in control.stdout
    finally:
        if edge.poll() is None:
            edge.terminate()
            edge.wait(timeout=5)

if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="bridge-node-") as tmp:
        root = Path(tmp)
        if os.name == "posix":
            run(binary, "local", str(root / "ipc.sock"), os.getuid(), os.getuid())
        if "--local-only" not in sys.argv:
            subprocess.run(["sh", Path(__file__).with_name("identities.sh"), root / "tls"], check=True)
            run(binary, "tls", "127.0.0.1:0", root / "tls/edge", root / "tls/control")
