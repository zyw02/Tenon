"""A statically registered Python plugin. Never imports code requested by a peer."""
import asyncio
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "python"))
from aios_bridge import Plugin, Service, stdio  # noqa: E402


class Render:
    def __init__(self, color):
        if color not in ("blue", "green"):
            raise ValueError("unknown color")
        self.color = color

    async def format(self, ctx, item):
        text = await ctx.call("lookup", "label", item)
        return f"{self.color}/{text}"

    async def pid(self, ctx):
        return os.getpid()


if __name__ == "__main__":
    asyncio.run(stdio({"format": Plugin(Service("render", {"format": 1, "pid": 0}),
                                        Render, (Service("lookup", {"label": 1}),))}))
