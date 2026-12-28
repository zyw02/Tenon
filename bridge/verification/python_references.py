"""Two-way reference checks over a private native Bridge pipe."""
import asyncio
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))
from bridge import Plugin, REFERENCE_GRANT, Service, stdio
from references import Reference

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


if __name__ == "__main__":
    plugins = {
        "origin": Plugin(HANDLES, Origin, reference_capacity=4),
        "reader": Plugin(Service("test.check", dict(verify=0)), Reader, (HANDLES, REFERENCE_GRANT)),
    }
    asyncio.run(stdio({"probe": plugins[sys.argv[1]]}))
