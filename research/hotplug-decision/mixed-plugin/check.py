"""Run only the two reviewed local plug-in builds against the AIOS test CLI."""
import argparse
import json
from http.server import ThreadingHTTPServer
from pathlib import Path
import shutil
import sys
from tempfile import TemporaryDirectory
from threading import Thread

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(ROOT / "agent/tests"))
from hot_update import digest, revision, running, update, wait
from native_agent import ChatFixture, follow, request, submit
from native_libraries import settled, state, mapped, open_images


def run(args, root, server):
    def publish(version):
        candidate = root / "candidate"
        shutil.copyfile(args.builds / (version + ".so"), candidate)
        candidate.chmod(0o500)
        candidate.replace(root / "mixed.so")

    def sample(data):
        path = root / "next.txt"
        path.write_bytes(data)
        path.replace(root / "sample.txt")

    def get_result(ticket):
        status = follow(p, ticket)
        assert status["state"] == "completed", status
        return json.loads(status["detail"])

    def call(key):
        return get_result(request(p, "submit", session="second", key=key, input="live echo"))

    def expect(v, lines):
        return {"failed": False, "data": {"tool": v, "hook": v, "lines": lines,
                                       "score": lines * {"v1": 2, "v2": 3}[v]}}

    publish("v1")
    sample(b"hello\nworld\n")
    with running(args, root, server, native={"trusted_dir": str(root), "max_live_per_id": 2}) as p:
        pid = p.pid
        request(p, "install_native", plugin={"id": "mixed", "config": str(root),
                                            "capabilities": ["tool", "guard_tool", "after_tool"]})
        settled(p, 0)
        request(p, "assemble", expected_revision=revision(p),
                layout={"driver": "rust", "tools": ["mixed"], "hooks": ["mixed"]})
        old = settled(p, 1)[0]
        assert old["sha256"] == digest(args.builds / "v1.so")
        baseline = call("baseline")
        assert baseline == expect("v1", 2), baseline
        (root / "hold").touch()
        ticket = submit(p, "held", "live echo")
        try:
            wait(lambda: (root / "entered").exists())
            publish("v2")
            assert update(p)["changed"] == ["mixed"]
            both = settled(p, 2)
            assert old["inode"] in {i["inode"] for i in both}
            assert {i["sha256"] for i in both} == {digest(args.builds / s) for s in ["v1.so", "v2.so"]}
            denied = call("denied")
            assert denied == {"failed": True, "data": {"rule": "v2", "limit": 8}}, denied
            assert not (root / "invoked-v2").exists()
            sample(b"a\nb\nc\n")
            new_reply = call("accepted")
            assert new_reply == expect("v2", 3), new_reply
            assert (root / "invoked-v2").exists()
            assert not (root / "stopped-v1").exists()
        finally:
            (root / "resume").touch()
        old_reply = get_result(ticket)
        assert old_reply == baseline, old_reply
        settled(p, 1)
        assert old["inode"] not in mapped(p) | open_images(p)
        assert (root / "stopped-v1").read_bytes() == b"done"
        assert update(p)["changed"] == []
        assert update(p, rollback=True)["changed"] == ["mixed"]
        settled(p, 1)
        assert (root / "stopped-v2").read_bytes() == b"done"
        (root / "stopped-v1").unlink()
        sample(b"hello\nworld\n")
        restored = call("restored")
        assert restored == baseline
        request(p, "activate", profile="native")
        settled(p, 0)
        assert (root / "stopped-v1").read_bytes() == b"done"
        assert state(p)["unmapped"] == 3
        assert p.pid == pid and p.poll() is None
        return {"baseline": baseline, "new_rule_rejects_original_input": denied,
                "new_version_while_old_pending": new_reply, "old_request": old_reply,
                "rollback": restored, "pid_unchanged": True, "confirmed_unmaps": 3,
                "remaining_plugin_mappings": len(mapped(p)), "remaining_plugin_fds": len(open_images(p))}


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run without -O")
    parser = argparse.ArgumentParser()
    parser.add_argument("--agent", type=Path, required=True)
    parser.add_argument("--builds", type=Path, required=True)
    args = parser.parse_args()
    builds = {v: digest(args.builds / (v + ".so")) for v in ["v1","v2"]}
    assert builds["v1"] != builds["v2"]
    results = []
    with ThreadingHTTPServer(("127.0.0.1", 0), ChatFixture) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            for i in range(5):
                server.requests = []
                with TemporaryDirectory(prefix="mixed-plugin-") as folder:
                    results.append(run(args, Path(folder), server))
        finally:
            server.shutdown()
    assert all(sample == results[0] for sample in results)
    print(json.dumps({"agent_sha256": digest(args.agent), "plugin_sha256": builds,
                      "repetitions": len(results), "observations": results[0]}, indent=2))
