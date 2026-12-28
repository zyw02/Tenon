"""Explicit bridge.references operations, scoped to one asyncio endpoint."""
import asyncio
from dataclasses import dataclass, field
import inspect
import json
import secrets
from time import monotonic

from bridge import MAX_BYTES, MAX_PENDING, REFERENCE_GRANT, check, identifier


def _key(handle):
    check(isinstance(handle, dict) and handle.keys() == {"identity", "grant"})
    for token in handle.values():
        check(isinstance(token, list) and len(token) == 16
              and all(type(b) is int and 0 <= b <= 255 for b in token))
    return bytes(handle["identity"]), bytes(handle["grant"])


class Reference:
    """Use a received handle through this call's declared dependency."""

    def __init__(self, ctx, handle):
        self._identity, self._grant = _key(handle)
        self.ctx = ctx

    @property
    def handle(self):
        return dict(identity=list(self._identity), grant=list(self._grant))

    async def _send(self, method, *args):
        return await self.ctx.call(REFERENCE_GRANT.key, method, self.handle, *args)

    async def retain(self):
        child = Reference(self.ctx, await self._send("reserve"))
        # An unrelated or aliased reply must never be confirmed or released.
        check(child._identity == self._identity and child._grant != self._grant)
        try:
            await child._send("claim")
        except (Exception, asyncio.CancelledError):
            try:
                await child.release()
            except Exception as error:
                raise CleanupError(child.handle) from error
            raise
        return child

    async def release(self):
        await self._send("release")

    async def __call__(self, *args):
        return await self._send("invoke", {"Call": args})

    async def get(self, name):
        return await self._send("invoke", {"Get": name})

    async def method(self, name, *args):
        return await self._send("invoke", {"Method": [name, args]})

    async def wait(self):
        return await self._send("invoke", "Await")


class CleanupError(RuntimeError):
    def __init__(self, handle):
        super().__init__("reference confirmation and release both failed")
        self.handle = handle  # Retry release without printing the grant.


@dataclass
class _Target:
    kind: str
    handler: object
    grants: set = field(default_factory=set)
    size: int = 0


class Publisher:
    """Owned by one activation. Bookkeeping never yields to another task."""

    def __init__(self, capacity, frame):
        self.capacity, self.frame = capacity, frame
        self.targets, self.grants, self.pending = {}, {}, {}
        self.tokens, self.tasks = set(), set()
        self.used = 0
        self.closed = False

    def _forget(self, key, claiming=False):
        parent, _ = self.pending.pop(key)
        self.grants[parent].discard(key)
        if not claiming:
            self.tokens.remove(key[1])

    def _allocate(self, identity, parent=None):
        if self.closed:
            raise RuntimeError("publisher closed")
        if len(self.grants) + len(self.pending) >= self.capacity:
            # Reservations have a common TTL, hence insertion order is expiry order.
            first = next(iter(self.pending), None)
            if first is None or monotonic() < self.pending[first][1]:
                raise OverflowError("reference capacity exhausted")
            self._forget(first)
        grant = secrets.token_bytes(16)
        key = identity, grant
        check(grant not in self.tokens)
        self.tokens.add(grant)
        if parent is None:
            self._activate(key)
        else:
            self.pending[key] = parent, monotonic() + 30
            self.grants[parent].add(key)
        return dict(identity=list(identity), grant=list(grant))

    def _activate(self, key):
        self.grants[key] = set()
        self.targets[key[0]].grants.add(key)

    def _publish(self, kind, handler):
        check(callable(handler))
        identity = secrets.token_bytes(16)
        check(identity not in self.targets)
        self.targets[identity] = _Target(kind, handler)
        try:
            return self._allocate(identity)
        except Exception:
            del self.targets[identity]
            raise

    def function(self, handler):
        return self._publish("function", handler)

    def object(self, handler):
        return self._publish("object", handler)

    def future(self, seconds, work):
        check(0 < seconds <= 30 and callable(work))
        if len(self.tasks) >= min(MAX_PENDING, self.capacity):
            raise OverflowError("deferred work capacity exhausted")
        handle = self._publish("future", work)
        target = self.targets[_key(handle)[0]]
        loop = asyncio.get_running_loop()
        result = target.handler = loop.create_future()
        deadline = loop.time() + seconds

        async def settle():
            try:
                value = await work()
                if result.done():
                    return
                data = bytearray()
                limit = min(self.frame, MAX_BYTES - self.used)
                for chunk in json.JSONEncoder(allow_nan=False, separators=(",", ":")).iterencode(value):
                    check(len(data) + len(chunk) <= limit)
                    data.extend(chunk.encode("ascii"))
                if not result.done() and loop.time() < deadline:
                    target.size = len(data)
                    self.used += target.size
                    result.set_result(data)
            except Exception:
                # Never retain a traceback or expose a producer's private error.
                pass
            finally:
                if not result.done():
                    result.set_result(None)

        task = loop.create_task(settle())
        self.tasks.add(task)
        task.add_done_callback(self.tasks.discard)

        def expire():
            if not result.done():
                result.set_result(None)

        def stop(_):
            timer.cancel()
            if not task.done():
                task.cancel()

        timer = loop.call_at(deadline, expire)
        result.add_done_callback(stop)
        return handle

    def _remove(self, key):
        for child in tuple(self.grants[key]):
            self._forget(child)
        del self.grants[key]
        self.tokens.remove(key[1])
        target = self.targets[key[0]]
        target.grants.remove(key)
        if not target.grants:
            del self.targets[key[0]]
            if target.kind == "future":
                self.used -= target.size
                if not target.handler.done():
                    target.handler.set_result(None)

    def revoke(self, handle):
        identity, _ = _key(handle)
        for key in tuple(self.targets[identity].grants):
            self._remove(key)

    def close(self):
        self.closed = True
        for task in self.tasks:
            task.cancel()
        for key in tuple(self.grants):
            self._remove(key)

    def _active(self, handle):
        key = _key(handle)
        if key not in self.grants:
            raise RuntimeError("unknown or revoked reference")
        return key

    async def retain(self, ctx, handle):
        return self._allocate(self._active(handle)[0])

    async def reserve(self, ctx, handle):
        parent = self._active(handle)
        return self._allocate(parent[0], parent)

    async def claim(self, ctx, handle):
        key = _key(handle)
        if key in self.grants:
            return
        _, deadline = self.pending[key]
        if monotonic() >= deadline:
            self._forget(key)
            raise RuntimeError("expired reservation")
        self._forget(key, claiming=True)
        self._activate(key)

    async def release(self, ctx, handle):
        key = _key(handle)
        if key in self.pending:
            self._forget(key)
        else:
            self._remove(self._active(handle))

    async def reap_reservation(self, ctx, handle):
        key = _key(handle)
        if key in self.pending and monotonic() >= self.pending[key][1]:
            self._forget(key)
        return key[1] not in self.tokens

    async def invoke(self, ctx, handle, operation):
        key = self._active(handle)
        target = self.targets[key[0]]
        if target.kind == "future":
            check(operation == "Await")
            data = await asyncio.shield(target.handler)
            if data is None:
                raise RuntimeError("deferred reference failed")
            return json.loads(data)
        check(isinstance(operation, dict) and len(operation) == 1)
        if target.kind == "function":
            value = target.handler(ctx, operation["Call"])
        else:
            method = operation.get("Method")
            check(identifier(operation.get("Get")) or
                  (isinstance(method, list) and len(method) == 2 and identifier(method[0])))
            value = target.handler(ctx, operation)
        return await value if inspect.isawaitable(value) else value
