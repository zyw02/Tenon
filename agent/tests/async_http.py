"""Run an async-http Agent against local, controllable Chat Completions replies."""
import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import monotonic, sleep

from native_agent import agent, build_config, follow, request, write


class Reply(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = body["messages"][-1]["content"]
        self.server.seen.append((self.path, prompt))
        assert self.path == "/v1/chat/completions"
        assert body["model"] == "fixture" and body["stream"] is False
        assert "Authorization" not in self.headers
        if prompt in self.server.holds:
            entered, release = self.server.holds[prompt]
            entered.set()
            assert release.wait(12), "client never cancelled or completed the held turn"
        if prompt == "redirect":
            self.send_response(307)
            self.send_header("Location", "/unexpected")
            output = b""
        else:
            self.send_response(200)
            output = json.dumps({"choices": [{"finish_reason": "stop", "message": {
                "role": "assistant", "content": "ok:" + prompt}}]}).encode()
            if prompt == "excess":
                output += b" " * (2 * 1024 * 1024)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(output)))
        try:
            self.end_headers()
            self.wfile.write(output)
        except (BrokenPipeError, ConnectionResetError):
            pass  # Cancellation must release the request before an HTTP reply.


def send(process, name):
    return request(process, "submit", session=name, key=name, input=name)


def idle(process):
    deadline = monotonic() + 4
    while True:
        snapshot = request(process, "inspect_scheduling")
        stats = snapshot["blocking_pool"]
        if stats["running"] == stats["queued"] == stats["queued_bytes"] == 0:
            return snapshot
        assert monotonic() < deadline, snapshot
        sleep(0.01)


def verify(binary, directory, server):
    config = build_config(directory, server.server_port, argparse.Namespace(dsh_root=None))
    config.update(blocking_pool=dict(workers=1, queue_capacity=1, queue_bytes=65536),
                  async_runtime=dict(workers=1, max_in_flight=2))
    path = directory / "config.json"
    write(path, config)
    with agent(binary, path) as process:
        first, second = (send(process, name) for name in ["first", "second"])
        for name in ["first", "second"]:
            assert server.holds[name][0].wait(4), name
        assert send(process, "second") == second
        queued = send(process, "queued")
        refused = follow(process, send(process, "overflow"))
        assert refused["state"] == "failed" and "queue_full" in refused["detail"], refused
        snapshot = request(process, "inspect_scheduling")
        assert snapshot["execution"] == dict(
            active_async=2, active_blocking=0, queued_async=1, queued_blocking=0,
            peak_async=2, peak_blocking=0, blocking_threads=0), snapshot
        assert snapshot["blocking_pool"]["rejected"] == 1, snapshot
        assert request(process, "cancel", ticket=queued)
        assert follow(process, queued)["state"] == "cancelled"
        replacement = send(process, "replacement")
        assert request(process, "cancel", ticket=first)
        assert follow(process, first)["state"] == "cancelled"
        assert follow(process, replacement) == {"state": "completed", "detail": "ok:replacement"}
        assert not server.holds["first"][1].is_set()
        request(process, "reset", session="second")
        assert follow(process, second)["state"] == "cancelled"
        assert idle(process)["execution"]["blocking_threads"] == 0
        for name in ["first", "second"]:
            server.holds[name][1].set()
        for name in ["redirect", "excess"]:
            failure = follow(process, send(process, name))
            assert failure["state"] == "failed", failure
        assert idle(process)["blocking_pool"]["peak_running"] == 2
    assert sorted(name for _, name in server.seen) == [
        "excess", "first", "redirect", "replacement", "second"], server.seen
    config["blocking_pool"]["timeout_ms"] = 500
    write(path, config)
    with agent(binary, path) as process:
        assert send(process, "replacement") == replacement
        assert follow(process, replacement) == {"state": "completed", "detail": "ok:replacement"}
        assert idle(process)["blocking_pool"]["admitted"] == 0
        timed_out = send(process, "timeout")
        assert server.holds["timeout"][0].wait(4)
        failure = follow(process, timed_out)
        assert failure["state"] == "failed" and "deadline_exceeded" in failure["detail"], failure
        assert idle(process)["blocking_pool"]["expired"] == 1
        server.holds["timeout"][1].set()
        assert follow(process, send(process, "recover")) == {
            "state": "completed", "detail": "ok:recover"}
        assert idle(process)["execution"]["peak_blocking"] == 0
    del config["async_runtime"]
    write(path, config)
    with agent(binary, path) as process:
        assert follow(process, send(process, "legacy"))["state"] == "completed"
        metrics = idle(process)["execution"]
        assert metrics["peak_async"] == 0 and metrics["peak_blocking"] == 1, metrics
    print("PASS public Agent: admission, saturation, cancel/reset, timeout, durable replay, "
          "no redirects, response bounds, recovery and sync fallback")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    with TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Reply) as server:
        server.holds = {key: (Event(), Event()) for key in ("first", "second", "timeout")}
        server.seen = []
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            verify(parser.parse_args().binary.resolve(), Path(tmp), server)
        finally:
            for _, release in server.holds.values():
                release.set()
            server.shutdown()
            thread.join()
