"""bridge/1 asyncio service and event endpoint. Requires Python 3.11+.

The deploying host owns authentication (private pipes or pre-authenticated
streams). Only explicitly registered factories can be selected. A handler
receives a per-call ctx, plus its declared positional arguments.
Event handlers receive the same ctx and the event payload. Waterfall handlers
also receive an asynchronous one-shot continuation. Emit and bail handlers
are synchronous. Await ctx.bail() to make a remote synchronous decision.
"""
import asyncio
import inspect
import json
import os
import re
import struct
import sys
import time
from dataclasses import dataclass, field
from typing import Callable

HELLO, CATALOG, DESIRED, ACK, REQUEST, RESPONSE, CANCEL, NOTIFY, PING, PONG, FINISH = range(1, 12)
HEADER = struct.Struct(">BQQ")
PREFIX = struct.Struct(">I")
MAX_FRAME, MAX_PENDING, MAX_BYTES = 1 << 20, 1024, 8 << 20
INBOX, EVENT_SERVICE = (1 << 64) - 1, "bridge.inbox"
EVENT_MODES = ("emit", "parallel", "serial", "bail", "waterfall")
PATHS = dict(name="bridge.paths", mode="emit", major=1, minor=0)


def check(ok):
    if not ok:
        raise ValueError("invalid bridge message")


def identifier(s):
    return isinstance(s, str) and 0 < len(s.encode()) <= 192 and s == s.strip() and s.isprintable()


def encode(obj):
    return json.dumps(obj, separators=(",", ":"), allow_nan=False, sort_keys=True).encode()


class ApplicationError(Exception):
    """A deliberately public business failure, safe to return across a link."""

    def __init__(self, name, code, message, data=None):
        super().__init__(message)
        self.name, self.code, self.message, self.data = name, code, message, data

    def _wire(self):
        try:
            fields = dict(name=self.name, code=self.code, message=self.message, data=self.data)
            if not all(isinstance(v, str) and re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", v)
                       for v in (self.name, self.code)):
                return None
            if not isinstance(self.message, str) or not self.message.strip():
                return None
            raw = json.dumps(fields, separators=(",", ":"), allow_nan=False, ensure_ascii=False)
            return raw if len(raw.encode()) <= 8192 else None
        except (ValueError, TypeError, OverflowError, RecursionError):
            return None

    @staticmethod
    def _from(failure):
        if (failure.get("code") != "application_error" or failure.get("started") is not True
                or failure.get("stage") != "execution"):
            return None
        try:
            raw = failure.get("message")
            if not isinstance(raw, str) or len(raw.encode()) > 8192:
                return None
            fields = json.loads(raw)
            if not isinstance(fields, dict) or set(fields) != {"name", "code", "message", "data"}:
                return None
            error = ApplicationError(**fields)
            return error if error._wire() is not None else None
        except (ValueError, TypeError, OverflowError, RecursionError):
            return None


def version_parts(version):
    check(isinstance(version, str) and len(version) <= 11)
    major, minor = map(int, version.split("."))
    check(0 <= major <= 65535 and 0 <= minor <= 65535 and version == f"{major}.{minor}")
    return major, minor


@dataclass(frozen=True)
class Event:
    name: str
    mode: str
    version: str = "1.0"

    def __post_init__(self):
        check(identifier(self.name) and not self.name.startswith("internal/")
              and self.name != PATHS["name"] and self.mode in EVENT_MODES)
        version_parts(self.version)

    @classmethod
    def from_offer(cls, offer):
        check(offer.keys() == {"name", "mode", "major", "minor"}
              and type(offer["major"]) is int and type(offer["minor"]) is int)
        return cls(offer["name"], offer["mode"], f'{offer["major"]}.{offer["minor"]}')

    def offer(self):
        major, minor = version_parts(self.version)
        return dict(name=self.name, mode=self.mode, major=major, minor=minor)

    def accepts(self, subject):
        supported_major, supported_minor = version_parts(self.version)
        major, minor = version_parts(subject.version)
        return ((self.name, self.mode, supported_major) == (subject.name, subject.mode, major)
                and supported_minor >= minor)


@dataclass(frozen=True)
class Stop:
    """A serial/bail decision. Returning None continues to the next listener."""
    value: object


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


REFERENCE_GRANT = Service("bridge.references", dict(invoke=2, reserve=1, claim=1, release=1))
_REFERENCE_OFFER = Service(REFERENCE_GRANT.key, dict(REFERENCE_GRANT.methods, retain=1, reap_reservation=1))


@dataclass(frozen=True)
class Plugin:
    provide: Service | None
    activate: Callable  # Synchronous factory. Raise to reject an invalid config.
    inject: tuple[Service, ...] = ()
    send_events: tuple[Event, ...] = ()
    receive_events: dict[Event, str] = field(default_factory=dict)
    reference_capacity: int = 0  # opt in to the extra service on this activation

    def __post_init__(self):
        check(type(self.reference_capacity) is int and 0 <= self.reference_capacity <= 65536)

    def exports(self):
        if self.provide is not None:
            yield self.provide
        if self.reference_capacity:
            yield _REFERENCE_OFFER


@dataclass
class _Instance:
    identity: tuple
    plugin: Plugin
    target: object
    offers: dict[int, tuple[Service, dict]]
    publisher: object | None = None
    refs: int = 0
    retired: bool = False
    disposed: bool = False

    def retire(self):
        self.retired = True
        if self.publisher is not None:
            self.publisher.close()
        self.close_if_idle()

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

    @property
    def publisher(self):
        if not self._open or self._instance.publisher is None:
            raise PermissionError("reference publication not available")
        return self._instance.publisher

    async def call(self, key, method, *args, name=None):
        if not self._open:
            raise RuntimeError("call ended")
        if self._request is None:
            raise RuntimeError("an emit listener has no call context")
        for spec, lease in zip(self._instance.plugin.inject, self._instance.identity[1]):
            if (key, name, len(args)) == (spec.key, spec.name, spec.methods.get(method)):
                return await self._runtime.callback(self._request, spec, lease, method, args)
        raise PermissionError("undeclared dependency or method")

    def _event(self, event, mode):
        if not self._open:
            raise RuntimeError("call ended")
        if not isinstance(event, Event) or event.mode != mode or event not in self._instance.plugin.send_events:
            raise PermissionError("undeclared event or mode")
        return self._runtime.events.routes.get(event, ())

    def emit(self, event, payload):
        for route in self._event(event, "emit"):
            self._runtime.events.emit(event, payload, route)

    async def parallel(self, event, payload):
        routes = self._event(event, "parallel")
        results = await asyncio.gather(*(
            self._runtime.events.deliver(self._request, event, payload, route) for route in routes
        ), return_exceptions=True)
        for result in results:
            if isinstance(result, BaseException):
                raise result

    async def serial(self, event, payload):
        return await self._decision(event, payload, "serial")

    async def bail(self, event, payload):
        return await self._decision(event, payload, "bail")

    async def _decision(self, event, payload, mode):
        for route in self._event(event, mode):
            reply = await self._runtime.events.deliver(self._request, event, payload, route)
            if reply != {"action": "continue"}:
                check(isinstance(reply, dict) and reply.keys() == {"action", "value"}
                      and reply["action"] == "stop")
                return Stop(reply["value"])
        return None

    async def waterfall(self, event, payload, next_step):
        async def chain(routes):
            if not routes:
                return await next_step()
            return await self._runtime.events.deliver(
                self._request, event, payload, routes[0], lambda: chain(routes[1:]))

        return await chain(self._event(event, "waterfall"))


@dataclass
class _Step:
    next_step: Callable
    parent: str | None = None
    task: asyncio.Task | None = None


class _Events:
    def __init__(self, runtime):
        self.runtime = runtime
        self.sent = self.received = self.ticket = 0
        self.grants, self.routes, self.steps = {}, {}, {}
        self.send = set()
        for plugin in runtime.plugins.values():
            sends = {event.name: event for event in plugin.send_events}
            check(len(sends) == len(plugin.send_events)
                  and all(spec is None or spec.key != EVENT_SERVICE for spec in (plugin.provide, *plugin.inject)))
            self.send.update(sends.values())
            for event, method in plugin.receive_events.items():
                check(event.name not in self.grants and identifier(method)
                      and sends.get(event.name, event) == event)
                self.grants[event.name] = event

    def advertised(self):
        topics = [event.offer() for i in self.runtime.active.values() for event in i.plugin.receive_events]
        if self.grants or self.send:
            topics.append(PATHS)
        return topics

    def catalog(self, topics, listeners):
        if not self.send and not self.grants:
            return
        peer, local = self.runtime.peer, self.runtime.node
        advertised, paths = {}, set()
        check(isinstance(topics, list) and len(topics) <= 4096
              and isinstance(listeners, list) and len(listeners) <= 4096)
        for item in topics:
            check(item["name"] not in advertised)
            if item["name"] == PATHS["name"]:
                check(item == PATHS)
                advertised[item["name"]] = None
            else:
                advertised[item["name"]] = Event.from_offer(item)
        check(not listeners or PATHS["name"] in advertised)
        for item in listeners:
            path, topic = item["path"], Event.from_offer(item["topic"])
            check(isinstance(path, list) and 2 <= len(path) <= 8 and all(map(identifier, path))
                  and len(set(path)) == len(path) and path[-1] == peer and local not in path)
            paths.add((topic, tuple(path)))
        paths.update((topic, (peer,)) for topic in advertised.values() if topic)
        ordered = sorted(paths, key=lambda item: (len(item[1]), item[1]))
        routes = {}
        for event in self.send:
            origins = {}
            for topic, path in ordered:
                if topic.accepts(event):
                    origins.setdefault(path[0], path[:-1])
            routes[event] = tuple(origins.values())
        self.routes = routes

    def owner(self, msg, notification):
        check(isinstance(msg, dict) and all(msg.get(k) == v for k, v in self.runtime.remote.items())
              and "payload" in msg and msg.get("route", []) == [])
        if msg.get("kind") == "event":
            check(notification == ("sequence" in msg))
            event = Event(msg["topic"], "emit" if notification else "parallel", msg["version"])
        else:
            check(not notification and msg.get("kind") == "hook"
                  and msg["phase"] in ("serial", "bail", "waterfall") and identifier(msg["requestId"]))
            event = Event(msg["hook"], msg["phase"], msg["version"])
        grant = self.grants.get(event.name)
        if grant is None or not grant.accepts(event):
            raise PermissionError("ungranted event")
        for instance in self.runtime.active.values():
            method = instance.plugin.receive_events.get(grant)
            if method is not None:
                return event, instance, getattr(instance.target, method)
        return event, None, None

    def message(self, event, payload, route):
        msg = dict(self.runtime.local, version=event.version, payload=payload)
        if route:
            msg["route"] = route
        if event.mode in ("emit", "parallel"):
            return dict(msg, kind="event", topic=event.name)
        self.ticket += 1
        return dict(msg, kind="hook", hook=event.name, phase=event.mode,
                    requestId=f"py-event.{self.ticket}")

    def emit(self, event, payload, route):
        sequence = self.sent + 1
        message = dict(self.message(event, payload, route), sequence=sequence)
        self.runtime.send(NOTIFY, sequence, data=message)
        self.sent = sequence

    def notify(self, sequence, message):
        check(sequence == self.received + 1 and message.get("sequence") == sequence)
        _, instance, handler = self.owner(message, True)
        self.received = sequence
        if handler is None:
            return
        ctx = Ctx(self.runtime, instance, None)
        try:
            self.sync_result(handler(ctx, message["payload"]))
        finally:
            ctx._open = False

    @staticmethod
    def sync_result(value):
        if inspect.iscoroutine(value):
            value.close()
        check(not inspect.isawaitable(value))
        return value

    async def receive(self, event, handler, ctx, message):
        args = [ctx, message["payload"]]
        if event.mode == "waterfall":
            used = False

            async def next_step():
                nonlocal used
                if used or not ctx._open:
                    raise RuntimeError("continuation already used or closed")
                used = True
                return await self.runtime.request(ctx._request, EVENT_SERVICE, "1.0", INBOX,
                                                  "proceed", message["requestId"], self.runtime.node)

            args.append(next_step)
        value = handler(*args)
        if event.mode == "bail":
            value = self.sync_result(value)
        elif inspect.isawaitable(value):
            value = await value
        if event.mode in ("serial", "bail"):
            check(value is None or isinstance(value, Stop))
            return dict(action="continue") if value is None else dict(action="stop", value=value.value)
        return value if event.mode == "waterfall" else None

    async def deliver(self, parent, event, payload, route, next_step=None):
        message = self.message(event, payload, route)
        if next_step is None:
            return await self.runtime.request(parent, EVENT_SERVICE, "1.0", INBOX,
                                              "deliver", message, self.runtime.node)
        step = _Step(next_step)
        ticket = message["requestId"]
        self.steps[ticket] = step
        try:
            return await self.runtime.request(parent, EVENT_SERVICE, "1.0", INBOX, "deliver",
                                              message, self.runtime.node, step=step)
        finally:
            del self.steps[ticket]
            if step.task is not None and not step.task.done():
                step.task.cancel()


class _Runtime:
    def __init__(self, plugins, node, peer, scope):
        check(identifier(node) and identifier(peer) and node != peer and identifier(scope))
        check(all(identifier(name) for name in plugins))
        services = [s.address for p in plugins.values() for s in p.exports()]
        check(len(set(services)) == len(services))
        self.plugins, self.node, self.peer, self.scope = plugins, node, peer, scope
        self.local = dict(protocolVersion="0.1", source=node, scopeId=scope, revision=1)
        self.limit = MAX_FRAME
        self.catalog = self.receive = self.desired = self.confirmed = self.high = 0
        self.issued = self.lease = self.serial = self.used = self.queued = 0
        self.pending, self.running, self.offers, self.active, self.rows = {}, {}, {}, {}, {}
        self.waiting = []
        self.outgoing = asyncio.Queue(MAX_PENDING * 2 + 16)
        self.closed = False
        self.events = _Events(self)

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
            plugins=sorted(self.plugins), topics=self.events.advertised(),
            services=[o for i in self.active.values() for _, o in i.offers.values()]))

    def offer(self, spec):
        key, name, major = spec.address
        self.lease += 1
        check(self.lease < INBOX)
        return dict(key=dict(service=key, name=name, major=major),
                    minor=int(spec.version.split(".")[1]), methods=spec.methods,
                    lease=self.lease, path=[self.node])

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
                exports = {}
                for service in plugin.exports():
                    offer = self.offer(service)
                    exports[offer["lease"]] = service, offer
                instance = _Instance(identity, plugin, plugin.activate(json.loads(identity[0])), exports)
                staged.append(instance)
                if plugin.reference_capacity:
                    from references import Publisher
                    instance.publisher = Publisher(plugin.reference_capacity, self.limit)
                required = set(plugin.receive_events.values())
                if spec is not None:
                    required.update(spec.methods)
                check(all(callable(getattr(instance.target, m, None)) for m in required))
                updated[alias] = instance
        except Exception:
            for i in staged:
                i.retire()
            raise
        previous = self.active
        self.rows, self.waiting, self.active = rows, waiting, updated
        if staged or len(previous) != len(updated):
            self.advertise()
        for alias, i in previous.items():
            if updated.get(alias) is not i:
                i.retire()

    def control(self, tag, seq, data):
        if tag == CATALOG:
            if seq <= self.receive:
                return
            available, leases = {}, set()
            for o in data["services"]:
                lease, key, path = o["lease"], o["key"], o["path"]
                address = key["service"], key.get("name"), key["major"]
                check(address not in available and lease not in leases and 0 < lease < INBOX
                      and address[0] != EVENT_SERVICE
                      and (lease > self.high or self.offers.get(address) == o)
                      and 1 <= len(path) <= 8 and path[-1] == self.peer
                      and self.node not in path and len(path) == len(set(path)))
                available[address] = o
                leases.add(lease)
            self.events.catalog(data.get("topics", []), data.get("listeners", []))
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
        payload = None if not args else args[0] if len(args) == 1 else args
        return await self.request(parent, spec.key, spec.version, lease, method, payload, spec.name)

    async def request(self, parent, key, version, lease, method, payload, name=None, *, step=None):
        if len(self.pending) >= MAX_PENDING:
            raise OverflowError("too many callbacks")
        self.serial += 1
        n = self.serial
        rid = f"py.{n}"
        if parent is not None and rid == parent["requestId"]:
            rid += ".child"
        base = dict(self.local, requestId=rid, version=version)
        msg = dict(base, kind="request", key=key, method=method, payload=payload)
        if parent is not None:
            msg["parentRequestId"] = parent["requestId"]
            if "deadline" in parent:
                msg["deadline"] = parent["deadline"]
        if name is not None:
            msg["name"] = name
        if step is not None:
            step.parent = rid
        future = asyncio.get_running_loop().create_future()
        self.send(REQUEST, n, lease, msg)
        self.pending[rid] = n, lease, version, future
        try:
            answer = await asyncio.wait_for(future, 30)
            if answer["status"] != "ok":
                public = ApplicationError._from(answer["error"])
                if public is not None:
                    raise public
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
        if started and isinstance(error, ApplicationError):
            raw = error._wire()
            if raw is not None:
                try:
                    self.send(RESPONSE, n, lease, dict(res, status="error", error=dict(
                        code="application_error", message=raw, started=True, stage="execution")))
                    return
                except (ValueError, TypeError, OverflowError):
                    pass
            error = "execution"
        self.send(RESPONSE, n, lease, dict(res, status="error", error=dict(
            code=error, message=error, started=started, stage="execution" if started else "admission")))

    async def execute(self, i, n, lease, msg, handler, args):
        ctx = Ctx(self, i, msg)
        try:
            deadline = msg.get("deadline")
            remaining = (deadline / 1000 - time.time()) if deadline is not None else 30
            if remaining <= 0:
                return self.respond(n, lease, msg, error="deadline")
            async with asyncio.timeout(min(30, remaining)):
                result = await handler(ctx, *args)
        except asyncio.CancelledError:
            self.respond(n, lease, msg, error="cancelled", started=True)
        except ApplicationError as error:
            self.respond(n, lease, msg, error=error, started=True)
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
        if lease == INBOX:
            return self.inbox(group, seq, msg, size)
        target = next((i for i in self.active.values() if lease in i.offers), None)
        if not target:
            return self.respond(seq, lease, msg, error="revoked")
        spec, offer = target.offers[lease]
        service = target.publisher if spec is _REFERENCE_OFFER else target.target
        arity = spec.methods.get(msg["method"])
        major, minor = map(int, version.split("."))
        if ((msg["key"], msg.get("name"), major) != spec.address or arity is None
                or minor > offer["minor"]):
            return self.respond(seq, lease, msg, error="revoked")
        payload = msg["payload"]
        args = [] if arity == 0 else [payload] if arity == 1 else payload
        if not isinstance(args, list) or len(args) != arity or (not arity and payload is not None):
            return self.respond(seq, lease, msg, error="invalid_arguments")
        self.admit(group, seq, lease, msg, size, target, getattr(service, msg["method"]), args)

    def inbox(self, group, seq, msg, size):
        if msg["key"] != EVENT_SERVICE or msg.get("name") != self.peer or msg["version"] != "1.0":
            return self.respond(seq, INBOX, msg, error="revoked")
        payload = msg["payload"]
        if msg["method"] == "deliver":
            try:
                event, instance, listener = self.events.owner(payload, False)
            except PermissionError:
                return self.respond(seq, INBOX, msg, error="revoked")
            if listener is None:
                return self.respond(seq, INBOX, msg, error="revoked")
            return self.admit(group, seq, INBOX, msg, size, instance,
                              lambda ctx: self.events.receive(event, listener, ctx, payload), [])
        if msg["method"] == "proceed" and identifier(payload):
            step = self.events.steps.get(payload)
            if step and step.parent is not None and step.parent == msg.get("parentRequestId") and step.task is None:
                step.task = self.admit(group, seq, INBOX, msg, size, None,
                                       lambda _ctx: step.next_step(), [])
                return
        self.respond(seq, INBOX, msg, error="revoked")

    def admit(self, group, seq, lease, msg, size, target, handler, args):
        if len(self.running) >= MAX_PENDING or self.used + size > MAX_BYTES:
            self.respond(seq, lease, msg, error="queue_full")
            return
        self.used += size
        if target is not None:
            target.refs += 1
        rid = msg["requestId"]
        task = group.create_task(self.execute(target, seq, lease, msg, handler, args))
        self.running[rid] = seq, lease, msg["version"], task

        def done(future):
            del self.running[rid]
            self.used -= size
            if target is not None:
                target.refs -= 1
                target.close_if_idle()
            if future.cancelled():
                self.respond(seq, lease, msg, error="cancelled")

        task.add_done_callback(done)
        return task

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
                      and hello["protocol"] == "bridge/1" and hello["epoch"] > 0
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
            elif tag == NOTIFY:
                self.events.notify(seq, json.loads(raw))
            elif tag in (REQUEST, RESPONSE, CANCEL):
                self.service(group, tag, seq, lease, json.loads(raw), size)
            else:
                self.control(tag, seq, json.loads(raw))

    async def run(self, reader, writer):
        self.send(HELLO, 0, data=dict(protocol="bridge/1", sender=self.node, recipient=self.peer,
                                     scope=self.scope, epoch=1, maxFrame=self.limit))
        try:
            async with asyncio.TaskGroup() as group:
                group.create_task(self.write(writer))
                await self.read(reader, group)
        finally:
            self.closed = True
            for i in self.active.values():
                i.retire()


async def serve(reader, writer, plugins, *, node, peer, scope):
    """One authenticated StreamReader/StreamWriter pair, owned by the caller."""
    await _Runtime(plugins, node, peer, scope).run(reader, writer)


async def stdio(plugins):
    """Entrypoint for bridge/spawn. stdout is reserved for protocol traffic."""
    loop = asyncio.get_running_loop()
    reader = asyncio.StreamReader()
    await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer)
    transport, protocol = await loop.connect_write_pipe(asyncio.streams.FlowControlMixin, sys.stdout.buffer)
    writer = asyncio.StreamWriter(transport, protocol, None, loop)
    try:
        await serve(reader, writer, plugins, node=os.environ["BRIDGE_ID"],
                    peer=os.environ["BRIDGE_PEER"], scope=os.environ["BRIDGE_SCOPE"])
    finally:
        writer.close()
