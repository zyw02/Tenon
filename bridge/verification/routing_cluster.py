"""Isolated multi-container routing acceptance. Run with a local Docker engine.
No host ports, external services, image builds or application binaries are required.
"""
import argparse
import concurrent.futures
import contextlib
import json
import os
from pathlib import Path
import queue
import secrets
import shutil
import subprocess
import tempfile
import threading
import time

BRIDGE = Path(__file__).resolve().parents[1]
TEST = "cluster::application_node"
PYTHON = "python:3.13-slim-trixie@sha256:8ecf205d1da0963036b80808e1d91b2a92c6eb305ecf9e663b5b4934e33d0f1f"
LB = "haproxy:3.2-alpine@sha256:b0277d2d1dd31051fc74fe5f81b3ed1c9df10046b43a5ec3cf7eb3ce1e7a7d62"
TOXI = "ghcr.io/shopify/toxiproxy:2.12.0@sha256:9378ed52a28bc50edc1350f936f518f31fa95f0d15917d6eb40b8e376d1a214e"
BALANCER = """
global
    maxconn 4096
    nbthread 2
defaults
    mode tcp
    timeout connect 3s
    timeout client 75s
    timeout server 75s
    timeout check 1s
resolvers docker
    nameserver dns 127.0.0.11:53
    resolve_retries 3
    timeout resolve 1s
    timeout retry 1s
    hold valid 1s
    hold nx 1s
    hold obsolete 1s
listen entry
    bind :8080
    balance roundrobin
    server-template pod 8 frontend:8080 check inter 500ms fall 2 rise 1 resolvers docker resolve-prefer ipv4 init-addr none
"""


def docker(*args, data=None, env=None, check=True):
    run = subprocess.run(["docker", *args], input=data, capture_output=True, text=True,
                         timeout=180, env={**os.environ, **(env or {})})
    if check and run.returncode:
        raise RuntimeError(f"docker {args[0]}: {run.stderr[-650:]}")
    return run.stdout.strip()


def eventually(test, seconds=30):
    until = time.monotonic() + seconds
    while True:
        value = test()
        if value:
            return value
        if time.monotonic() > until:
            raise TimeoutError(f"condition not met in {seconds}s")
        time.sleep(.15)


_report_lock = threading.Lock()


def report(event, **details):
    # Several guest boots may finish together. The unbuffered writer
    # otherwise prints the newline separately and merges two JSON records.
    with _report_lock:
        print(json.dumps(dict(event=event, **details), sort_keys=True), flush=True)


EOF = object()


class Control:
    """Out-of-band control only. The application client never uses this path."""

    def __init__(self, name):
        self.name = name
        self.process = subprocess.Popen(["docker", "start", "-ai", name], text=True,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.results = queue.Queue()
        self.gate = threading.Lock()
        self.boot = None
        threading.Thread(target=self.read, daemon=True).start()
        self.initial = self.recv()

    def read(self):
        for line in self.process.stdout:
            if line.startswith("GUEST "):
                _, boot, release = line.split()
                self.boot = (boot, release)
            elif line.startswith("@"):
                self.results.put(json.loads(line[1:]))
        self.results.put(EOF)

    def recv(self):
        # A complete session can consume two 75 s client deadlines. Leave
        # time for diagnostics instead of dropping the second failure.
        value = self.results.get(timeout=170)
        if value is EOF:
            raise RuntimeError(f"{self.name} exited early")
        return value

    def call(self, value):
        with self.gate:
            print(json.dumps(value), file=self.process.stdin, flush=True)
            return self.recv()


class Lab:
    def __init__(self, path, binary, guests=(), ingress_limit=None, entry_width=32, index_width=None):
        self.index_width = index_width
        self.entry_width = entry_width
        self.ingress_limit = ingress_limit
        self.tmp = path
        self.guests = set(guests)
        self.boots = {}
        self.watches = {}
        if self.guests:
            from routing_guests import Guests
            self.images = Guests(path)
        # The parent directory is mode 0700. Give the unprivileged
        # container read access only to its explicitly mounted files.
        self.binary = path / "test"
        shutil.copyfile(binary, self.binary)
        self.binary.chmod(0o555)
        self.prefix = "routing-" + secrets.token_hex(5)
        self.tokens = {"ROUTING_RED": secrets.token_hex(16), "ROUTING_BLUE": secrets.token_hex(16)}
        self.networks = []
        self.published = set()
        self.containers = set()
        self.jobs = {}
        self.revision = 0
        self.inventory = None

    def create(self, name, networks, image, command=(), env=None, options=(), files=None, live=False):
        tag = f"{self.prefix}-{name}"
        flags = ["--ulimit", "nofile=12288:12288", "--name", tag, "--label", "routing.run=" + self.prefix, "--network",
                 self.prefix + "-" + networks[0], "--network-alias", name, *options]
        for key in env or ():
            flags += ["-e", key]
        for src, dest in (files or {}).items():
            flags += ["--mount", f"type=bind,source={src},target={dest},readonly"]
        if live:
            flags.append("-i")
        docker("create", *flags, image, *command, env=env)
        self.containers.add(tag)
        for net in networks[1:]:
            docker("network", "connect", "--alias", name, self.prefix + "-" + net, tag)
        if live:
            self.jobs[name] = Control(tag)
        else:
            docker("start", tag)

    def remove(self, name):
        tag = f"{self.prefix}-{name}"
        docker("rm", "-f", "-v", tag)
        self.containers.remove(tag)
        self.published.discard(name)
        if name in self.jobs:
            self.jobs.pop(name).process.wait(timeout=15)

    def close(self):
        if self.containers:
            docker("rm", "-f", "-v", *sorted(self.containers), check=False)
        for control in [*self.jobs.values(), *([self.inventory] if self.inventory else [])]:
            with contextlib.suppress(subprocess.TimeoutExpired):
                control.process.wait(timeout=10)
        for net in self.networks:
            docker("network", "rm", net, check=False)
        if docker("ps", "-aq", "--filter", "label=routing.run=" + self.prefix):
            raise RuntimeError("failed to remove test replicas " + self.prefix)
        if docker("network", "ls", "-q", "--filter", "label=routing.run=" + self.prefix):
            raise RuntimeError("failed to remove test networks " + self.prefix)

    def client(self, kind, *args):
        answer = self.jobs["probe"].call([kind, *args])
        if isinstance(answer, dict) and "transport_error" in answer:
            raise RuntimeError(f"{kind}: {answer['transport_error']}")
        return answer

    def proxy(self, path, method="GET", body=None):
        value = self.client("proxy", method, path, body)
        if isinstance(value, dict) and "transport_error" in value:
            raise RuntimeError(value["transport_error"])
        return value

    def wire(self, name, port, target, delay=False):
        path = "/proxies/" + name
        self.proxy("/proxies", "POST", dict(name=name, listen=f"0.0.0.0:{port}",
                                            upstream=target, enabled=True))
        if delay:
            for direction in ("upstream", "downstream"):
                self.proxy(path + "/toxics", "POST", dict(name="delay_" + direction, type="latency",
                           stream=direction, attributes=dict(latency=5, jitter=2)))

    def start(self, identities=None):
        for net in ("front", "clients", "providers", "management"):
            name = self.prefix + "-" + net
            docker("network", "create", "--internal", "--label", "routing.run=" + self.prefix, name)
            self.networks.append(name)
        certs = self.tmp / "certs"
        identities = identities or "c1 c2 c3 c4 w1 w2 w3 w4 w5 w1r w2r w3r p1".split()
        subprocess.run(["sh", "verification/identities.sh", str(certs), *identities],
                       cwd=BRIDGE, check=True, capture_output=True)
        for node_dir in certs.iterdir():
            if node_dir.name != "issuer":
                node_dir.chmod(0o755)
                for file in node_dir.iterdir():
                    file.chmod(0o444)
        self.create("faults", ["management", "clients", "providers"], TOXI)
        config = self.tmp / "haproxy.cfg"
        config_text = BALANCER
        if self.ingress_limit is not None:
            # Queue excess user connections at the load balancer, still
            # charging the client's original time budget. No client pacing.
            config_text = config_text.replace("    timeout client 75s",
                                              "    timeout client 75s\n    timeout queue 75s")
            config_text = config_text.replace("frontend:8080 check",
                                              f"frontend:8080 maxconn {self.ingress_limit} check")
        if self.guests:
            # A user-mode network forwarder can accept before its guest
            # boots. Probe the actual application's response to "{}\n".
            config_text = config_text.replace("    balance roundrobin", """    balance roundrobin
    option tcp-check
    tcp-check connect
    tcp-check send-binary 7b7d0a
    tcp-check expect string unauthorized""")
        config.write_text(config_text)
        config.chmod(0o644)
        self.create("ingress", ["front"], LB, files={config: "/usr/local/etc/haproxy/haproxy.cfg"})
        if docker("inspect", "--format", "{{.State.Running}}", self.prefix + "-ingress") != "true":
            raise RuntimeError("HAProxy did not start")
        self.create("probe", ["front", "management"], PYTHON, ["python", "-B", "/probe.py"],
                    files={BRIDGE / "verification/routing_probe.py": "/probe.py"}, env=self.tokens, live=True)
        assert self.proxy("/proxies") == {}
        inventory = self.tmp / "inventory.py"
        shutil.copyfile(BRIDGE / "verification/routing_inventory.py", inventory)
        inventory.chmod(0o444)
        self.create("inventory", ["management"], PYTHON, ["python", "-B", "/inventory.py"],
                    files={inventory: "/inventory.py"},
                    options=["--read-only", "--user=65534:65534", "--cap-drop=ALL"], live=True)
        self.inventory = self.jobs.pop("inventory")
        self.wire("inventory", 7390, "inventory:7390")
        report("ready", run=self.prefix, networks=len(self.networks), ingress_limit=self.ingress_limit,
               discovery="plugin",
               entry_width=self.entry_width, index_width=self.index_width,
               forwarder_sha256=self.images.forwarder_sha256 if self.guests else None)

    def pod(self, name, replacing=False):
        identity = name + "r" if replacing else name
        provider = not name.startswith("c")
        if provider and not replacing:
            self.wire("rpc_" + name, self.port(name), name + ":7443", delay=True)
        env = {"ROUTING_REPLICA": name, "ROUTING_IDENTITY": identity,
               "ROUTING_ENTRY_WIDTH": str(self.entry_width),
               **({} if provider else self.tokens)}
        if self.index_width is not None and not provider:
            env["ROUTING_INDEX_WIDTH"] = str(self.index_width)
        networks = ["providers"] if provider else ["clients"]
        flags = ["--read-only", "--user=65534:65534", "--cap-drop=ALL", "--security-opt=no-new-privileges",
                 "--label", "routing.member=" + name, "--label", "routing.identity=" + identity]
        if provider:
            flags += ["--label", f"routing.address=faults:{self.port(name)}"]
        command = ["/test", "--exact", TEST, "--ignored", "--nocapture", "--test-threads=1"]
        files = {self.binary: "/test", self.tmp / "certs" / identity: "/certs/" + name}
        if name in self.guests:
            command, files = self.images.launch(name, identity, files, command, env)
            env = {}
        self.create(name, networks, PYTHON, command, env=env, files=files, options=flags, live=True)
        if name in self.guests:
            boot, release = self.jobs[name].boot
            self.boots[identity] = boot
            start = time.time_ns() // 1_000_000
            observed = self.stats(name)["utc_ms"]
            end = time.time_ns() // 1_000_000
            offset = observed - (start + end) // 2
            report("guest_boot", replica=name, identity=identity, boot_id=boot, kernel=release,
                   clock_offset_ms=offset, sample_rtt_ms=end - start)
            if name == "c1":
                assert offset < -5000, "guest skew must exceed the local readiness budget"

    @staticmethod
    def port(name):
        return 7499 if name == "p1" else 7400 + int(name[1:])

    def snapshot(self):
        # Mirror the raw engine inventory. The feed never receives private
        # keys, grants, tenant names or a per-recipient list of peers.
        labels = ('{{.ID}} {{.Label "routing.member"}} {{.Label "routing.identity"}} '
                  '{{.Label "routing.address"}}')
        raw = docker("ps", "--no-trunc", "--filter", "label=routing.run=" + self.prefix,
                     "--filter", "label=routing.member", "--format", labels)
        rows = []
        for line in raw.splitlines():
            uid, name, identity, *addresses = line.split()
            rows.append(dict(uid=uid, name=name, identity=identity,
                             address=addresses[0] if addresses else None))
        assert len(rows) == len({row["name"] for row in rows})
        return sorted(rows, key=lambda row: row["name"])

    def wait_source(self, name, size, kind="inventory.watch"):
        def observed():
            status = self.stats(name)
            if (status["discovery"] == kind and status["revision"] == self.revision
                    and status["member_count"] == size and status["applied"] == status["local_revision"]):
                return status["applied"]
        return eventually(observed, seconds=45)

    def apply(self):
        expected = set(self.jobs) - {"probe"}
        def mirrored():
            rows = self.snapshot()
            return rows if {r["name"] for r in rows} == expected else None
        rows = eventually(mirrored)
        members = {row["name"] for row in rows}
        assert len(set(self.boots.values())) == len(self.boots)
        self.revision += 1
        start = time.monotonic()
        # Publish once to the external fixture. Each workload independently
        # subscribes over TCP through its local, replaceable source plugin.
        assert self.inventory.call(["publish", self.revision, rows]) is True
        def verify(name):
            front = name.startswith("c")
            other = {k for k in members if k.startswith("c") != front}
            applied = self.wait_source(name, len(other))
            seen = self.wait_pool(name, other, start) if front else None
            return name, applied, seen
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(members)) as pool:
            results = list(pool.map(verify, sorted(members)))
        convergence = {name: seen for name, _, seen in results if seen is not None}
        for name in sorted(convergence.keys() - self.published):
            docker("network", "connect", "--alias", name, "--alias", "frontend",
                   self.prefix + "-front", self.prefix + "-" + name)
            self.published.add(name)
        report("membership", revision=self.revision, nodes=sorted(members),
               source_versions={name: rev for name, rev, _ in results}, convergence_ms=convergence)
        return members

    def wait_pool(self, name, peers, start):
        # Verify what plugins see, independently of transport readiness.
        ready = time.monotonic()
        checks = 0
        workers = sum(k.startswith("w") for k in peers)
        expected = {"red": workers, "blue": workers - int("w5" in peers),
                    "red.index": int("p1" in peers), "blue.index": int("p1" in peers)}
        while True:
            checks += 1
            counts = {}
            for tenant in ("red", "blue"):
                for method, suffix in (("Pool", ""), ("Index", ".index")):
                    view = self.use(name, method, tenant)
                    assert "candidates" in view, (name, tenant, method, view)
                    rows = view["candidates"]
                    counts[tenant + suffix] = len({row["instance"] for row in rows})
                    assert counts[tenant + suffix] == len(rows)
            elapsed = time.monotonic() - ready
            if counts == expected:
                return dict(connected=round(1000 * (ready - start), 1),
                            observed=round(1000 * (time.monotonic() - start), 1), checks=checks)
            if elapsed > 30:
                stats = self.stats(name)
                raise TimeoutError(f"{name} expected {expected}, found {counts}, stats={stats}")
            time.sleep(.1)

    def use(self, name, query, tenant="red"):
        return self.jobs[name].call({"Use": [tenant, query]})

    def stats(self, name):
        return self.jobs[name].call("Stats")

    def toggle(self, path, enabled):
        result = self.proxy("/proxies/" + path, "POST", {"enabled": enabled})
        assert result["enabled"] is enabled

    def boot(self, *names):
        # Only docker creation is concurrent. Each control channel has one
        # request at a time, including changes to the private fault relay.
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            list(pool.map(self.pod, names))
        self.apply()

    def view(self, node="c1", tenant="red", query="Pool"):
        view = self.use(node, query, tenant)
        assert "candidates" in view, (node, tenant, view)
        return {row["instance"]: row for row in view["candidates"]}

    def targets(self, node, tenant):
        result = {}
        for instance in self.view(node, tenant):
            answer = self.use(node, {"Direct": [instance, "check"]}, tenant)
            assert isinstance(answer, str) and answer.endswith(":check"), answer
            source = answer.split(":")[0]
            assert source not in result
            result[source] = instance
        return result

    def public(self, query, tenant="red", extra=None):
        return self.client("request", query, tenant, extra)["reply"]

    def await_balancer(self, expected):
        def matched():
            try:
                probe = self.client("direct", max(16, len(expected) * 4))
                return not probe["errors"] and set(probe["ingress"]) == set(expected)
            except RuntimeError:
                # Only readiness probes use this retry loop.
                return False
        eventually(matched)

    @staticmethod
    def observation(view):
        assert "candidates" in view, view
        rows = view["candidates"]
        members = {row["instance"]: row["draining"] for row in rows}
        assert len(members) == len(rows)
        return members, view["unconfirmed"]

    def start_watch(self, node):
        assert node not in self.watches
        self.watches[node] = self.observation(self.jobs[node].call("StartWatch"))

    def watched(self, node, expected, draining=()):
        # A probe timeout or a single new endpoint may wake us before
        # the whole update is visible. Chain watches from the returned
        # snapshot so even a change during the handoff is observed.
        previous = self.watches.pop(node)
        expected = {key: key in draining for key in expected}
        end = time.monotonic() + 15
        view = self.jobs[node].call("FinishWatch")
        changes = []
        while True:
            current = self.observation(view)
            assert previous != current, ("spurious watch", node, current)
            members, unconfirmed = current
            changes.append([len(members), sum(members.values()), unconfirmed])
            if current == (expected, 0):
                report("watch", node=node, changes=changes)
                return {row["instance"]: row for row in view["candidates"]}
            if time.monotonic() >= end:
                raise TimeoutError(f"{node} expected {expected}, observed {changes}")
            previous = current
            view = self.use(node, {"Watch": view})

    def activity(self):
        # Distinguish client ingress, transport, provider execution and
        # delivery of the reply. Count only authenticated business requests.
        names = ("received", "answered", "echoes", "attempts", "committed", "shared")
        totals = dict.fromkeys(names, 0)
        entries = {}
        for node in sorted(self.jobs.keys() - {"probe"}):
            usage = self.stats(node)
            for key in names:
                totals[key] += usage[key]
            if node in self.published:
                expected = {"red": self.entry_width, "blue": self.entry_width}
                if self.index_width is not None:
                    expected.update({"red.index": self.index_width, "blue.index": self.index_width})
                entries[node] = {k: usage["entries"][k] for k in expected}
                assert {k: v["width"] for k, v in entries[node].items()} == expected, entries[node]
        return totals, entries

    def measure(self, command, count):
        before, baseline = self.activity()
        results = self.client(command, count)
        after, entries = self.activity()
        actual = {k: v - before[k] for k, v in after.items()}
        shared = actual.pop("shared")
        assert 0 <= shared <= (count if command == "direct" else 3 * count)
        # Only handoffs are differences. Peak wait is a high water mark
        # since activation and is not a percentile of this batch.
        for node, tenants in entries.items():
            for tenant, data in tenants.items():
                data["queued"] -= baseline[node][tenant]["queued"]
                assert data["queued"] >= 0
        if command == "direct":
            report("direct", requests=count, observed=actual, channels=entries, shared_discoveries=shared, **results)
        else:
            report("keyed", observed=actual, channels=entries, shared_discoveries=shared, **results)
        if results["errors"]:
            self.diagnostics()
        return results, actual

    def diagnostics(self):
        # Read only counters in the test containers' own network namespaces.
        # The socket facing the load balancer can be a VM port forwarder.
        network = {}
        for node in sorted(self.published | {"ingress", "probe"}):
            fields = docker("exec", self.prefix + "-" + node, "cat", "/proc/net/netstat",
                            check=False).splitlines()
            tcp = [line.split()[1:] for line in fields if line.startswith("TcpExt:")]
            if len(tcp) == 2:
                network[node] = {key: int(value) for key, value in zip(*tcp)
                                 if key in ("ListenOverflows", "ListenDrops", "TCPTimeouts",
                                            "TCPBacklogDrop", "TCPSynRetrans", "TCPAbortOnMemory")}
        report("load_failure", network=network,
               hosts={k: self.stats(k) for k in self.jobs if k != "probe"})

    def run(self, sizes):
        self.start()
        self.boot("c1", "c2")
        assert not self.view()
        assert "failure" in self.use("c1", {"Echo": "empty"})
        self.start_watch("c1")
        self.boot("w1", "w2", "w3")
        red, blue = self.targets("c1", "red"), self.targets("c2", "blue")
        assert set(red) == set(blue) == {"w1", "w2", "w3"}
        assert set(red.values()).isdisjoint(blue.values())
        first = self.watched("c1", red.values())
        assert set(first) == set(red.values())
        assert "failure" in self.use("c2", {"Direct": [red["w1"], "wrong"]}, "blue")
        assert "failure" in self.use("c1", {"Start": ["unassigned", "x", "x"]})
        self.await_balancer(["c1", "c2"])
        assert self.public({"Echo": "test"}, "bad") == {"failure": "unauthorized"}
        assert self.public({"Direct": [red["w1"], "x"]}) == {"failure": "unauthorized"}
        assert self.public({"Echo": "x"}, "red", {"tenant": "blue"}) == {"failure": "unauthorized"}
        report("standalone", first_watch=len(first), workers=sorted(red), index_nodes=0,
               foreign_target_denied=True, body_override_denied=True, unknown_token_denied=True)
        for count in sizes or [80]:
            results, actual = self.measure("direct", count)
            assert results["ok"] == count and not results["errors"]
            assert actual == dict(received=count, answered=count, echoes=count, attempts=0, committed=0)

        # The product enables per-key affinity by deploying an ordinary
        # application plugin later. No restart, migration or schema setup.
        self.boot("p1")
        history = {}
        for tenant in ("red", "blue"):
            result = self.client("race", {"Start": ["task", "first", tenant]}, tenant, 32)
            event = result["first"]
            assert result["confirmed"] == 32 and set(result["ingress"]) == {"c1", "c2"}
            assert event["message"] == tenant and event["cursor"] == 1
            history[tenant] = [event]
            for node in ("c1", "c2"):
                assert self.use(node, {"Since": ["task", 0]}, tenant) == [event]
            report("same_key", tenant=tenant, **result)
        assert sum(self.stats(k)["committed"] for k in red) == 2
        query = {"Since": ["task", 0]}
        assert self.client("observe", query, history)
        eventually(lambda: len(self.client("traffic")) == 2)
        # Booting a guest can take longer than a watch budget. Start the
        # watch immediately before publishing the changed membership.
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            list(pool.map(self.pod, ("w4", "w5", "c3", "c4")))
        self.start_watch("c1")
        self.apply()
        workers = self.targets("c3", "red")
        regular = self.targets("c4", "blue")
        assert workers.items() >= red.items() and regular.items() >= blue.items()
        assert set(workers) == {"w1", "w2", "w3", "w4", "w5"}
        assert set(regular) == set(workers) - {"w5"}
        scaled = self.watched("c1", workers.values())
        assert len(set(scaled) - set(red.values())) == 2
        assert "failure" in self.use("c4", {"Direct": [workers["w5"], "wrong"]}, "blue")
        eventually(lambda: len(self.client("traffic")) == 4)
        background = self.client("stop")
        assert all(background["tenants"][k] for k in history)
        self.source_lifecycle(workers, history)
        report("scale_out", watch_size=len(scaled), stable_instances=len(red) + len(blue),
               red=sorted(workers), blue=sorted(regular), stale_snapshot_denied=True, **background)
        swapped = self.jobs["c2"].call("Replace")
        assert swapped["unchanged_links"] == 6
        for tenant, expected in history.items():
            assert self.use("c2", query, tenant) == expected
        report("policy_replaced", **swapped)
        for count in sizes or [64]:
            results, actual = self.measure("load", count)
            assert results["ok"] == results["acknowledged"] == count
            assert not results["errors"]
            if count >= 64:
                assert results["switched"] > 0 and len(results["ingress"]) == 4
            assert actual == dict(received=2 * count, answered=2 * count, echoes=0,
                                  attempts=count, committed=count)
        self.faults(workers, history)
        self.scale_in(workers, history)

    def source_lifecycle(self, workers, history):
        # Disturb only one replica. Business service handles and the
        # source at a sibling must remain live throughout the swap.
        n = "c2"
        edges = set(workers) | {"p1"}
        other = self.stats("c1")["applied"]
        sequence = [self.stats(n)["applied"]]
        def gone(state):
            status = self.stats(n)
            return status["discovery"] == state and status["member_count"] == status["ready"] == 0
        def resumed(source):
            sequence.append(self.wait_source(n, len(edges), source))
            self.wait_pool(n, edges, time.monotonic())
            assert self.targets(n, "red") == workers
            for tenant, events in history.items():
                assert self.use(n, {"Since": ["task", 0]}, tenant) == events
        assert self.inventory.call(["replay", n, True])
        eventually(lambda: gone("rejected"))
        assert "failure" in self.use(n, {"Direct": [workers["w1"], "stale"]})
        assert self.inventory.call(["replay", n, False])
        resumed("inventory.watch")
        assert self.jobs[n].call({"Discovery": None})
        eventually(lambda: gone("waiting"))
        assert not self.view(n)
        assert self.targets("c1", "red") == workers
        assert self.jobs[n].call({"Discovery": "list"})
        resumed("inventory.list")
        assert self.jobs[n].call({"Discovery": "watch"})
        resumed("inventory.watch")
        assert all(a < b for a, b in zip(sequence, sequence[1:]))
        assert self.stats("c1")["applied"] == other
        queries = self.inventory.call(["queries"])
        assert queries["c2.list"] and all(queries[k+".watch"] for k in self.jobs if k != "probe")
        report("discovery_replaced", node=n, revisions=sequence, queries=queries,
               stale_rejected=True, withdrawn=True, same_workers=True, same_application=True,
               sibling_stable=True, resumed_tenants=sorted(history))

    def faults(self, workers, history):
        # A slow load sample is not proof of withdrawal. An upper plugin
        # can wait for another view before it enters a business method.
        path = "/proxies/rpc_p1/toxics"
        prior = sum(self.stats(name)["waited"] for name in self.published)
        self.proxy(path, "POST", {"name": "slow", "type": "latency", "stream": "downstream",
                                  "attributes": {"latency": 850, "jitter": 0}})
        try:
            def gap():
                snapshot = self.use("c1", "Index")
                return snapshot.get("unconfirmed") == 1 and not snapshot["candidates"]
            eventually(gap)
            assert self.client("begin", "delayed", {"Since": ["task", 0]})
            eventually(lambda: sum(self.stats(n)["waited"] for n in self.published) > prior, seconds=4)
        finally:
            self.proxy(path + "/slow", "DELETE")
        assert self.client("finish", "delayed")["reply"] == history["red"]
        report("slow_probe", sample_ms=500, extra_latency_ms=850,
               unconfirmed=1, policy_waited=True, correct_history=True)

        # Partition the independent application plugin, with all hosts alive.
        self.toggle("rpc_p1", False)
        eventually(lambda: all(not self.view(name, query="Index") for name in self.published))
        assert "failure" in self.public({"Since": ["task", 0]})
        result = self.client("direct", 64)
        assert result["ok"] == 64
        self.toggle("rpc_p1", True)
        eventually(lambda: all(self.view(name, query="Index") for name in self.published))
        assert self.public({"Since": ["task", 0]}) == history["red"]
        report("isolated_policy", keyed_closed=True, direct=result, resumed=True)

        # The lost reply cannot justify a second attempt on another worker.
        first = self.public({"Start": ["pending", "open", "before"]})
        owner = first["source"]
        instance = workers[owner]
        before = {w: self.stats(w)["attempts"] for w in workers}
        self.start_watch("c1")
        message = {"Append": ["pending", "hold-1", "after"]}
        assert self.client("begin", "unknown", message)
        assert self.jobs[owner].call("AwaitWrite")
        self.toggle("rpc_" + owner, False)
        failed = self.client("finish", "unknown")
        assert "unknown" in failed["reply"]["failure"].lower(), failed
        assert instance not in self.watched("c1", set(workers.values()) - {instance})
        assert "failure" in self.use("c1", {"Direct": [instance, "unavailable"]})
        assert "failure" in self.use("c1", {"Since": ["pending", 0]})
        assert all(self.stats(k)["attempts"] == n + int(k == owner) for k, n in before.items())
        self.start_watch("c1")
        self.toggle("rpc_" + owner, True)
        assert instance in self.watched("c1", workers.values())
        eventually(lambda: all(instance in self.view(name) for name in self.published))
        events = self.public({"Since": ["pending", 0]})
        assert events[0] == first and len(events) == 2 and events[1]["message"] == "after"
        # This *explicit* retry is an application decision. The application
        # deduplicates the operation. Neither property belongs to discovery.
        assert self.public(message) == events[1]
        assert self.public({"Since": ["pending", 0]}) == events
        report("lost_reply", provider=owner, failure=failed["reply"]["failure"],
               automatic_replays=0, same_incarnation=True, app_records=len(events))

        prior = self.stats(owner)["cancelled"]
        assert self.client("begin", "drop", {"Append": ["pending", "hold-2", "drop"]})
        assert self.jobs[owner].call("AwaitWrite")
        assert self.client("disconnect", "drop")
        eventually(lambda: self.stats(owner)["cancelled"] == prior + 1)
        report("user_disconnect", provider=owner, cancelled_in_handler=True)

    def scale_in(self, workers, history):
        # Drop a controller during a live, authenticated stream. The next
        # controller resumes from a user cursor without the lost process.
        first = self.client("follow", "live", {"Since": ["task", 0]}, "c1")
        assert first["event"] == history["red"][0]
        self.remove("c1")
        assert self.client("eof", "live")
        eligible = sorted(n for n in self.apply() if n.startswith("c"))
        assert eligible == ["c2", "c3", "c4"]
        self.await_balancer(eligible)
        event = self.public({"Append": ["task", "after", "resume"]})
        assert event["source"] == first["event"]["source"] and event["cursor"] == 2
        resumed = self.client("follow", "next", {"Since": ["task", 1]})
        assert resumed["event"] == event and resumed["entry"] in eligible
        assert resumed["entry"] != first["entry"] and self.client("close", "next")
        report("ingress_resumed", revision=self.revision, eligible=eligible,
               entry=resumed["entry"], cursor=event["cursor"])
        history["red"].append(event)
        self.remove("c4")
        survivors = sorted(n for n in self.apply() if n.startswith("c"))
        assert survivors == ["c2", "c3"]
        self.await_balancer(survivors)
        # The previously chosen entry may itself have just been retired.
        # Re-read the same cursor against the current revision.
        final = self.client("follow", "final", {"Since": ["task", 1]})
        assert final["event"] == event and final["entry"] in survivors
        assert self.client("close", "final")
        report("ingress_failover", before=first["entry"], after=resumed["entry"],
               first_cursor=1, resumed_cursor=event["cursor"], controllers=len(survivors),
               revision=self.revision, final=final["entry"], final_cursor=final["event"]["cursor"])

        # Graceful drain, followed by abrupt loss before the host watch
        # publishes the next full list. Neither can trigger a fallback.
        self.start_watch("c3")
        assert self.jobs["w4"].call("Drain")
        closing = {workers["w4"]}
        drained = self.watched("c3", workers.values(), closing)
        assert drained[workers["w4"]]["draining"]
        assert "failure" in self.use("c2", {"Direct": [workers["w4"], "closed"]})
        self.start_watch("c3")
        self.remove("w5")
        remaining = set(workers.values()) - {workers["w5"]}
        assert workers["w5"] not in self.watched("c3", remaining, closing)
        assert "failure" in self.use("c3", {"Direct": [workers["w5"], "dead"]})
        self.remove("w4")
        self.apply()
        assert self.targets("c3", "red") == {k: v for k, v in workers.items() if k not in ("w4", "w5")}
        for tenant in ("red", "blue"):
            assert self.public({"Since": ["task", 0]}, tenant) == history[tenant]
        report("scale_in", workers=3, draining_rejected=True, loss_seen_before_snapshot=True,
               healthy_history=True)

        # Reuse the name and port with a fresh runtime ID and pinned
        # certificate. The app keeps its old pin. Recovery needs an explicit
        # product decision, so neither new instance nor sibling may execute.
        owner = history["red"][0]["source"]
        old = workers[owner]
        self.start_watch("c2")
        self.remove(owner)
        still_live = remaining - closing - {old}
        assert old not in self.watched("c2", still_live)
        self.pod(owner, replacing=True)
        self.start_watch("c2")
        self.apply()
        fresh = self.targets("c2", "red")[owner]
        assert fresh != old
        assert fresh in self.watched("c2", still_live | {fresh})
        assert self.use("c3", {"Owner": "task"}) == old
        assert "failure" in self.use("c2", {"Direct": [old, "stale"]})
        assert "failure" in self.public({"Append": ["task", "stale", "no"]})
        assert self.stats(owner)["attempts"] == 0
        assert self.use("c3", {"Direct": [fresh, "ok"]}) == owner + ":ok"
        report("reincarnated", provider=owner, new_identity=True, old_target_rejected=True,
               stale_writes=0, new_target_ok=True)

        self.remove("p1")
        self.apply()
        assert "failure" in self.public({"Start": ["no-index", "check", "no"]})
        final = self.client("direct", 64)
        assert final["ok"] == 64
        report("independent", index_nodes=0, **final)
        report("diagnostics", hosts={k: self.stats(k) for k in sorted(self.jobs) if k != "probe"})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("--load", nargs="+", type=int, default=[])
    parser.add_argument("--guests", nargs="+", choices="c1 c2 c3 c4 w1 w2 w3 w4 w5 p1".split(),
                        default=[], help="boot designated replicas with independent Linux kernels")
    parser.add_argument("--ingress-limit", type=int, metavar="COUNT",
                        help="limit concurrent upstream connections per HAProxy backend (default unrestricted)")
    parser.add_argument("--entry-width", type=int, default=32, metavar="COUNT",
                        help="concurrent requests per tenant at each entry plugin (default 32)")
    parser.add_argument("--index-width", type=int, metavar="COUNT",
                        help="separate per-tenant concurrency limit at each entry's index proxy")
    args = parser.parse_args()
    if args.index_width is not None and not 1 <= args.index_width <= 4096:
        parser.error("use an index channel width between 1 and 4096")
    if not 1 <= args.entry_width <= 4096:
        parser.error("use a plugin channel width between 1 and 4096")
    if args.ingress_limit is not None and not 8 <= args.ingress_limit <= 4096:
        parser.error("use 8 to 4096 connections per backend for the eight-slot scenario")
    if not __debug__:
        parser.error("checks require Python assertions")
    if any(n < 1 or n > 2000 for n in args.load) or len(set(args.load)) != len(args.load):
        parser.error("use distinct load sizes between 1 and 2000")
    with tempfile.TemporaryDirectory(prefix="routing-docker-") as tmp:
        lab = Lab(Path(tmp), args.test_binary.resolve(strict=True), args.guests, args.ingress_limit,
                  args.entry_width, args.index_width)
        try:
            lab.run(args.load)
        finally:
            lab.close()
    report("passed")


if __name__ == "__main__":
    main()
