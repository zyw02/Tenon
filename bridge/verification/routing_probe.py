"""Isolated client for routing_cluster.py. No Docker socket or membership access."""
import asyncio
import collections
import http.client
import json
import math
import os
import sys
import time


def proxy(method, path, body):
    conn = http.client.HTTPConnection("faults", 8474, timeout=10)
    try:
        conn.request(method, path, None if body is None else json.dumps(body),
                     {"Content-Type": "application/json"})
        response = conn.getresponse()
        raw = response.read()
        if response.status >= 300:
            raise RuntimeError((response.status, raw.decode()[:200]))
        return json.loads(raw) if raw else True
    finally:
        conn.close()


async def request(query, tenant="red", extra=None):
    token = os.environ.get("ROUTING_" + tenant.upper(), "invalid")
    data = {"query": query, "token": token, **(extra or {})}
    stage = "connect"
    try:
        async with asyncio.timeout(75):
            reader, writer = await asyncio.open_connection("ingress", 8080)
            try:
                stage = "send"
                writer.write(json.dumps(data).encode() + b"\n")
                await writer.drain()
                stage = "read"
                line = await reader.readline()
                if not line:
                    raise EOFError("ingress closed without a reply")
                stage = "close"
                return json.loads(line)
            finally:
                writer.close()
                await writer.wait_closed()
    except TimeoutError as error:
        raise TimeoutError(f"{stage} timed out") from error


async def follow(query, target=None):
    # Keep the response stream open across the forced termination of
    # the selected ingress. All connections still go through HAProxy.
    async with asyncio.timeout(15):
        for _ in range(16):
            reader, writer = await asyncio.open_connection("ingress", 8080)
            data = dict(query=query, token=os.environ["ROUTING_RED"], follow=True)
            writer.write(json.dumps(data).encode() + b"\n")
            await writer.drain()
            event = json.loads(await reader.readline())
            if target is None or event["entry"] == target:
                return reader, writer, event
            writer.close()
            await writer.wait_closed()
    raise RuntimeError("stream did not reach target")


async def observe_traffic(query, expected, stop, entries):
    # Reuse the same logical object names in both namespaces throughout
    # membership changes. A timeout, bad history or lost reply fails the run.
    tenants = collections.Counter()
    longest = 0

    async def read(tenant):
        nonlocal longest
        start = time.monotonic()
        response = await request(query, tenant)
        if response["reply"] != expected[tenant]:
            reply = response["reply"]
            reason = reply.get("failure", "invalid reply") if isinstance(reply, dict) else "history mismatch"
            elapsed = round(time.monotonic() - start, 3)
            raise ValueError(f"{tenant} via {response['entry']}: {reason}, {elapsed}s, "
                             f"{tenants[tenant]} earlier successful reads")
        longest = max(longest, time.monotonic() - start)
        entries[response["entry"]] += 1
        tenants[tenant] += 1

    while not stop.is_set():
        await asyncio.gather(*(read(t) for t in expected for _ in range(4)))
        await asyncio.sleep(.075)
    return dict(ingress=entries, confirmed=sum(entries.values()), tenants=tenants,
                max_ms=round(1000 * longest, 2))


async def race(query, tenant, count):
    replies = await asyncio.gather(*(request(query, tenant) for _ in range(count)))
    first = replies[0]["reply"]
    assert all(r["reply"] == first for r in replies), replies[:5]
    return dict(first=first, confirmed=count, ingress=collections.Counter(row["entry"] for row in replies))


async def direct(count):
    async def one(i):
        tenant = "red" if i % 2 else "blue"
        body = f"hello-{i}"
        start = time.monotonic()
        reply = await request({"Echo": body}, tenant)
        if not isinstance(reply["reply"], str):
            raise ValueError(reply["reply"].get("failure", "invalid echo"))
        worker, text = reply["reply"].split(":", 1)
        assert text == body and (tenant == "red" or worker != "w5")
        return reply["entry"], worker, time.monotonic() - start

    start = time.monotonic()
    rows = await asyncio.gather(*(one(i) for i in range(count)), return_exceptions=True)
    elapsed = time.monotonic() - start
    errors = collections.Counter()
    results = []
    for row in rows:
        if isinstance(row, BaseException):
            errors[f"{type(row).__name__}: {str(row)[:140]}"] += 1
        else:
            results.append(row)
    latency = sorted(seconds * 1000 for _, _, seconds in results)
    return dict(ok=len(results), elapsed_s=round(elapsed, 3), errors=errors.most_common(12),
                p95_ms=round(latency[math.ceil(.95 * len(latency)) - 1], 2) if latency else None,
                ingress=collections.Counter(row[0] for row in results),
                providers=collections.Counter(row[1] for row in results))


async def load(count):
    # Independent sessions. Return success only after reading the committed
    # result through a second client connection, potentially on another replica.
    first, end, errors = [], [], []
    entries, sources = collections.Counter(), collections.Counter()
    switched = 0
    acknowledged = 0
    start = time.monotonic()

    async def one(i):
        nonlocal switched, acknowledged
        stage = "submit"
        key = f"load-{count}-{i}"
        tenant = "red" if i % 2 else "blue"
        try:
            accepted = await request({"Start": [key, "submit", key]}, tenant)
            record = accepted["reply"]
            if tenant == "blue" and record.get("source") == "w5":
                raise ValueError("wrong tenant on a dedicated provider")
            if record.get("message") != key or record.get("cursor") != 1:
                raise ValueError(record.get("failure"))
            output = time.monotonic() - start
            acknowledged += 1
            stage = "read"
            checked = await request({"Since": [key, 0]}, tenant)
            if checked["reply"] != [record]:
                issue = checked["reply"]
                raise ValueError(issue.get("failure", "replay mismatch") if isinstance(issue, dict)
                                 else "replay mismatch")
            first.append(output)
            end.append(time.monotonic() - start)
            entries[accepted["entry"]] += 1
            sources[record["source"]] += 1
            switched += checked["entry"] != accepted["entry"]
        except Exception as error:
            errors.append(f"{stage} {type(error).__name__}: {str(error)[:140]}")

    await asyncio.gather(*(one(i) for i in range(count)))
    elapsed = time.monotonic() - start

    def p(values, percentile):
        if values:
            return round(sorted(values)[math.ceil(percentile * len(values)) - 1] * 1000, 2)

    return dict(sessions=count, acknowledged=acknowledged, ok=len(end), switched=switched, elapsed_s=round(elapsed, 3),
                sessions_s=round(len(end) / elapsed, 2), first_p95_ms=p(first, .95),
                p95_ms=p(end, .95), p99_ms=p(end, .99), max_ms=p(end, 1),
                ingress=entries, providers=sources, errors=collections.Counter(errors).most_common(12))


async def run():
    inflight, feeds = {}, {}
    stop = asyncio.Event()
    print("@true", flush=True)
    while line := await asyncio.to_thread(sys.stdin.readline):
        kind, *args = json.loads(line)
        try:
            if kind == "proxy":
                result = proxy(*args)
            elif kind == "begin":
                name, *parameters = args
                inflight[name] = asyncio.create_task(request(*parameters))
                result = True
            elif kind == "disconnect":
                # Drop the user's actual socket, without using the control
                # channel of either application host to request cancellation.
                task = inflight.pop(args[0])
                if not task.cancel():
                    raise RuntimeError("request unexpectedly finished")
                try:
                    await task
                except asyncio.CancelledError:
                    result = True
                else:
                    raise RuntimeError("client connection remained open")
            elif kind == "finish":
                result = await inflight.pop(args[0])
            elif kind == "observe":
                if "traffic" in inflight:
                    raise RuntimeError("traffic already in progress")
                stop.clear()
                entries = collections.Counter()
                inflight["traffic"] = asyncio.create_task(observe_traffic(*args, stop, entries))
                result = True
            elif kind == "traffic":
                if inflight["traffic"].done():
                    await inflight["traffic"]  # Surface errors while changes are in progress.
                result = entries
            elif kind == "stop":
                stop.set()
                result = await inflight.pop("traffic")
            elif kind == "follow":
                name, *parameters = args
                reader, writer, result = await follow(*parameters)
                feeds[name] = (reader, writer)
            elif kind == "eof":
                reader, writer = feeds.pop(args[0])
                async with asyncio.timeout(10):
                    try:
                        result = await reader.readline() == b""
                    except ConnectionResetError:
                        result = True
                    finally:
                        writer.close()
            elif kind == "close":
                _, writer = feeds.pop(args[0])
                writer.close()
                await writer.wait_closed()
                result = True
            elif kind == "race":
                result = await race(*args)
            elif kind == "direct":
                result = await direct(*args)
            elif kind == "load":
                result = await load(args[0])
            elif kind == "request":
                result = await request(*args)
            else:
                raise RuntimeError("unknown test command")
        except Exception as error:
            result = {"transport_error": f"{type(error).__name__}: {str(error)[:200]}"}
        print("@" + json.dumps(result), flush=True)


if __name__ == "__main__":
    asyncio.run(run())
