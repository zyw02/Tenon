"""One real Profile process per endpoint, with a delayed TLS reply path per link."""
import asyncio
from pathlib import Path
import time

from links import Loopback
from partitions import eventually, require


WORKERS = tuple(f"w{i:02}" for i in range(1, 66))
FRONTS = ("c1", "c2")


class Fleet(Loopback):
    replicas = ("p1", *FRONTS, *WORKERS)
    timeout_ms = 8000  # allow a stalled round without tearing down the TLS session

    async def prepare(self):
        certs = self.folder / "identity"
        script = Path(__file__).resolve().parents[2] / "bridge/verification/identities.sh"
        issuer = await asyncio.create_subprocess_exec(
            "sh", script, certs, *self.replicas, stderr=asyncio.subprocess.PIPE)
        _, errors = await issuer.communicate()
        if issuer.returncode:
            raise RuntimeError(errors.decode(errors="replace"))
        self.env = dict(self.env, PROFILE_CERTS=str(certs), PROFILE_FANOUT=str(len(WORKERS)))
        await super().prepare()


async def scale(net, *, legacy_owner=False):
    # A mixed-version driver may boot only w65 on the pre-hint host.
    # Keep the expected wire counts independent of observed statistics.
    cold_probes = len(WORKERS) if legacy_owner else 1
    failed = cold_probes - 1
    async def command(src, key, action):
        return await net.command(src, {"Request": [
            "author" if src == "c1" else "reviewer", key, action]})

    async def call(src, key, action, kind):
        response = await command(src, key, action)
        require(kind in response.get("ok", {}), (src, key, action, response))
        return response["ok"][kind]

    async def inventory(name, revision, peers):
        nodes = [{"id": p, "incarnation": p + "-1", "draining": False,
                  "address": net.address(name, p) if name in FRONTS else None}
                 for p in peers]
        result = await net.command(name, {"Inventory": {"revision": revision, "nodes": nodes}})
        require(result == {"ok": True}, result)

    async def status(name, peer):
        reply = await net.command(name, {"Link": peer})
        return reply["ok"]

    async def full(name, providers):
        data = await eventually(lambda: call(name, "", "View", "View"),
                                lambda v: not v["unconfirmed"] and
                                len(v["candidates"]) == len(providers))
        actual = {}
        for c in data["candidates"]:
            ident = c["instance"]
            who = await call(name, "", {"Location": ident}, "Location")
            require(who in providers and who not in actual, (name, who))
            actual[who] = ident
        require(set(actual) == set(providers) and len(set(actual.values())) == len(providers),
                (name, actual))
        return actual

    async def edit(src, row, owner, create=False):
        actual = await call(src, row["key"]["key"], {"Edit": create}, "Edit")
        require(actual == [owner, row, "author" if src == "c1" else "reviewer"], actual)

    async def timed_edit(src):
        started = time.monotonic()
        await edit(src, row, last)
        return round((time.monotonic() - started) * 1000, 3)

    async def start_worker(peer):
        await net.start(peer)
        await inventory(peer, 1, FRONTS)

    # Start at one provider. Place the existing document on the very last
    # authorized peer in the canonical scan order before expanding.
    last = WORKERS[-1]
    await net.start("p1")
    await asyncio.gather(net.start("c2"), net.start(last))
    await asyncio.gather(inventory("c2", 1, [last]), inventory(last, 1, ["c2"]))
    ident = (await full("c2", [last]))[last]
    require(ident.startswith("r1.") == (not legacy_owner), ("unexpected owner version", ident))
    row = await call("c2", "book", {"Claim": ident}, "Binding")
    require(row["instance"] == ident, row)
    await edit("c2", row, last, True)
    net.record("initial owner", provider=last, binding=row)

    # Limit the rate of test process creation, not the number of live peers.
    for start in range(0, 64, 8):
        await asyncio.gather(*(start_worker(p) for p in WORKERS[start:start + 8]),
                             edit("c2", row, last))
    await asyncio.gather(net.start("c1"), inventory(last, 2, FRONTS))
    await asyncio.gather(inventory("c1", 1, WORKERS), inventory("c2", 2, WORKERS))
    all_ids = await full("c2", WORKERS)
    require(all_ids[last] == ident, "owner changed on expansion")
    for peer in WORKERS:
        await eventually(lambda: status("c1", peer), lambda s: s["ready"])
    cold = await status("c1", last)
    require(cold["probes"] == cold["hits"] == cold["misses"] == 0, cold)
    net.record("expanded fleet", providers=all_ids, ingress="c2", during_expansion=8)

    # Every censored link is a live TCP connection. Keep c2 healthy, then
    # locate by the original key at an ingress with no locator cache.
    with net.cut(*[(p, "c1") for p in WORKERS[:-1]]):
        cold_ms, unaffected_ms = await asyncio.gather(timed_edit("c1"), timed_edit("c2"))
        after = await status("c1", last)
        require((after["misses"], after["probes"], after["failed"]) == (1, cold_probes, failed), after)
        start_list = time.monotonic()
        partial = await call("c1", "", "View", "View")
        sampled = time.monotonic()
        require(partial["unconfirmed"] == 64 and
                [c["instance"] for c in partial["candidates"]] == [ident], partial)
        warm_ms = [await timed_edit("c1") for _ in range(24)]
        end = await status("c1", last)
        require((end["hits"], end["probes"], end["failed"]) == (24, 65+cold_probes, 64+failed), end)
        net.record("stalled peers", cold_ms=cold_ms, unaffected_ms=unaffected_ms,
                   warm_ms=warm_ms, list_ms=round((sampled-start_list)*1000, 3), confirmed=ident,
                   unconfirmed=partial["unconfirmed"], before=cold, after_lookup=after,
                   after_warm=end)

    # The first list did not confirm either of these providers. Bind two
    # different documents via c2, then concurrently resume both through
    # the same c1 router. Start the healthy call only after c1 has sent its
    # first Inspect. A per-pool lookup lock would serialize both requests.
    slow, healthy = WORKERS[:2]
    keys = ["stalled", "parallel"]
    bindings = []
    for key, owner in zip(keys, (slow, healthy)):
        binding = await call("c2", key, {"Claim": all_ids[owner]}, "Binding")
        require(binding["instance"] == all_ids[owner], binding)
        await edit("c2", binding, owner, True)
        bindings.append(binding)
    with net.cut((slow, "c1")):
        blocked, live = (await net.command("c1", {"Overlap": keys}))["ok"]
        counters = await status("c1", healthy)
        counts = [await call("c2", "", {"Edits": all_ids[p]}, "Count") for p in (slow, healthy)]
        net.record("overlap", blocked=blocked, live=live, bindings=bindings,
                   counters=counters, edits=counts)
        require("Unavailable" in blocked["response"].get("error", ""), blocked)
        require(live["response"] == {"ok": {"Edit": [healthy, bindings[1], "author"]}}, live)
        require(blocked["started_us"] <= live["started_us"] < live["finished_us"]
                < blocked["finished_us"], (blocked, live))
        require((counters["probes"], counters["misses"], counters["failed"]) ==
                (67+cold_probes, 3, 65+failed), counters)
        require(counts == [1, 2], counts)
    current, other = await asyncio.gather(*(full(f, WORKERS) for f in FRONTS))
    require(current == other == all_ids, "recovery changed the targets")
    require(await call("c2", "", {"Edits": ident}, "Count") == 35, "duplicate or missing edit")
    net.record("recovered fleet", confirmed_per_ingress=65, edits=35)

    # Remove the first 32 routes from c1 only. The same live application
    # is still reachable and writable by c2 until that ingress also shrinks.
    to_remove = all_ids[WORKERS[0]]
    other = await call("c1", "retire", {"Claim": to_remove}, "Binding")
    await edit("c1", other, WORKERS[0], True)
    keep = WORKERS[32:]
    expected = {name: all_ids[name] for name in keep}
    await inventory("c1", 2, keep)
    require(await full("c1", keep) == expected, "c1 did not shrink")
    denied = await command("c1", "retire", {"Replay": other})
    require("Unavailable" in denied.get("error", ""), denied)
    await edit("c2", other, WORKERS[0])
    await inventory("c2", 3, keep)
    require(await full("c2", keep) == expected, "c2 did not shrink")
    await asyncio.gather(*(net.kill(n) for n in WORKERS[:32]))
    for src in FRONTS:
        for removed in WORKERS[:32]:
            denied = await command(src, "", {"Location": all_ids[removed]})
            require("Unavailable" in denied.get("error", ""), denied)
        await edit(src, row, last)
    count = await call("c1", "", {"Edits": ident}, "Count")
    require(count == 37, count)
    net.record("shrunk fleet", providers=expected, refused_ids_per_ingress=32,
               surviving_owner=ident, edits=count)
