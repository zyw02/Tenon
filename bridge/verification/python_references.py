"""Two-way reference checks over a private native Bridge pipe."""
import asyncio
from pathlib import Path
import sys
import unittest
from unittest.mock import AsyncMock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))
from bridge import Plugin, REFERENCE_GRANT, Service, stdio
from references import CleanupError, Publisher, Reference

HANDLES = Service("test.handles", dict(callback=1, object=0, deferred=0, revoke=1))


class Origin:
    def __init__(self, config):
        assert config is None

    async def callback(self, ctx, label):
        return ctx.publisher.function(lambda _, args: [label, args])

    async def object(self, ctx):
        n = 0

        def counter(_, op):
            nonlocal n
            match op:
                case {"Get": "n"}:
                    return n
                case {"Method": ["add", [amount]]} if type(amount) is int:
                    n += amount
                    return n
                case _:
                    raise PermissionError("not granted")

        return ctx.publisher.object(counter)

    async def deferred(self, ctx):
        return ctx.publisher.future(5, lambda: asyncio.sleep(0.05, 42))

    async def revoke(self, ctx, handle):
        ctx.publisher.revoke(handle)


async def rejected(request):
    try:
        await request
    except RuntimeError:
        return
    raise AssertionError("unexpected successful reference operation")


class Reader:
    def __init__(self, config):
        assert config is None

    async def verify(self, ctx):
        async def receive(method, *args):
            return Reference(ctx, await ctx.call(HANDLES.key, method, *args))

        callback = await receive("callback", "blue")
        assert await callback(4, "text") == ["blue", [4, "text"]]
        copy = await callback.retain()
        await callback.release()
        await rejected(callback(1))
        assert await copy(2) == ["blue", [2]]
        await copy.release()

        counter = await receive("object")
        assert await counter.get("n") == 0
        assert await counter.method("add", 7) == 7
        assert await counter.get("n") == 7
        await rejected(counter.method("denied"))
        await counter.release()
        await rejected(counter.get("n"))

        future = await receive("deferred")
        other = await future.retain()
        assert await asyncio.gather(future.wait(), other.wait()) == [42, 42]
        await future.release()
        assert await other.wait() == 42
        await other.release()
        return True


class ReferenceTests(unittest.IsolatedAsyncioTestCase):
    async def test_retain_rejects_alias_or_different_identity_without_cleanup(self):
        handle = dict(identity=[1] * 16, grant=[2] * 16)
        for response in (handle, dict(identity=[3] * 16, grant=[4] * 16)):
            ctx = AsyncMock()
            ctx.call.return_value = response
            with self.assertRaises(ValueError):
                await Reference(ctx, handle).retain()
            ctx.call.assert_awaited_once_with("bridge.references", "reserve", handle)

    async def test_failed_confirmation_exposes_only_the_child_for_retry(self):
        parent = dict(identity=[1] * 16, grant=[2] * 16)
        child = dict(parent, grant=[3] * 16)
        ctx = AsyncMock()
        ctx.call.side_effect = [child, TimeoutError(), ConnectionError()]
        with self.assertRaises(CleanupError) as error:
            await Reference(ctx, parent).retain()
        self.assertEqual(error.exception.handle, child)
        self.assertEqual([call.args[1:] for call in ctx.call.await_args_list],
                         [("reserve", parent), ("claim", child), ("release", child)])

    async def test_expiration_reclaims_capacity_without_releasing_active_grants(self):
        pub = Publisher(2, 1024)
        live = pub.function(lambda _, args: args)
        with patch("references.monotonic", return_value=1):
            pending = await pub.reserve(None, live)
            with self.assertRaises(OverflowError):
                await pub.reserve(None, live)
            self.assertFalse(await pub.reap_reservation(None, pending))
        with patch("references.monotonic", return_value=32):
            new = await pub.reserve(None, live)
            self.assertTrue(await pub.reap_reservation(None, pending))
            await pub.claim(None, new)
            self.assertFalse(await pub.reap_reservation(None, new))
        await pub.release(None, live)
        self.assertEqual(await pub.invoke(None, new, {"Call": 7}), 7)
        pub.close()

    async def test_cancel_one_waiter_and_release_last_grant(self):
        pub = Publisher(2, 1024)
        producer = asyncio.get_running_loop().create_future()
        handle = pub.future(5, lambda: producer)
        waiter = asyncio.create_task(pub.invoke(None, handle, "Await"))
        await asyncio.sleep(0)
        waiter.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await waiter
        producer.set_result([False, 0, None])
        self.assertEqual(await pub.invoke(None, handle, "Await"), [False, 0, None])
        await pub.release(None, handle)
        self.assertEqual(pub.used, 0)
        cancelled = asyncio.Event()

        async def work():
            try:
                await asyncio.Event().wait()
            finally:
                cancelled.set()

        handle = pub.future(5, work)
        await asyncio.sleep(0)
        await pub.release(None, handle)
        await asyncio.wait_for(cancelled.wait(), timeout=1)
        pub.close()

    async def test_timeout_and_oversized_result_are_shared_failures(self):
        pub = Publisher(2, 16)
        for work in (lambda: asyncio.sleep(3), lambda: asyncio.sleep(0, "x" * 16)):
            handle = pub.future(0.05, work)
            for _ in range(2):
                with self.assertRaises(RuntimeError):
                    await pub.invoke(None, handle, "Await")
            await pub.release(None, handle)
        self.assertEqual(pub.used, 0)
        pub.close()


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        unittest.main(argv=[sys.argv[0]])
    plugins = {
        "origin": Plugin(HANDLES, Origin, reference_capacity=4),
        "reader": Plugin(Service("test.check", dict(verify=0)), Reader, (HANDLES, REFERENCE_GRANT)),
    }
    asyncio.run(stdio({"probe": plugins[sys.argv[1]]}))
