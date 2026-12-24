"""AIOS/1 asyncio service endpoint. Requires Python 3.11+ and no packages.

The deploying host owns authentication (private pipes or pre-authenticated
streams). Only explicitly registered factories can be selected. A handler
receives a per-call ctx, plus its declared positional arguments.
"""
import asyncio
import json
import os
import struct
import sys
import time
from dataclasses import dataclass, field
from typing import Callable

HELLO, CATALOG, DESIRED, ACK, REQUEST, RESPONSE, CANCEL, NOTIFY, PING, PONG, FINISH = range(1, 12)
HEADER = struct.Struct(">BQQ")
PREFIX = struct.Struct(">I")
MAX_FRAME, MAX_PENDING, MAX_BYTES = 1 << 20, 1024, 8 << 20


def check(ok):
    if not ok:
        raise ValueError("invalid AIOS bridge message")


def identifier(s):
    return isinstance(s, str) and 0 < len(s.encode()) <= 192 and s == s.strip() and s.isprintable()


def encode(obj):
    return json.dumps(obj, separators=(",", ":"), allow_nan=False, sort_keys=True).encode()


@dataclass(frozen=True)
class Service:
    key: str
    methods: dict[str, int]
    version: str = "1.0"
    name: str | None = None

    def __post_init__(self):
        major, minor = map(int, self.version.split("."))
        check(identifier(self.key) and (self.name is None or identifier(self.name))
              and 0 <= min(major, minor) <= max(major, minor) <= 65535
              and self.version == f"{major}.{minor}" and self.methods
              and all(identifier(k) and 0 <= n <= 255 for k, n in self.methods.items()))

    @property
    def address(self):
        return self.key, self.name, int(self.version.split(".")[0])

    def matches(self, offer):
        return (offer and offer["minor"] >= int(self.version.split(".")[1])
                and all(offer["methods"].get(m) == n for m, n in self.methods.items()))


@dataclass(frozen=True)
class Plugin:
    provide: Service
    activate: Callable  # Synchronous factory. Raise to reject an invalid config.
    inject: tuple[Service, ...] = ()


@dataclass
class _Instance:
    identity: tuple
    plugin: Plugin
    target: object
    offer: dict
    refs: int = 0
    retired: bool = False
    disposed: bool = False

    def close_if_idle(self):
        if self.retired and not self.refs and not self.disposed:
            self.disposed = True
            close = getattr(self.target, "close", None)
            if close:
                close()


class Ctx:
    def __init__(self, runtime, instance, request):
        self._runtime = runtime
        self._instance = instance
        self._request = request
        self._open = True

    async def call(self, key, method, *args, name=None):
        if not self._open:
            raise RuntimeError("call ended")
        for spec, lease in zip(self._instance.plugin.inject, self._instance.identity[1]):
            if (key, name, len(args)) == (spec.key, spec.name, spec.methods.get(method)):
                return await self._runtime.callback(self._request, spec, lease, method, args)
        raise PermissionError("undeclared dependency or method")


class _Runtime:
    def __init__(self, plugins, node, peer, scope):
        check(identifier(node) and identifier(peer) and node != peer and identifier(scope))
        check(all(identifier(name) for name in plugins))
        check(len(set(p.provide.address for p in plugins.values())) == len(plugins))
        self.plugins, self.node, self.peer, self.scope = plugins, node, peer, scope
        self.local = dict(protocolVersion="0.1", source=node, scopeId=scope, revision=1)
        self.limit = MAX_FRAME
        self.catalog = self.receive = self.desired = self.confirmed = self.high = 0
        self.issued = self.lease = self.serial = self.used = self.queued = 0
        self.pending, self.running, self.offers, self.active, self.rows = {}, {}, {}, {}, {}
        self.waiting = []
        self.outgoing = asyncio.Queue(MAX_PENDING * 2 + 16)
        self.closed = False

    def send(self, tag, serial, lease=0, data=None):
        if self.closed:
            raise ConnectionError("closed")
        payload = b"" if data is None else encode(data)
        n = HEADER.size + len(payload)
        if n > self.limit or self.queued + n > MAX_BYTES:
            raise OverflowError("bridge frame or buffer limit")
        self.outgoing.put_nowait(PREFIX.pack(n) + HEADER.pack(tag, serial, lease) + payload)
        self.queued += n

    async def write(self, writer):
        while True:
            frame = await self.outgoing.get()
            writer.write(frame)
            await writer.drain()
            self.queued -= len(frame) - 4
            if frame[4] == FINISH:
                return

    def advertise(self):
        self.catalog += 1
        self.send(CATALOG, self.catalog, data=dict(
            plugins=sorted(self.plugins), topics=[], services=[i.offer for i in self.active.values()]))

    def select(self, rows):
        check(isinstance(rows, dict) and rows.keys() <= self.plugins.keys())
        updated, staged, waiting = {}, [], []
        try:
            for alias, config in rows.items():
                plugin = self.plugins[alias]
                offers = [self.offers.get(s.address) for s in plugin.inject]
                if not all(s.matches(o) for s, o in zip(plugin.inject, offers)):
                    waiting.append(alias)
                    continue
                identity = (encode(config), tuple(o["lease"] for o in offers))
                old = self.active.get(alias)
                if old and old.identity == identity:
                    updated[alias] = old
                    continue
                spec = plugin.provide
                key, name, major = spec.address
                self.lease += 1
                offer = dict(key=dict(service=key, name=name, major=major),
                             minor=int(spec.version.split(".")[1]), methods=spec.methods,
                             lease=self.lease, path=[self.node])
                instance = _Instance(identity, plugin, plugin.activate(json.loads(identity[0])), offer)
                staged.append(instance)
                check(all(callable(getattr(instance.target, m, None)) for m in spec.methods))
                updated[alias] = instance
        except Exception:
            for i in staged:
                i.retired = True
                i.close_if_idle()
            raise
        previous = self.active
        self.rows, self.waiting, self.active = rows, waiting, updated
        if staged or len(previous) != len(updated):
            self.advertise()
        for alias, i in previous.items():
            if updated.get(alias) is not i:
                i.retired = True
                i.close_if_idle()

    def control(self, tag, seq, data):
        if tag == CATALOG:
            if seq <= self.receive:
                return
            available, leases = {}, set()
            for o in data["services"]:
                lease, key, path = o["lease"], o["key"], o["path"]
                address = key["service"], key.get("name"), key["major"]
                check(address not in available and lease not in leases and lease > 0
                      and (lease > self.high or self.offers.get(address) == o)
                      and 1 <= len(path) <= 8 and path[-1] == self.peer
                      and self.node not in path and len(path) == len(set(path)))
                available[address] = o
                leases.add(lease)
            self.offers, self.high = available, max(leases | {self.high})
            if not self.receive:
                self.send(DESIRED, 1, data={})
            self.receive = seq
            waiting = self.waiting
            self.select(self.rows)
            if self.confirmed and self.waiting != waiting:
                self.send(ACK, self.confirmed, data=dict(accepted=True, waiting=self.waiting))
        elif tag == DESIRED:
            check(self.receive and seq > self.desired)
            self.desired = seq
            before = self.active
            try:
                self.select(data)
            except Exception:
                if before is not self.active:
                    raise
                self.send(ACK, seq, data=dict(accepted=False, waiting=[]))
            else:
                self.confirmed = seq
                self.send(ACK, seq, data=dict(accepted=True, waiting=self.waiting))
        else:
            check(tag == ACK and seq == 1 and data == dict(accepted=True, waiting=[]))

    async def callback(self, parent, spec, lease, method, args):
        if len(self.pending) >= MAX_PENDING:
            raise OverflowError("too many callbacks")
        self.serial += 1
        n = self.serial
        rid = f"py.{n}"
        if rid == parent["requestId"]:
            rid += ".child"
        base = dict(self.local, requestId=rid, version=spec.version)
        msg = dict(base, kind="request", key=spec.key, method=method,
                   parentRequestId=parent["requestId"],
                   payload=None if not args else args[0] if len(args) == 1 else args)
        if spec.name is not None:
            msg["name"] = spec.name
        if "deadline" in parent:
            msg["deadline"] = parent["deadline"]
        future = asyncio.get_running_loop().create_future()
        self.send(REQUEST, n, lease, msg)
        self.pending[rid] = n, lease, spec.version, future
        try:
            answer = await asyncio.wait_for(future, 30)
            if answer["status"] != "ok":
                raise RuntimeError(answer["error"]["code"])
            return answer["payload"]
        except (TimeoutError, asyncio.CancelledError):
            if not self.closed:
                self.send(CANCEL, n, lease, dict(base, kind="cancel"))
            raise
        finally:
            del self.pending[rid]

    def respond(self, n, lease, msg, payload=None, error=None, started=False):
        if self.closed:
            return
        res = dict(self.local, kind="response", requestId=msg["requestId"], version=msg["version"])
        if not error:
            try:
                self.send(RESPONSE, n, lease, dict(res, status="ok", payload=payload))
                return
            except (ValueError, TypeError, OverflowError):
                error = "invalid_result"
        self.send(RESPONSE, n, lease, dict(res, status="error", error=dict(
            code=error, message=error, started=started, stage="execution" if started else "admission")))

    async def execute(self, i, n, lease, msg, args):
        ctx = Ctx(self, i, msg)
        try:
            deadline = msg.get("deadline")
            remaining = (deadline / 1000 - time.time()) if deadline is not None else 30
            if remaining <= 0:
                return self.respond(n, lease, msg, error="deadline")
            async with asyncio.timeout(min(30, remaining)):
                result = await getattr(i.target, msg["method"])(ctx, *args)
        except asyncio.CancelledError:
            self.respond(n, lease, msg, error="cancelled", started=True)
        except Exception:
            self.respond(n, lease, msg, error="execution", started=True)
        else:
            self.respond(n, lease, msg, result, started=True)
        finally:
            ctx._open = False

    def service(self, group, tag, seq, lease, msg, size):
        check(all(msg.get(k) == v for k, v in self.remote.items()) and lease > 0
              and msg["kind"] == {REQUEST: "request", RESPONSE: "response", CANCEL: "cancel"}[tag])
        rid, version = msg["requestId"], msg["version"]
        check(identifier(rid))
        if tag != REQUEST:
            job = (self.pending if tag == RESPONSE else self.running).get(rid)
            if job:
                check(job[:3] == (seq, lease, version))
                future = job[-1]
                if not future.done():
                    if tag == RESPONSE:
                        future.set_result(msg)
                    else:
                        future.cancel()
            return
        check(seq > self.issued and rid not in self.running)
        self.issued = seq
        target = next((i for i in self.active.values() if i.offer["lease"] == lease), None)
        if not target:
            return self.respond(seq, lease, msg, error="revoked")
        spec = target.plugin.provide
        arity = spec.methods.get(msg["method"])
        major, minor = map(int, version.split("."))
        if ((msg["key"], msg.get("name"), major) != spec.address or arity is None
                or minor > target.offer["minor"]):
            return self.respond(seq, lease, msg, error="revoked")
        payload = msg["payload"]
        args = [] if arity == 0 else [payload] if arity == 1 else payload
        if not isinstance(args, list) or len(args) != arity or (not arity and payload is not None):
            return self.respond(seq, lease, msg, error="invalid_arguments")
        if len(self.running) >= MAX_PENDING or self.used + size > MAX_BYTES:
            return self.respond(seq, lease, msg, error="queue_full")
        self.used += size
        target.refs += 1
        task = group.create_task(self.execute(target, seq, lease, msg, args))
        self.running[rid] = seq, lease, version, task

        def done(future):
            del self.running[rid]
            self.used -= size
            target.refs -= 1
            target.close_if_idle()
            if future.cancelled():
                self.respond(seq, lease, msg, error="cancelled")

        task.add_done_callback(done)

    async def read(self, reader, group):
        while True:
            prefix = await reader.readexactly(4)
            size, = PREFIX.unpack(prefix)
            check(HEADER.size <= size <= (self.limit if hasattr(self, "remote") else 4096))
            frame = await reader.readexactly(size)
            tag, seq, lease = HEADER.unpack_from(frame)
            check((tag in (REQUEST, RESPONSE, CANCEL)) == (lease != 0))
            raw = frame[HEADER.size:]
            if tag == HELLO:
                check(not hasattr(self, "remote") and not seq)
                hello = json.loads(raw)
                check(hello["sender"] == self.peer and hello["recipient"] == self.node
                      and hello["protocol"] == "aios-bridge/1" and hello["epoch"] > 0
                      and identifier(hello["scope"]) and hello["maxFrame"] >= 1024)
                self.remote = dict(protocolVersion="0.1", source=self.peer,
                                   scopeId=hello["scope"], revision=hello["epoch"])
                self.limit = min(self.limit, hello["maxFrame"])
                self.advertise()
                continue
            check(hasattr(self, "remote") and seq > 0)
            if tag == FINISH:
                check(not raw and seq == 1)
                self.send(FINISH, 1)
                self.closed = True
                for *_, task in list(self.running.values()):
                    task.cancel()
                return
            if tag == PING:
                check(not raw)
                self.send(PONG, seq)
            elif tag in (REQUEST, RESPONSE, CANCEL):
                self.service(group, tag, seq, lease, json.loads(raw), size)
            else:
                self.control(tag, seq, json.loads(raw))

    async def run(self, reader, writer):
        self.send(HELLO, 0, data=dict(protocol="aios-bridge/1", sender=self.node, recipient=self.peer,
                                     scope=self.scope, epoch=1, maxFrame=self.limit))
        try:
            async with asyncio.TaskGroup() as group:
                group.create_task(self.write(writer))
                await self.read(reader, group)
        finally:
            self.closed = True
            for i in self.active.values():
                i.retired = True
                i.close_if_idle()


async def serve(reader, writer, plugins, *, node, peer, scope):
    """One authenticated StreamReader/StreamWriter pair, owned by the caller."""
    await _Runtime(plugins, node, peer, scope).run(reader, writer)


async def stdio(plugins):
    """Entrypoint for aios-bridge/spawn. stdout is reserved for protocol traffic."""
    loop = asyncio.get_running_loop()
    reader = asyncio.StreamReader()
    await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer)
    transport, protocol = await loop.connect_write_pipe(asyncio.streams.FlowControlMixin, sys.stdout.buffer)
    writer = asyncio.StreamWriter(transport, protocol, None, loop)
    try:
        await serve(reader, writer, plugins, node=os.environ["AIOS_BRIDGE_ID"],
                    peer=os.environ["AIOS_BRIDGE_PEER"], scope=os.environ["AIOS_BRIDGE_SCOPE"])
    finally:
        writer.close()
