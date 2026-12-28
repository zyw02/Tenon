"""One scenario for real Profile processes and private, independently booted Linux guests."""
import asyncio
import json
import time

from links import Loopback, NODES


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


async def eventually(query, accept, seconds=30):
    """Only readiness and read-only observations may be polled."""
    until = time.monotonic() + seconds
    while True:
        value = await query()
        if accept(value):
            return value
        if time.monotonic() >= until:
            raise TimeoutError(f"did not converge, last observation {value!r}")
        await asyncio.sleep(0.1)


async def scenario(net, *, cold_probes=1):
    def user(src, other_tenant):
        return "other-editor" if other_tenant else ("reviewer" if src == "c2" else "author")

    async def request(src, key, op, *, other_tenant=False):
        return await net.command(src, {"Request": [user(src, other_tenant), key, op]})

    async def call(src, key, op, kind, *, other_tenant=False):
        result = await request(src, key, op, other_tenant=other_tenant)
        require(kind in result.get("ok", {}), (src, key, op, result))
        return result["ok"][kind]

    async def denied(src, key, op, *errors, other_tenant=False):
        value = await request(src, key, op, other_tenant=other_tenant)
        error = value.get("error")
        require(error and (not errors or any(x in error for x in errors)), (key, op, value))
        net.record("rejected", src=src, key=key, method=next(iter(op)) if isinstance(op, dict) else op,
                   subject=user(src, other_tenant), error=error)

    async def inventory(name, revision, *others, generation=1):
        rows = [{"id": other, "incarnation": f"{other}-{generation}", "draining": False,
                 "address": net.address(name, other) if name.startswith("c") else None}
                for other in others]
        result = await net.command(name, {"Inventory": {"revision": revision, "nodes": rows}})
        require(result == {"ok": True}, result)

    async def view(src, count):
        return await eventually(lambda: request(src, "", "View"),
                                lambda r: "ok" in r and r["ok"]["View"]["unconfirmed"] == 0
                                and len(r["ok"]["View"]["candidates"]) == count)

    async def instances(src, count):
        result = await view(src, count)
        return [x["instance"] for x in result["ok"]["View"]["candidates"]]

    async def status(src, peer, ready=True, previous=None):
        result = await eventually(lambda: net.command(src, {"Link": peer}),
                                  lambda r: r["ok"]["ready"] == ready
                                  and (peer != "p1" or r["ok"]["directory_visible"] == ready)
                                  and r["ok"]["epoch"] != previous)
        return result["ok"]

    async def link(src, ready=True, previous=None):
        return (await status(src, "p1", ready, previous))["epoch"]

    async def binding(src, key, target):
        row = await call(src, key, {"Claim": target}, "Binding")
        require(row["key"]["key"] == key and row["instance"] == target, row)
        return row

    async def edit(src, row, worker, create=False, *, other_tenant=False):
        actual = await call(src, row["key"]["key"], {"Edit": create}, "Edit",
                            other_tenant=other_tenant)
        require(actual == [worker, row, user(src, other_tenant)], actual)

    async def executions(src):
        return [await call(src, "", {"Edits": i}, "Count") for i in (one, two)]

    await net.start("p1")
    await asyncio.gather(net.start("w1"), net.start("c1"))
    await asyncio.gather(inventory("c1", 1, "w1"), inventory("w1", 1, "c1"))
    one, = await instances("c1", 1)
    original = await binding("c1", "article", one)
    await edit("c1", original, "w1", True)
    retired = await binding("c1", "retired", one)
    require(await call("c1", "retired", {"Release": retired}, "Released"), retired)

    await asyncio.gather(net.start("w2"), net.start("c2"))
    await asyncio.gather(inventory("w1", 2, "c1", "c2"), inventory("w2", 1, "c1", "c2"),
                         inventory("c1", 2, "w1", "w2"), inventory("c2", 1, "w1", "w2"))
    ids = await instances("c1", 2)
    require(one in ids, ids)
    two, = set(ids) - {one}
    # Observe readiness at the host only. No warm-up view, owner or address
    # is sent to the second plugin. Its very first call is an existing edit.
    await status("c2", "w2")
    cold = await status("c2", "w1")
    require(cold["probes"] == cold["hits"] == cold["misses"] == 0, cold)
    await edit("c2", original, "w1")
    located = await status("c2", "w1")
    require((located["misses"], located["probes"], located["failed"]) ==
            (1, cold_probes, 0), located)
    require(ids == await instances("c2", 2), ids)
    net.record("cold ingress", before=cold, after=located)
    other = await binding("c2", "other", two)
    await edit("c2", other, "w2", True)
    require(await executions("c2") == [2, 1], "wrong initial counts")
    net.record("expanded", original=original, second=other)

    # Inventory is a plugin. Losing its upstream withdraws grants, even
    # though c2 still has an active directory link and knows the old ID.
    require(await net.command("c2", "LoseSource") == {"ok": True}, "source not withdrawn")
    require(await instances("c2", 0) == [], "stale grants")
    require(await call("c2", "article", "Lookup", "Owner") == original, "authority lost")
    await denied("c2", "article", {"Replay": original}, "Unavailable")
    require(await executions("c1") == [2, 1], "source failure dispatched work")
    # Recover by a full relist with the very same revision and records.
    await inventory("c2", 1, "w2", "w1")
    require(await instances("c2", 2) == ids, "relist changed live providers")
    resumed = await status("c2", "w1", previous=cold["epoch"])
    net.record("source relisted", previous=cold["epoch"], renewed=resumed["epoch"])

    # A previously sent sample must not mask a later partial view.
    await asyncio.sleep(0.08)
    with net.cut(("c1", "w1")):
        partial = await call("c1", "", "View", "View")
        require([c["instance"] for c in partial["candidates"]] == [two]
                and partial["unconfirmed"] == 1, partial)
        await edit("c1", other, "w2")
        await denied("c1", "article", {"Replay": original})
    # Flush the delayed request and cancellation. Even if the transport
    # survived, the expired request must not start the handler.
    await instances("c1", 2)
    before_resume = await executions("c2")
    require(before_resume == [2, 2], before_resume)
    await edit("c1", original, "w1")
    counts = await executions("c2")
    require(counts == [3, 2], counts)
    net.record("request cut", partial=partial, before_resume=before_resume, edits=counts)

    # The opposite cut permits execution but hides the response. A second
    # ingress verifies the commit. It never retries the original mutation.
    lost = await binding("c1", "lost-reply", one)
    with net.cut(("w1", "c1")):
        await denied("c1", "lost-reply", {"Edit": True}, "outcome unknown")
        before_resume = await executions("c2")
        require(before_resume == [4, 2], "missing or duplicate edit")
        await edit("c2", lost, "w1")
    await instances("c1", 2)
    counts = await executions("c1")
    require(counts == [5, 2], counts)
    net.record("response cut", before_resume=before_resume, edits=counts)

    # A partition isolates one ingress and one owner from the authority.
    # The remaining pair can still open work. Replaying a valid binding to
    # the isolated owner must fail at its own admission check.
    edges = [(src, dst) for n in ("w1", "c2") for src, dst in [(n, "p1"), ("p1", n)]]
    old = await asyncio.gather(link("w1"), link("c2"))
    with net.cut(*edges):
        await asyncio.gather(
            denied("c1", "lost-reply", {"Replay": lost}, "Unavailable", "outcome unknown"),
            denied("c2", "article", {"Claim": two}, "Unavailable", "outcome unknown"),
        )
        await asyncio.gather(link("w1", False), link("c2", False))
        await denied("c2", "conflict", {"Claim": one}, "Unavailable")
        await denied("c1", "article", {"Replay": original}, "Unavailable")
        offline = await executions("c2")
        require(offline == [5, 2], "unauthorized edit during loss of directory")
        net.record("directory withdrawn", edits=offline, peers=["w1", "c2"])
        require(await call("c1", "conflict", "Lookup", "Owner") is None, "phantom owner")
        winner = await binding("c1", "conflict", two)
        await edit("c1", winner, "w2", True)
        require(await executions("c2") == [5, 3], "unexpected execution during partition")
    renewed = await asyncio.gather(link("w1", previous=old[0]), link("c2", previous=old[1]))
    require(await call("c2", "conflict", {"Claim": one}, "Binding") == winner, "split ownership")
    await edit("c2", original, "w1")
    net.record("rejoined", old=old, renewed=renewed, winner=winner)

    # Same document key, service, logical target and physical processes.
    # Only the trusted principal changes. Both ingresses load the same image.
    async def second_owner(src):
        return await call(src, "article", "Lookup", "Owner", other_tenant=True)

    require(await second_owner("c2") is None, "cross-tenant lookup")
    alternate = await call("c2", "", "View", "View", other_tenant=True)
    candidates = [c["instance"] for c in alternate["candidates"]]
    require(len(candidates) == 2 and set(ids).isdisjoint(candidates), alternate)
    targets = {}
    for candidate in candidates:
        who = await call("c2", "", {"Location": candidate}, "Location", other_tenant=True)
        targets[who] = candidate
    require(set(targets) == {"w1", "w2"}, targets)
    sibling = await call("c2", "article", {"Claim": targets["w2"]}, "Binding", other_tenant=True)
    require(sibling["key"] == dict(original["key"], isolation="tenant-b")
            and sibling["instance"] == targets["w2"], sibling)
    await edit("c2", sibling, "w2", True, other_tenant=True)
    await denied("c2", "article", {"Replay": original}, "Denied", other_tenant=True)
    await denied("c1", "article", {"Replay": sibling}, "Denied")
    await denied("c2", "article", {"Release": original}, "Denied", other_tenant=True)
    await denied("c1", "article", {"Release": sibling}, "Denied")
    require(await executions("c1") == [6, 4], "cross-tenant dispatch")
    net.record("isolated tenants", primary=original, secondary=sibling, refused=4)

    # A successful durable claim whose receipt never reaches its proposer.
    # Read the commit through the other ingress, then hard-kill the directory.
    epochs = {n: await link(n) for n in NODES[1:]}
    with net.cut(("p1", "w1")):
        claim = asyncio.create_task(denied("c1", "commit-gap", {"Claim": one}, "outcome unknown"))
        try:
            read = await eventually(lambda: request("c2", "commit-gap", "Lookup"),
                                    lambda r: r.get("ok", {}).get("Owner"))
            committed = read["ok"]["Owner"]
            require(committed["instance"] == one, committed)
            require(not claim.done(), "authority must crash with a reply in flight")
            await net.kill("p1")
        finally:
            await claim
    await asyncio.gather(*(link(n, False) for n in NODES[1:]))
    await denied("c1", "article", "Lookup", "Unavailable")
    await denied("c2", "new", {"Claim": two}, "Unavailable")
    await denied("c2", "other", {"Replay": other}, "Unavailable")
    offline = await executions("c1")
    require(offline == [6, 4], "authority outage altered execution")
    net.record("crash after commit", committed=committed, edits=offline)

    start = time.monotonic()
    await net.start("p1")
    await asyncio.gather(*(link(n, previous=e) for n, e in epochs.items()))
    for src in ("c1", "c2"):
        require(await instances(src, 2) == ids, "directory restart rotated a live provider")
        for row in (original, other, lost, committed, winner):
            require(await call(src, row["key"]["key"], "Lookup", "Owner") == row, row)
        require(await second_owner(src) == sibling, "lost second tenant binding")
        await denied(src, "retired", {"Claim": two}, "Closed")
    require(await call("c2", "commit-gap", {"Claim": two}, "Binding") == committed, committed)
    await edit("c2", original, "w1")
    await edit("c1", other, "w2")
    await edit("c2", committed, "w1", True)
    await edit("c1", sibling, "w2", other_tenant=True)
    counts = await executions("c2")
    require(counts == [8, 6], counts)
    net.record("recovered", seconds=round(time.monotonic() - start, 3),
               checked_bindings=6, checked_ingresses=2, edits=counts)

    async def power_loss(stage, key, operation):
        epochs = {n: await link(n) for n in NODES[1:]}
        require(await net.command("p1", {"PauseCommit": stage}) == {"ok": True}, stage)
        pending = asyncio.create_task(denied("c1", key, operation, "outcome unknown"))
        try:
            at = await asyncio.wait_for(net.receive("p1"), 15)
            require(at == {"paused": stage} and not pending.done(), (at, stage))
            await net.kill("p1")
        finally:
            await pending
        await asyncio.gather(*(link(n, False) for n in NODES[1:]))
        await net.start("p1")
        await asyncio.gather(*(link(n, previous=e) for n, e in epochs.items()))
        net.record("power loss", stage=stage, key=key)

    # The complete file in the staging location is not yet the directory.
    await power_loss("Staged", "scratch", {"Claim": one})
    require(await call("c2", "scratch", "Lookup", "Owner") is None, "published pending")
    removable = await binding("c2", "scratch", two)
    # Conversely, a tombstone survives even when close has not yet replied.
    await power_loss("Durable", "scratch", {"Release": removable})
    for src in ("c1", "c2"):
        await denied(src, "scratch", {"Claim": one}, "Closed")
        await denied(src, "scratch", {"Replay": removable}, "Closed", "Stale")
        require(await call(src, "article", "Lookup", "Owner") == original, "lost binding")
        require(await second_owner(src) == sibling, "lost second tenant binding")
    require(await executions("c1") == counts, "crash windows altered executions")
    net.record("commit boundaries verified", edits=counts)

    await inventory("c1", 3, "w1")
    require(await instances("c1", 1) == [one], "withdrawal did not converge")
    await denied("c1", "other", {"Replay": other}, "Unavailable")
    await edit("c2", other, "w2")
    await net.kill("c1")
    await net.kill("w2")
    await asyncio.gather(inventory("w1", 3, "c2"), inventory("c2", 2, "w1"))
    require(await instances("c2", 1) == [one], "unexpected final view")
    await edit("c2", original, "w1")
    net.record("scaled down", remaining=one)

    # Reuse a name, address and peer certificate, with a new activation.
    # A stale binding cannot authorize or silently move the old session.
    prior = await status("p1", "w1")
    await net.kill("w1")
    disconnected = await net.command("p1", {"Link": "w1"})
    await net.start("w1")
    replacement = await status("p1", "w1", previous=prior["epoch"])
    net.record("peer replaced", previous=prior, after_power_cut=disconnected["ok"],
               current=replacement)
    await asyncio.gather(inventory("w1", 1, "c2"), inventory("c2", 3, "w1", generation=2))
    renewed, = await instances("c2", 1)
    require(renewed not in ids, "recycled instance identifier")
    require(await call("c2", "article", {"Claim": renewed}, "Binding") == original, original)
    await denied("c2", "article", {"Replay": original}, "Unavailable")
    await denied("c2", "article", {"Edit": False}, "Unavailable")
    require(await call("c2", "", {"Edits": renewed}, "Count") == 0, "stale dispatch")
    fresh = await binding("c2", "replacement", renewed)
    await edit("c2", fresh, "w1", True)
    require(await call("c2", "", {"Edits": renewed}, "Count") == 1, "duplicate")
    net.record("reincarnated", old=one, new=renewed, stale_executions=0, fresh_executions=1)


async def exercise(mode, binary, env, folder, report):
    events = []
    start = time.monotonic()

    def record(event, **data):
        row = dict(at=round(time.monotonic() - start, 3), event=event, **data)
        events.append(row)
        print(mode, json.dumps(row, ensure_ascii=False), flush=True)

    run = scenario
    if mode == "guest":
        from guests import Guests
        network = Guests
    elif mode == "fanout":
        from fanout import Fleet, scale
        network = Fleet
        run = scale
    else:
        network = Loopback
    net = network(binary, env, folder, record)
    passed = False
    try:
        await net.prepare()
        await run(net)
        passed = True
    finally:
        await net.close()
        if report:
            report.mkdir(parents=True, exist_ok=True)
            artifact = dict(mode=mode, passed=passed, events=events)
            (report / f"{mode}.json").write_text(json.dumps(artifact, indent=2) + "\n")
