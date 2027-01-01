"""A compile failure is not a proof failure. Require a Verus counterexample
for every intentional violation in a private, temporary copy of the proof crate.
"""

from pathlib import Path
import shutil
import sys
import tempfile

from evidence import Report, slug

RULES = "src/rules.rs"
NATIVE = "native/shared/unload.rs"
RECEIPT = "native/dylib/sdk/src/receipt.rs"
BRIDGE = "bridge/src/rules.rs"
PROFILE = "host/src/runtime/rules.rs"
AFFINITY = "sdk/src/affinity_rules.rs"
MUTATIONS = [
    ("retire: reopen on a delayed receipt", BRIDGE, "prior || (active == 0", "(active == 0"),
    ("retire: ignore active bindings", BRIDGE, "prior || (active == 0 &&", "prior || ("),
    ("retire: ignore draining bindings", BRIDGE, "active == 0 && draining == 0", "active == 0"),
    ("retire: ignore pending transfers", BRIDGE, "draining == 0 && ready == 0", "draining == 0"),
    ("profile: allow transfer without a binding", PROFILE, "else { !handoff }", "else { true }"),
    ("profile: drop the trusted issuer", PROFILE, "{ issuer && directory }", "{ directory }"),
    ("profile: drop the binding directory", PROFILE, "{ issuer && directory }", "{ issuer }"),
    ("profile: split the private extension from its store", PROFILE, "        !extension\n", "        true\n"),
    ("profile: ignore the requested directory interface", PROFILE, "        !required || extension\n", "        true\n"),
    ("handoff: allow a stale generation", AFFINITY, " || live != expected {", " {"),
    ("handoff: allow an unrelated deployment key", AFFINITY,
     "if !same_key || !same_activation", "if !same_activation"),
    ("handoff: allow a replacement activation", AFFINITY,
     "if !same_key || !same_activation", "if !same_key"),
    ("handoff: bypass quiescence", AFFINITY,
     "(Phase::Ready, Step::Activate) =>", "(Phase::Ready | Phase::Draining, Step::Activate) =>"),
    ("handoff: ignore the retirement seal", AFFINITY, "if sealed {", "if false {"),
    ("handoff: lose an acknowledged freeze", AFFINITY,
     "Step::Freeze) => Decision::Draining", "Step::Freeze) => Decision::Stale"),
    ("handoff: reuse a generation on resume", AFFINITY,
     "Some(generation + 1)", "Some(generation)"),
    ("handoff: freeze an exhausted generation", AFFINITY,
     "if successor(live).is_none()", "if live == 0"),
    ("bridge: admit a zero heartbeat", BRIDGE, "floor <= heartbeat", "0 <= heartbeat"),
    ("bridge: expire at the first heartbeat", BRIDGE, "&& heartbeat < idle", "&& heartbeat <= idle"),
    ("bridge: accept an unbounded silent connection", BRIDGE, "&& idle <= ceiling", "&& true"),
    ("bridge: couple a long request to link silence", BRIDGE, "&& request <= ceiling", "&& request <= ceiling && request <= idle"),
    ("bridge: accept a zero handshake", BRIDGE, "&& floor <= handshake", "&& true"),
    ("image: turn an unacknowledged submitted write into cancellation", RECEIPT, "    submitted && !read_only\n}", "    false\n}"),
    ("image: mark a failed enqueue as possibly delivered", RECEIPT, "    submitted && !read_only\n}", "    !read_only\n}"),
    ("bridge: let a cached hint sleep past expiry", BRIDGE, "if cached_hint {\n        50", "if cached_hint {\n        100"),
    ("bridge: drop the partial-view recheck", BRIDGE, "partial || budget < 300", "budget < 300"),
    ("bridge: overrun the observation budget", BRIDGE, "        budget / 3\n    }", "        budget / 2\n    }"),
    ("profile: trust an unreviewed replacement", PROFILE,
     "!granted || (root && reviewed)\n}", "!granted || root\n}"),
    ("profile: let a child inherit a role", PROFILE,
     "!granted || (root && reviewed)\n}", "!granted || reviewed\n}"),
    ("profile: reuse a routed activation after an image change", PROFILE,
     "policy_changed || (changed && (granted || owned))", "policy_changed || (changed && owned)"),
    ("profile: rotate an unchanged authority", PROFILE,
     "policy_changed || (changed && (granted || owned))", "policy_changed || granted || (changed && owned)"),
    ("profile: preserve a changed owner policy", PROFILE,
     "policy_changed || (changed && (granted || owned))", "changed && (granted || owned)"),
    ("receipt: publish an unchanged request", PROFILE,
     "edited || !same_image || !same_version\n}", "edited || same_image || !same_version\n}"),
    ("receipt: keep a plan across a version change", PROFILE,
     "edited || !same_image || !same_version\n}", "edited || !same_image\n}"),
    ("receipt: acknowledge a live image", PROFILE,
     "else if live {\n        UpdateStage::Pending", "else if live {\n        UpdateStage::Completed"),
    ("receipt: treat quarantine as a completed release", PROFILE,
     "else if isolated {\n        UpdateStage::Failed", "else if isolated {\n        UpdateStage::Completed"),
    ("profile: accept a plan after its generation ended", PROFILE,
     "!conditional || (issued && same_inputs)", "!conditional || same_inputs"),
    ("profile: accept changed plan inputs", PROFILE,
     "!conditional || (issued && same_inputs)", "!conditional || issued"),
    ("profile: accept a changed provider budget", PROFILE,
     "same_provider && same_execution && same_bridge\n}", "same_execution && same_bridge\n}"),
    ("profile: accept a changed execution budget", PROFILE,
     "same_provider && same_execution && same_bridge\n}", "same_provider && same_bridge\n}"),
    ("profile: accept a changed bridge configuration", PROFILE,
     "same_provider && same_execution && same_bridge\n}", "same_provider && same_execution\n}"),
    ("bridge: confuse equal names with different image contracts", BRIDGE,
     "address && schema && issuer && target && offered", "address && issuer && target && offered"),
    ("bridge: mix binding targets", BRIDGE,
     "issuer && target && offered >= requested", "issuer && offered >= requested"),
    ("bridge: ignore the method grant", BRIDGE,
     "offered >= requested && methods\n}", "offered >= requested\n}"),
    ("bridge: cache an inconclusive result for a new request", BRIDGE,
     "    locating && overlapping && unchanged\n}", "    locating && unchanged\n}"),
    ("bridge: share an inconclusive search across permission changes", BRIDGE,
     "    locating && overlapping && unchanged\n}", "    locating && overlapping\n}"),
    ("bridge: skip retirement for a grant not yet visible", BRIDGE,
     "!(pending || granted || imports || plugins || topics)", "!(pending || imports || plugins || topics)"),
    ("bridge: forget pending retirement", BRIDGE,
     "!(pending || granted || imports || plugins || topics)", "!(granted || imports || plugins || topics)"),
    ("bridge: repeatedly skip a deferred provider", BRIDGE,
     "total - (deferred - start)", "start"),
    ("bridge: infer absence from partial results", BRIDGE,
     "grants != 0 && grants == confirmed && unanswered == 0", "grants != 0 && unanswered == 0"),
    ("bridge: reuse a sample after grant changes", BRIDGE,
     "fresh && unchanged && (!locating", "fresh && (!locating"),
    ("bridge: retain unbound calls during drain", BRIDGE,
     "!draining || (retain_bound && bound_call)\n}",
     "!draining || retain_bound\n}"),
    ("bridge: retain bound calls without host opt-in", BRIDGE,
     "!draining || (retain_bound && bound_call)\n}",
     "!draining || bound_call\n}"),
    ("bridge: accept a stale binding generation", BRIDGE,
     "same_key && same_instance && offered > 0 && live == offered\n}",
     "same_key && same_instance && offered > 0\n}"),
    ("bridge: accept a binding for another instance", BRIDGE,
     "same_key && same_instance && offered > 0 && live == offered\n}",
     "same_key && offered > 0 && live == offered\n}"),
    ("bridge: accept a binding from another domain or key", BRIDGE,
     "same_key && same_instance && offered > 0 && live == offered\n}",
     "same_instance && offered > 0 && live == offered\n}"),
    ("bridge: install a withdrawn source result", BRIDGE, "current\n        && bounded", "bounded"),
    ("bridge: skip the source capacity", BRIDGE, "current\n        && bounded", "current"),
    ("bridge: reuse another inventory at the same revision", BRIDGE, "exact_relist && revision == previous", "revision == previous"),
    ("bridge: permit source revision zero", BRIDGE, "&& previous != 0))", "))"),
    ("pair unrelated providers", RULES, "!shadowed && same_name && same_provider", "!shadowed && same_name"),
    ("bridge: roll back a pending removal", BRIDGE, "revision > pending || (revision == pending && identical)", "revision >= pending"),
    ("bridge: ignore instance rotation", BRIDGE, "requested && same_instance && !draining\n}", "requested && !draining\n}"),
    ("bridge: reuse withdrawn export", BRIDGE, "epoch == live_epoch && lease == live_lease\n}", "epoch == live_epoch\n}"),
    ("ignore unclassified handlers", RULES, "!configured && classified && has_async\n}", "!configured && has_async\n}"),
    ("widen a plugin with no async work", RULES,
     "!configured && classified && has_async\n}", "!configured && classified\n}"),
    ("renew a cold trial without a product ceiling", RULES,
     "channel_bound(maximum, first)", "maximum"),
    ("exceed one feedback round", RULES, "channel_bound(current, maximum - current)", "maximum - current"),
    ("expand without memory headroom", RULES, "resident > 0 && free >= resident\n}", "resident > 0\n}"),
    ("discover without a product grant", RULES,
     "    committed && granted && !declared && !own", "    committed && !declared && !own"),
    ("bridge: accept a handshake begun before suspension", BRIDGE, "started == current && !suspended", "!suspended"),
    ("release an expired grant before removing its target", RULES,
     "    !revoked || selected\n}", "    !revoked\n}"),
    ("bridge: allow old snapshot", BRIDGE, "&& incoming > seen", "&& incoming >= seen"),
    ("bridge: remove another connection", BRIDGE, "active != 0 && active == sender", "active != 0"),
    ("bridge: ignore buffered bytes", BRIDGE, "cost <= limit - current", "cost <= limit"),
    ("bridge: deliver a response from another lease", BRIDGE, "active == offered && permitted", "permitted"),
    ("bridge: import over a private service", BRIDGE, "!isolated && !reserved && hops > 0", "!reserved && hops > 0"),
    ("bridge: loop an export", BRIDGE, "permitted && !returns && hops < maximum", "permitted && hops < maximum"),
    ("bridge: publish through denied ingress", BRIDGE, "outbound && (!automatic || inbound)\n}", "outbound\n}"),
    ("bridge: route to a missing listener", BRIDGE, "receiver && !excluded && advertised\n}", "receiver && !excluded\n}"),
    ("bridge: dispatch to a second live route", BRIDGE, "compatible && online && !already_selected\n}", "compatible && online\n}"),
    ("bridge: recycle a revoked lease", BRIDGE, "offered > previous || same", "offered >= previous || same"),
    ("bridge: let an event overtake emit", BRIDGE, "nested || preceding <= delivered", "nested || preceding >= delivered"),
    ("round the last stripe above its budget", RULES,
     "if extra > 2 { n + 1 } else { n }", "if extra > 1 { n + 1 } else { n }"),
    ("ignore a flexible waiter on local return", RULES,
     "    !changing && !flexible && count > 0", "    !changing && count > 0"),
    ("misread a binding provider quota as spare capacity", RULES,
     "(active < maximum || width <= active / count)", "(active <= maximum || width <= active / count)"),
    ("hand off directly to a draining replica", RULES,
     "    !changing && !routed && !joint", "    !routed && !joint"),
    ("bypass the ordered route index", RULES,
     "    !changing && !routed && !joint", "    !changing && !joint"),
    ("handoff with a free serial peer", RULES,
     "width == 1 && active == count))\n}", "width == 1 && active <= count))\n}"),
    ("lend a provider slot to another plugin", RULES, "    same_owner && same_caller && same_view && same_request\n",
     "    same_caller && same_view && same_request\n"),
    ("overfill the finite async window", RULES, "        io < window\n", "        io <= window\n"),
    ("admit a blocking job at its limit", RULES, "total - io < workers", "total - io <= workers"),
    ("ignore the first withdrawal on a pinned call", RULES,
     "    !withdrawals\n}", "    true\n}"),
    ("miss the final retirement wake", RULES,
     "    last && closed\n}", "    last && !closed\n}"),
    ("double spend a local budget", RULES,
     "    !delegated && running == 0 && waiting == 0", "    running == 0 && waiting == 0"),
    ("delegate before draining the queue", RULES,
     "    !delegated && running == 0 && waiting == 0", "    !delegated && running == 0"),
    ("close the tasks of retained registrations", RULES,
     "    live != 0 && live == departing", "    live != 0"),
    ("reuse a replaced provider after config acceptance", RULES,
     "    eligible && (!changed || (updating && accepted))", "    (eligible && !changed) || (updating && accepted)"),
    ("activate a checked but unavailable service", RULES,
     "    present && checked && !disposed", "    present && !disposed"),
    ("restart the parent on a dynamic lookup", RULES, "required || !dynamic", "true"),
    ("keep a disposed fiber", RULES, "    same_registration && same_sources && !disposed", "    same_registration && same_sources"),
    ("renew an allowance on a full refill", RULES,
     "current - last > width", "current - last >= width"),
    ("ignore a rising service lower bound", RULES,
     "    first <= low && first > second", "    first > second"),
    ("ignore a due fair turn", RULES, "phase != 0 && highest > 1", "highest > 1"),
    ("discard the first fair opportunity", RULES,
     "if phase + 1 == width { 0 } else { phase + 1 }", "phase + 1"),
    ("spend a reserved slot when demand is tight", RULES,
     "flexible > capacity - pinned", "flexible >= capacity - pinned"),
    ("ignore the host channel ceiling", RULES, "if provider < host { provider } else { host }", "provider"),
    ("ignore queue depth", RULES, "if count >= capacity {", "if count > capacity {"),
    ("omit queued payload", RULES, "reserve(used, bytes, budget)", "reserve(0, bytes, budget)"),
    ("route to draining replica", RULES, "index < ready && local < per_replica && active < maximum\n}", "local < per_replica && active < maximum\n}"),
    ("overbook one handler", RULES, "local < per_replica && active < maximum\n}", "local <= per_replica && active < maximum\n}"),
    ("allow a quarantined activation", NATIVE, "    !blocked && count < limit", "    count < limit"),
    ("overspend the native image budget", NATIVE, "size <= budget - used", "size <= budget"),
    ("unload while a code reference survives", NATIVE, "holders == 1 && joined && stopped",
     "joined && stopped"),
    ("accept unobservable native release", NATIVE, "success && matches!(mapped, Some(false))",
     "success && !matches!(mapped, Some(true))"),
    ("skip task drain", "verification/native_unload.rs", "if !s.open && s.calls == 0 && s.tasks == 0 =>",
     "if !s.open && s.calls == 0 =>"),
    ("skip native TLS join", "verification/native_unload.rs",
     "if s.stopped && !s.tls && !s.joined =>", "if s.stopped && !s.joined =>"),
    ("accept a stale catalog", RULES, "else if !p.catalog {", "else if false {"),
    ("forget cleanup", RULES, "    stack.pop()", "    None"),
    ("repeat one cleanup slot", "verification/cleanup_order.rs",
     "s.completed.push(s.current.unwrap())", "s.completed.push(0)"),
    ("miss a call admission", RULES, "    gate.calls += 1;", "    gate.calls += 0;"),
    ("leak a completed call", RULES, "    gate.calls -= 1;", "    gate.calls -= 0;"),
    ("leave retirement open", RULES, "    gate.closed = true;", "    gate.closed = false;"),
    ("signal idle early", RULES, "Some((gate.calls == 0, gate.closed))",
     "Some((gate.calls <= 1, gate.closed))"),
    ("drop registration", RULES, "    slot.take()", "    None"),
    ("retry after failed cleanup", RULES, "if !clean || reviewed || tried {", "if reviewed || tried {"),
    ("skip a predecessor", RULES, "enabled = enabled && active[provider]",
     "enabled = enabled || active[provider]"),
    ("cross isolation", RULES, "    offered && !isolated && !withdrawn",
     "    offered && !withdrawn"),
    ("keep access after reparenting", RULES, "    same_provider && same_parent_grant\n}\n\n#[cfg_attr",
     "    same_provider\n}\n\n#[cfg_attr"),
    ("revive an inherited handle", RULES, "    same_binding && issued == current && (!issued || same_grant)",
     "    same_binding && issued == current"),
    ("admit revoked", RULES, "    !revoked && (previously_admitted || !closed)",
     "    previously_admitted || !closed"),
    ("invert priority", RULES, "if targets[offset] {", "if !targets[offset] {"),
    ("release dependency early", RULES, "    Some(*remaining == 0)", "    Some(*remaining <= 1)"),
    ("reverse startup order", "verification/ordering.rs",
     "Some(seq![v] + tail.unwrap())", "Some(tail.unwrap().push(v))"),
    ("reuse an expired grant", "verification/scope_proof.rs",
     "Grant { path, serial: g.serial + 1 }", "Grant { path, serial: g.serial }"),
    ("publish stale", RULES, "else if p.base != p.current {", "else if p.base > p.current {"),
    ("release with child pin", RULES, "    closed && calls == 0 && tasks_idle && pins == 1 && !held",
     "    closed && calls == 0 && tasks_idle && !held"),
    ("release before retirement", RULES, "    closed && calls == 0 && tasks_idle && pins == 1 && !held",
     "    calls == 0 && tasks_idle && pins == 1 && !held"),
    ("forget wake during cleanup", RULES, "    state.notified = state.running;",
     "    state.notified = false;"),
    ("miss next cleanup poll", RULES, "    state.running = state.notified;",
     "    state.running = false;"),
    ("replay report", RULES, "    current_incarnation && incoming > applied",
     "    current_incarnation && incoming >= applied"),
    ("tie listener positions", RULES, "(true, position, registration)", "(true, position, 0)"),
    ("overcommit", RULES, "amount > limit - used {", "amount > limit {"),
    ("reuse after changing an import", RULES, "!same_edges || !same_imports || !same_routes",
     "!same_edges || !same_routes"),
    ("exhaust revisions early", RULES, "if current == u64::MAX {", "if current >= u64::MAX - 1 {"),
    ("redirect an old call", "verification/snapshots.rs", "    s.views[s.leases[id]]", "    s.views[s.head]"),
    ("reuse a pre-resolved destination after withdrawal", "verification/snapshots.rs",
     "&& !s.revoked.contains(cached.unwrap())", ""),
    ("miscount callers in another view", "verification/admissions.rs",
     "s.leases.dom().filter(|id:nat| s.leases[id] == rev)", "s.leases.dom()"),
    ("release with pending work", "verification/ownership.rs",
     "Action::Release if s.closed && idle(s) && !s.running && !s.parked && s.pending == 0 =>",
     "Action::Release if s.closed && idle(s) && !s.running && !s.parked =>"),
    ("revoke another scope", "verification/scope_proof.rs",
     "!(key.scope == scope && key.owner == owner)", "!(key.owner == owner)"),
    ("accept a borrowed owner identity", RULES, "    current && live && direct && !reviewed && authorized_owner",
     "    current && live && direct && !reviewed"),
    ("transfer an old request", RULES, "    same_instance && same_grant && retained",
     "    same_grant && retained"),
    ("ignore a child's explicit opt-out", RULES, "    registered && runtime.unwrap_or(default)",
     "    registered && default"),
    ("use group as scalar", RULES, "    contract_matches && group == requested_group",
     "    contract_matches"),
    ("ignore metadata isolation", RULES, "    inherited_provider && !isolated",
     "    inherited_provider"),
    ("resume a stale future", RULES, "else if base != current {", "else if false {"),
    ("miss loss and recovery", RULES, "else if changed {", "else if false {"),
    ("merge another import's policy", "verification/extensions.rs",
     "    scope + value(rules,key)", "    scope"),
    ("reuse revoked declaration", "verification/extensions.rs",
     "    declared.contains(edge) && live.contains(edge.caller)", "    live.contains(edge.caller)"),
    ("use updated metadata for a pinned call", "verification/snapshots.rs",
     "policy(layers,v.import_policies,edge)", "policy(layers,s.views[s.head].import_policies,edge)"),
    ("ignore withdrawn caller when entering a pinned service", "verification/snapshots.rs",
     "v.imports.contains(edge) && !s.revoked.contains(edge.caller)", "v.imports.contains(edge)"),
    ("keep the registrations of an orphan", "verification/extensions.rs",
     "k.owner < active.len() && active[k.owner as int]", "k.owner < active.len()"),
]


def proof_id(label):
    return "proof." + slug(label)


def check(verus: str, selected=None, report=None) -> None:
    report = report or Report()
    cases = [case for case in MUTATIONS if selected is None or proof_id(case[0]) in selected]
    # Check the selected markers before starting the proofs and then use that snapshot.
    sources = {name: Path(name).read_text() for _, name, *_ in cases}
    for label, name, original, replacement in cases:
        if original == replacement or sources[name].count(original) != 1:
            raise SystemExit(f"{label}: update mutation after changing {name}")
    with tempfile.TemporaryDirectory(prefix="kernel-mutations-") as temporary:
        scratch = Path(temporary)
        (scratch / "src").mkdir()
        (scratch / "verification").mkdir()
        shutil.copyfile(RULES, scratch / RULES)
        (scratch / NATIVE).parent.mkdir(parents=True)
        shutil.copyfile(NATIVE, scratch / NATIVE)
        (scratch / RECEIPT).parent.mkdir(parents=True)
        shutil.copyfile(RECEIPT, scratch / RECEIPT)
        (scratch / BRIDGE).parent.mkdir(parents=True)
        shutil.copyfile(BRIDGE, scratch / BRIDGE)
        (scratch / PROFILE).parent.mkdir(parents=True)
        shutil.copyfile(PROFILE, scratch / PROFILE)
        (scratch / AFFINITY).parent.mkdir(parents=True)
        shutil.copyfile(AFFINITY, scratch / AFFINITY)
        for source in Path("verification").glob("*.rs"):
            shutil.copyfile(source, scratch / source)
        for label, name, original, replacement in cases:
            key = proof_id(label)
            source = sources[name]
            (scratch / name).write_text(source.replace(original, replacement))
            try:
                report.run(key, [verus, "--no-cheating", "--crate-type", "lib",
                                 "--triggers-mode", "silent", scratch / "verification/kernel_proof.rs"],
                           cwd=scratch, timeout=90, kind="verus", mutation=True)
            finally:
                (scratch / name).write_text(source)
            print(f"Rejected mutation: {label}", flush=True)
    print(f"{len(cases)} mutations rejected by verification")


if __name__ == "__main__":
    check(str(Path(sys.argv[1]).resolve(strict=True)))
