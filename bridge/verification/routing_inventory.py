"""A private read-only workload feed. Actors choose what to read and watch.
Only the lab on stdin can mirror Docker metadata and inject stale observations.
There is no Docker socket, host port, certificate, credential or pool grant.
"""
import asyncio
from collections import Counter
import json
import sys


async def main():
    current = {"version": 0, "rows": []}
    previous = None
    replay = set()
    changed = asyncio.Condition()
    queries = Counter()

    async def lookup(reader, writer):
        try:
            raw = await asyncio.wait_for(reader.readline(), timeout=10)
            verb, peer, cursor = raw.decode("ascii").split()
            if verb not in ("watch", "list") or not peer.isalnum() or len(peer) > 16:
                return
            after = int(cursor)
            queries[f"{peer}.{verb}"] += 1

            def updated():
                return peer in replay or current["version"] != after

            async with changed:
                if verb == "watch" and not updated():
                    try:
                        await asyncio.wait_for(changed.wait_for(updated), timeout=3)
                    except TimeoutError:
                        pass
                if peer in replay:
                    value = previous
                else:
                    value = current if updated() else None
            writer.write(json.dumps(value, separators=(",", ":")).encode())
            await writer.drain()
        except (ValueError, OSError, TimeoutError):
            pass
        finally:
            writer.close()

    def respond(result):
        print("@" + json.dumps(result), flush=True)

    server = await asyncio.start_server(lookup, "0.0.0.0", 7390, limit=256)
    async with server:
        respond(True)
        while line := await asyncio.to_thread(sys.stdin.readline):
            command, *args = json.loads(line)
            async with changed:
                if command == "publish":
                    version, rows = args
                    assert version > current["version"]
                    previous, current = current, {"version": version, "rows": rows}
                elif command == "replay":
                    peer, enabled = args
                    assert previous and previous["version"] > 0
                    (replay.add if enabled else replay.discard)(peer)
                elif command == "queries":
                    respond(queries)
                    continue
                else:
                    raise ValueError("unexpected inventory operation")
                changed.notify_all()
                respond(True)


if __name__ == "__main__":
    asyncio.run(main())
