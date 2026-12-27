"""Private test links. No TLS termination, service decoding or peer impersonation."""
import asyncio
from collections import Counter
from contextlib import contextmanager
import json
import time


REPLICA = ["--ignored", "--exact", "replica", "--nocapture"]
NODES = ("p1", "w1", "c1", "w2", "c2")


class Network:
    def __init__(self, binary, env, folder, record):
        self.binary, self.env, self.folder = binary, env, folder
        self.record = record
        self.nodes = {}
        self.boots = {}
        self.blocked = {}
        self.affected = Counter()

    @contextmanager
    def cut(self, *directions):
        before = self.affected.copy()
        start = time.monotonic()
        for pair in directions:
            if pair in self.blocked:
                raise ValueError(f"already down: {pair}")
            self.blocked[pair] = asyncio.Event()
        try:
            yield
        finally:
            notes = {}
            for pair in directions:
                self.blocked.pop(pair).set()
                notes["->".join(pair)] = self.affected[pair] - before[pair]
            self.record("link restored", seconds=round(time.monotonic() - start, 3),
                        affected_bytes=notes)
        if not all(notes.values()):
            raise AssertionError(f"did not intercept traffic on every injected link: {notes}")

    async def receive(self, name):
        async for line in self.nodes[name].stdout:
            if line.startswith(b"@"):
                return json.loads(line[1:])
            info = line.decode(errors="replace").strip()
            if info.startswith("BOOT "):
                _, boot, kernel, cpus = info.split()
                self.boots[name] = (boot, kernel, int(cpus))
            elif info and info != "running 1 test":
                print(f"{name}: {info}", flush=True)
        raise RuntimeError(f"{name} closed its control channel")

    async def command(self, name, frame):
        wire = self.nodes[name].stdin
        wire.write(json.dumps(frame, separators=(",", ":")).encode() + b"\n")
        await wire.drain()
        return await asyncio.wait_for(self.receive(name), 30)

    async def kill(self, name):
        child = self.nodes.pop(name)
        if child.returncode is None:
            child.kill()
        await child.wait()

    async def close(self):
        await asyncio.gather(*(self.kill(n) for n in list(self.nodes)))


class DiscoveryReplies(asyncio.DatagramProtocol):
    """Forward one inventory client's UDP traffic. Never inspect or forge a reply."""

    def __init__(self, endpoint):
        host, port = endpoint.rsplit(":", 1)
        self.registry = (host, int(port))
        self.client = None
        self.loss = 0
        self.dropped = 0
        self.forwarded = 0

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, packet, src):
        if src == self.registry and self.client:
            if self.loss:
                self.dropped += 1
                if self.loss > 0:
                    self.loss -= 1
                return
            self.forwarded += 1
            self.transport.sendto(packet, self.client)
        elif self.client in (None, src):
            self.client = src
            self.transport.sendto(packet, self.registry)

    async def start(self):
        await asyncio.get_running_loop().create_datagram_endpoint(
            lambda: self, local_addr=("127.0.0.1", 0))
        host, port = self.transport.get_extra_info("sockname")
        return f"{host}:{port}"

    def close(self):
        self.transport.close()


class Loopback(Network):
    """Pause encrypted bytes in one direction. TCP stays open until a peer closes."""
    replicas = NODES
    timeout_ms = 1200

    def __init__(self, *args):
        super().__init__(*args)
        self.destinations = {}
        self.servers = {}
        self.tasks = set()
        self.forwarded = Counter()

    async def prepare(self):
        providers = [n for n in self.replicas if n.startswith("w")]
        for src in self.replicas[1:]:
            targets = ["p1", *providers] if src.startswith("c") else ["p1"]
            for dst in targets:
                def accept(reader, writer, pair=(src, dst)):
                    task = asyncio.create_task(self.join(pair, reader, writer))
                    self.tasks.add(task)
                    task.add_done_callback(self.tasks.discard)
                self.servers[src, dst] = await asyncio.start_server(accept, "127.0.0.1", 0)

    def address(self, src, dst):
        return f"127.0.0.1:{self.servers[src, dst].sockets[0].getsockname()[1]}"

    async def forward(self, pair, reader, writer):
        while data := await reader.read(65536):
            if gate := self.blocked.get(pair):
                self.affected[pair] += len(data)
                await gate.wait()
            writer.write(data)
            await writer.drain()
            self.forwarded[pair] += len(data)

    async def round_trip(self, src, dst):
        # The control socket serializes commands, including status. Observe
        # the ciphertext externally while the original command is pending.
        # One keepalive here is only 43 bytes in each direction. Ignore
        # small bursts. This is a trigger, never evidence of a probe: the
        # caller must also check the actual probe and failure counters.
        pairs = ((src, dst), (dst, src))
        prior = [self.forwarded[p] for p in pairs]
        async with asyncio.timeout(3):
            while any(self.forwarded[p] - n < 128 for p, n in zip(pairs, prior)):
                await asyncio.sleep(.005)
        return [self.forwarded[p] - n for p, n in zip(pairs, prior)]

    async def join(self, pair, reader, writer):
        remote = None
        tasks = []
        try:
            port = self.destinations.get(pair[1])
            if not port:
                return
            reply, remote = await asyncio.open_connection("127.0.0.1", port)
            tasks = [asyncio.create_task(self.forward(pair, reader, remote)),
                     asyncio.create_task(self.forward(pair[::-1], reply, writer))]
            await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        except OSError:
            pass  # The backing process was killed during connect.
        finally:
            writer.close()
            if remote:
                remote.close()
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    async def start(self, name):
        env = dict(self.env, PROFILE_NODE=name, PROFILE_INVENTORY="null",
                   PROFILE_STORE=str(self.folder / "volume"), PROFILE_TIMEOUT_MS=str(self.timeout_ms),
                   PROFILE_LISTEN="127.0.0.1:0",
                   PROFILE_DIRECTORY="" if name == "p1" else self.address(name, "p1"))
        child = await asyncio.create_subprocess_exec(
            self.binary, *REPLICA, env=env,
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
        self.nodes[name] = child
        address = await asyncio.wait_for(self.receive(name), 15)
        self.destinations[name] = int(address.split(":")[1])
        self.record("ready", node=name, pid=child.pid, address=address)

    async def kill(self, name):
        self.destinations.pop(name, None)
        await super().kill(name)

    async def close(self):
        for server in self.servers.values():
            server.close()
        await super().close()
        for task in self.tasks:
            task.cancel()
        await asyncio.gather(*self.tasks, return_exceptions=True)
        for server in self.servers.values():
            await server.wait_closed()
