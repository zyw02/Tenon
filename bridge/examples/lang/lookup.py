"""An alternative lookup provider for the standalone assembly example."""
import asyncio
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "python"))
from aios_bridge import Plugin, Service, stdio  # noqa: E402


class Store:
    def __init__(self, prefix):
        if not isinstance(prefix, str) or not prefix:
            raise ValueError("expected a label prefix")
        self.prefix = prefix

    async def label(self, ctx, item):
        return f"{self.prefix}-{item}"


if __name__ == "__main__":
    asyncio.run(stdio({"store": Plugin(Service("lookup", {"label": 1}), Store)}))
