"""Static Python plugin used by the native Bridge event round-trip test."""
import asyncio
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))
from bridge import Event, Plugin, Service, Stop, stdio

NOTICE = Event("python/notice", "emit")
FAN = Event("python/fan", "parallel")
SERIAL = Event("python/decision", "serial")
BAIL = Event("python/guard", "bail")
WATERFALL = Event("python/policy", "waterfall")
AUDIT = Event("python/audit", "emit")
UNDECLARED = Event("python/ungranted", "emit")
audits = []


class Audit:
    def __init__(self, color):
        self.color = color

    def record(self, _ctx, payload):
        assert payload == self.color
        audits.append(payload)


class Fixture:
    def __init__(self, color):
        if color not in ("blue", "green"):
            raise ValueError("unknown fixture color")
        self.color = color
        self.notices = []
        self.parallel_count = 0

    def notice(self, _ctx, payload):
        self.notices.append(payload)

    async def fan(self, _ctx, payload):
        assert payload == "rust"
        await asyncio.sleep(0)
        self.parallel_count += 1

    async def decision(self, _ctx, payload):
        return {"rust-null": Stop(None), "rust-false": Stop(False)}.get(payload)

    def guard(self, _ctx, payload):
        return Stop(0) if payload == "rust-stop" else None

    async def policy(self, _ctx, payload, next_step):
        if payload == "rust-veto":
            return "python-veto"
        result = await next_step()
        try:
            await next_step()
        except RuntimeError:
            return f"{self.color}({result})"
        raise AssertionError("continuation ran a second time")

    async def verify(self, ctx):
        assert audits == [self.color]
        audits.clear()
        assert await ctx.serial(SERIAL, "python-null") == Stop(None)
        assert await ctx.serial(SERIAL, "python-false") == Stop(False)
        assert await ctx.serial(SERIAL, "python-pass") is None
        assert await ctx.bail(BAIL, "python-stop") == Stop(0)
        assert await ctx.bail(BAIL, "python-pass") is None
        for i in range(3):
            ctx.emit(NOTICE, f"python-{i}")
        await ctx.parallel(FAN, "python")
        hits = 0

        async def terminal():
            nonlocal hits
            hits += 1
            return "terminal"

        assert await ctx.waterfall(WATERFALL, "python-veto", terminal) == "rust-veto"
        assert hits == 0
        assert await ctx.waterfall(WATERFALL, "python-go", terminal) == "rust(terminal)"
        assert hits == 1
        try:
            ctx.emit(UNDECLARED, "")
        except PermissionError:
            pass
        else:
            raise AssertionError("undeclared event sent")
        return [self.notices, self.parallel_count]


if __name__ == "__main__":
    events = {NOTICE: "notice", FAN: "fan", SERIAL: "decision", BAIL: "guard", WATERFALL: "policy"}
    asyncio.run(stdio({
        "audit": Plugin(None, Audit, receive_events={AUDIT: "record"}),
        "fixture": Plugin(Service("python.check", {"verify": 0}), Fixture,
                          send_events=tuple(events), receive_events=events),
    }))
