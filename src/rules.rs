//! Executable policy shared with the Verus proof crate. Only contracts are ghost code.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn may_dispatch(admitted: bool, closed: bool, revoked: bool) -> bool {
    !revoked && (!closed || admitted)
}
pub open spec fn drained(calls: int, tasks_idle: bool, leases: int, held: bool) -> bool {
    calls == 0 && tasks_idle && leases == 1 && !held
}
pub open spec fn inherit_allowed(isolated: bool, offered: bool, withdrawn: bool) -> bool {
    !isolated && offered && !withdrawn
}
pub open spec fn visible_policy(injected: bool, redeclared: bool) -> bool {
    !(injected && redeclared)
}
pub open spec fn same_access(same_provider: bool, same_parent_grant: bool) -> bool {
    same_provider && same_parent_grant
}
pub open spec fn authorized(same_binding: bool, issued: bool, current: bool, same_grant: bool) -> bool {
    same_binding && ((!issued && !current) || (issued && current && same_grant))
}
pub(crate) open spec fn publishable(p: Publication) -> bool {
    p.open && p.parents && p.catalog && p.base == p.current && !p.unavailable && !p.changed && p.room
}

pub open spec fn retry_allowed(clean: bool, reviewed: bool, tried: bool, stale_child: bool, alternative: bool) -> bool {
    clean && !reviewed && !tried && (stale_child || alternative)
}

pub open spec fn listener_order(prepend: bool, position: int, slot: int) -> (bool,int,int) {
    if prepend { (false, usize::MAX as int - position, usize::MAX as int - slot) }
    else { (true, position, slot) }
}
}

/// Prepends run first in reverse order. Ordinary listeners follow the target plan.
#[cfg_attr(verus_keep_ghost, verus_spec(key =>
    ensures
        key.0 == !prepend,
        (key.0, key.1 as int, key.2 as int) == listener_order(prepend,position as int,registration as int),
        prepend ==> key.1 as int + position as int == usize::MAX as int,
        prepend ==> key.2 as int + registration as int == usize::MAX as int,
        !prepend ==> key.1 == position && key.2 == registration,
))]
pub(crate) fn listener_key(
    prepend: bool,
    position: usize,
    registration: usize,
) -> (bool, usize, usize) {
    if prepend {
        (false, usize::MAX - position, usize::MAX - registration)
    } else {
        (true, position, registration)
    }
}

/// A different scope, import, routing edge or provider identity forces a
/// restart. The first cause is stable and is also used by assembly previews.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum Restart {
    Withdrawn,
    Configuration,
    Topology,
    Provider,
}

#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_none() <==> !withdrawn && same_config && same_edges && same_imports && same_routes && kept,
        matches!(r, Some(Restart::Withdrawn)) <==> withdrawn,
        matches!(r, Some(Restart::Configuration)) <==> !withdrawn && !same_config,
        matches!(r, Some(Restart::Topology)) <==> !withdrawn && same_config && !(same_edges && same_imports && same_routes),
        matches!(r, Some(Restart::Provider)) <==> !withdrawn && same_config && same_edges && same_imports && same_routes && !kept,
))]
pub(crate) fn restart_reason(
    withdrawn: bool,
    same_config: bool,
    same_edges: bool,
    same_imports: bool,
    same_routes: bool,
    kept: bool,
) -> Option<Restart> {
    if withdrawn {
        Some(Restart::Withdrawn)
    } else if !same_config {
        Some(Restart::Configuration)
    } else if !same_edges || !same_imports || !same_routes {
        Some(Restart::Topology)
    } else if !kept {
        Some(Restart::Provider)
    } else {
        None
    }
}

#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_some() <==> current < u64::MAX,
        r.is_some() ==> r.unwrap() as int == current as int + 1,
))]
pub(crate) fn successor(current: u64) -> Option<u64> {
    if current == u64::MAX {
        None
    } else {
        Some(current + 1)
    }
}

/// Only removing the old choice releases a host revocation. Task failures
/// remain subject to the independent availability observation protocol.
#[cfg_attr(verus_keep_ghost, verus_spec(keep =>
    ensures keep <==> !revoked || selected,
))]
pub(crate) fn keep_hold(revoked: bool, selected: bool) -> bool {
    !revoked || selected
}

/// Only a complete rollback can be followed by another activation attempt.
/// A reviewed plan may not silently change its selected implementation.
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r == retry_allowed(clean, reviewed, tried, stale_child, alternative),
        (!clean || reviewed || tried) ==> !r,
        r && !stale_child ==> alternative,
))]
pub(crate) fn can_retry(
    clean: bool,
    reviewed: bool,
    tried: bool,
    stale_child: bool,
    alternative: bool,
) -> bool {
    if !clean || reviewed || tried {
        return false;
    }
    stale_child || alternative
}

/// A service blocked at this boundary must never fall back to an ancestor.
#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures
        result <==> !isolated && offered && !withdrawn,
        result == inherit_allowed(isolated, offered, withdrawn),
        isolated ==> !result,
        withdrawn ==> !result,
))]
pub(crate) fn inherit(isolated: bool, offered: bool, withdrawn: bool) -> bool {
    offered && !isolated && !withdrawn
}

/// Only the direct, active owner in the admitted revision may change a grant.
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> current && live && direct && !reviewed && authorized_owner,
))]
pub(crate) fn may_edit_child(
    current: bool,
    live: bool,
    direct: bool,
    reviewed: bool,
    authorized_owner: bool,
) -> bool {
    current && live && direct && !reviewed && authorized_owner
}

/// A runtime override is a resource of the instance that requested it.
#[cfg_attr(verus_keep_ghost, verus_spec(keep =>
    ensures keep <==> same_instance && same_grant && retained,
))]
pub(crate) fn keep_child_request(same_instance: bool, same_grant: bool, retained: bool) -> bool {
    same_instance && same_grant && retained
}

/// Only a registered parent can request a child. A live instance can
/// explicitly opt out of a default declared in its manifest.
#[cfg_attr(verus_keep_ghost, verus_spec(want =>
    ensures
        !registered ==> !want,
        registered && runtime.is_some() ==> want == runtime.unwrap(),
        registered && runtime.is_none() ==> want == default,
))]
pub(crate) fn wants_child(registered: bool, default: bool, runtime: Option<bool>) -> bool {
    registered && runtime.unwrap_or(default)
}

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> contract_matches && group == requested_group,
))]
pub(crate) fn import_allowed(contract_matches: bool, group: bool, requested_group: bool) -> bool {
    contract_matches && group == requested_group
}

/// After authorizing the group, expose its entire ordered route or no members.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(count =>
    ensures
        count <= configured,
        isolated ==> count == 0,
        !isolated ==> count == configured,
))]
pub(crate) fn visible_group_size(configured: usize, isolated: bool) -> usize {
    if isolated { 0 } else { configured }
}

/// One-hop paired clients require two co-located named imports.
/// A private shadow is not part of the installed pair.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> same_name && !shadowed && same_provider,
))]
pub(crate) fn paired_imports(same_name: bool, shadowed: bool, same_provider: bool) -> bool {
    !shadowed && same_name && same_provider
}

/// An optional runtime lookup is not a general fallback for a failed import.
/// In particular it cannot turn a group member into a standalone import.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> committed && granted && !declared && !own,
))]
pub(crate) fn discovery_allowed(committed: bool, granted: bool, declared: bool, own: bool) -> bool {
    committed && granted && !declared && !own
}

#[cfg_attr(verus_keep_ghost, verus_spec(inherit =>
    ensures inherit <==> inherited_provider && !isolated,
))]
pub(crate) fn inherit_policy(inherited_provider: bool, isolated: bool) -> bool {
    inherited_provider && !isolated
}

/// A local declaration replaces the import's metadata, never an intercept.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(keep =>
    ensures keep == visible_policy(injected, redeclared),
))]
pub(crate) fn keep_policy_layer(injected: bool, redeclared: bool) -> bool {
    !injected || !redeclared
}

#[cfg_attr(verus_keep_ghost, verus_spec(keep =>
    ensures keep == same_access(same_provider,same_parent_grant),
))]
pub(crate) fn retain_grant(same_provider: bool, same_parent_grant: bool) -> bool {
    same_provider && same_parent_grant
}

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok == authorized(same_binding,issued,current,same_grant),
        ok ==> same_binding && issued == current,
        ok && issued ==> same_grant,
))]
pub(crate) fn handle_authorized(
    same_binding: bool,
    issued: bool,
    current: bool,
    same_grant: bool,
) -> bool {
    same_binding && issued == current && (!issued || same_grant)
}

#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures
        result <==> closed && calls == 0 && tasks_idle && pins == 1 && !held,
        result == (closed && drained(calls as int, tasks_idle, pins as int, held)),
        (!closed || calls > 0 || !tasks_idle || pins > 1 || held) ==> !result,
))]
pub(crate) fn may_reclaim(
    closed: bool,
    calls: usize,
    tasks_idle: bool,
    pins: usize,
    held: bool,
) -> bool {
    closed && calls == 0 && tasks_idle && pins == 1 && !held
}

/// One poller per cleanup driver. A wake during polling is latched, including
/// when it arrives between the last poll and the return of the parked job.
#[derive(Default)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) struct PollState {
    pub(crate) running: bool,
    pub(crate) notified: bool,
}

#[cfg(verus_keep_ghost)]
verus! {
pub(crate) open spec fn wake_step(before: PollState, after: PollState, enter: bool) -> bool {
    enter == !before.running && after.running && after.notified == before.running
}
pub(crate) open spec fn poll_step(before: PollState, after: PollState, again: bool) -> bool {
    again == before.notified && after.running == again && !after.notified
}
}

#[cfg_attr(verus_keep_ghost, verus_spec(enter =>
    ensures wake_step(*old(state), *final(state), enter),
))]
pub(crate) fn request_poll(state: &mut PollState) -> bool {
    let first = !state.running;
    state.notified = state.running;
    state.running = true;
    first
}

#[cfg_attr(verus_keep_ghost, verus_spec(again =>
    ensures poll_step(*old(state), *final(state), again),
))]
pub(crate) fn finish_poll(state: &mut PollState) -> bool {
    state.running = state.notified;
    state.notified = false;
    state.running
}

/// Pick the first eligible alternative, or return the slice length.
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r <= targets.len(),
        r < targets.len() ==> targets@[r as int],
        forall|i: int| 0 <= i < r ==> !targets@[i],
))]
pub(crate) fn first_eligible(targets: &[bool]) -> usize {
    let mut offset = 0usize;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            offset <= targets.len(),
            forall|i: int| 0 <= i < offset ==> !targets@[i],
        decreases targets.len() - offset,
    ))]
    while offset < targets.len() {
        if targets[offset] {
            return offset;
        }
        offset += 1;
    }
    offset
}

/// Each completed provider accounts for one distinct predecessor edge.
/// Only the last edge may move the consumer to the ready set.
#[cfg_attr(verus_keep_ghost, verus_spec(ready =>
    ensures
        ready.is_some() == (*old(remaining) > 0),
        ready.is_none() ==> *final(remaining) == 0,
        ready.is_some() ==> *final(remaining) as int + 1 == *old(remaining) as int,
        ready.is_some() ==> ready.unwrap() == (*final(remaining) == 0),
))]
pub(crate) fn complete_edge(remaining: &mut usize) -> Option<bool> {
    if *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    Some(*remaining == 0)
}

/// Reserve only if the new total fits. Saturation is a rejection, not a wrap.
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_some() <==> used as int + amount as int <= limit as int,
        r.is_some() ==> r.unwrap() as int == used as int + amount as int,
        r.is_some() ==> r.unwrap() <= limit,
))]
pub(crate) fn reserve(used: usize, amount: usize, limit: usize) -> Option<usize> {
    if used > limit || amount > limit - used {
        None
    } else {
        Some(used + amount)
    }
}

/// A product may tighten a provider budget, never widen it.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(limit =>
    ensures
        limit <= provider && limit <= host,
        limit == provider || limit == host,
        provider > 0 && host > 0 ==> limit > 0,
))]
pub(crate) fn channel_bound(provider: usize, host: usize) -> usize {
    if provider < host { provider } else { host }
}

/// One provider budget covers all of its typed service and listener entries.
/// Unknown entry semantics, an explicit policy or no async work prevent inference.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> !configured && classified && has_async,
))]
pub(crate) fn infer_async_policy(configured: bool, classified: bool, has_async: bool) -> bool {
    !configured && classified && has_async
}

/// An operator-approved adaptive budget permits further cold checkpoints.
/// All other cold trials stop at the original CPU-based ceiling.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures result <= maximum,
        !approved ==> result <= first,
        approved ==> result == maximum,
        result == first || result == maximum,
))]
pub(crate) fn cold_ceiling(maximum: usize, first: usize, approved: bool) -> usize {
    if approved {
        maximum
    } else {
        channel_bound(maximum, first)
    }
}

/// A successful saturated round may add at most one extra window.
/// The declared reentrancy limit is always authoritative.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    requires 0 < base <= current, current <= maximum,
    ensures base <= result <= maximum,
        result as int <= current as int * 2,
        proposal < base ==> result == base,
        base <= proposal <= maximum && proposal as int <= current as int * 2 ==> result == proposal,
))]
pub(crate) fn probe_width(base: usize, current: usize, proposal: usize, maximum: usize) -> usize {
    let wanted = if proposal < base { base } else { proposal };
    let extra = channel_bound(current, maximum - current);
    channel_bound(wanted, current + extra)
}

#[cfg(any(all(feature = "scheduling", target_os = "linux"), verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> resident > 0 && free >= resident,
))]
pub(crate) fn growth_room(free: u64, resident: u64) -> bool {
    resident > 0 && free >= resident
}

/// A channel has exactly one dispatch owner. With all fast credits collected,
/// change ownership under the provider lock only when the queue is drained.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> !delegated && running == 0 && waiting == 0,
))]
pub(crate) fn can_delegate(delegated: bool, running: usize, waiting: usize) -> bool {
    !delegated && running == 0 && waiting == 0
}

/// One atomic queue decision under the scheduler lock. Reject either limit
/// without changing the other counter, including at usize::MAX.
#[cfg(any(feature = "scheduling", feature = "transport", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures
        result.is_some() <==> count < capacity && used as int + bytes as int <= budget as int,
        result.is_some() ==> result.unwrap().0 as int == count as int + 1,
        result.is_some() ==> result.unwrap().1 as int == used as int + bytes as int,
        result.is_some() ==> result.unwrap().0 <= capacity && result.unwrap().1 <= budget,
))]
pub(crate) fn enqueue(
    count: usize,
    capacity: usize,
    used: usize,
    bytes: usize,
    budget: usize,
) -> Option<(usize, usize)> {
    if count >= capacity {
        return None;
    }
    Some((count + 1, reserve(used, bytes, budget)?))
}

/// Both kinds of unbuffered caller draw from one sender budget. A missing
/// byte bound uses u128::MAX so even a full usize payload can wait behind
/// another. Subtract only after checking the current charge.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> waiting < capacity && used as int + bytes as int <= budget as int,
))]
pub(crate) fn sender_room(
    waiting: usize,
    capacity: usize,
    used: u128,
    bytes: usize,
    budget: u128,
) -> bool {
    waiting < capacity && used <= budget && bytes as u128 <= budget - used
}

/// A synchronous continuation may use only its own provider's active
/// reservation, issued in this consumer's view of the same request.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> same_owner && same_caller && same_view && same_request,
))]
pub(crate) fn continuation_allowed(
    same_owner: bool,
    same_caller: bool,
    same_view: bool,
    same_request: bool,
) -> bool {
    same_owner && same_caller && same_view && same_request
}

/// A finite future occupies a task slot, never a blocking worker. Both
/// classes use the same pending queue and outer task quota.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> io <= total && total < usize::MAX &&
            (if blocking { (total as int - io as int) < workers as int } else { io < window }),
        ok ==> total as int + 1 <= usize::MAX as int,
        ok && blocking ==> total as int - io as int + 1 <= workers as int,
        ok && !blocking ==> io as int + 1 <= window as int,
))]
pub(crate) fn finite_slot(
    total: usize,
    io: usize,
    blocking: bool,
    workers: usize,
    window: usize,
) -> bool {
    if io > total || total == usize::MAX {
        return false;
    }
    if blocking {
        total - io < workers
    } else {
        io < window
    }
}

/// A draining or unprovisioned handler is never eligible.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> index < ready && local < per_replica && active < maximum,
        ok ==> local as int + 1 <= per_replica as int && active as int + 1 <= maximum as int,
))]
pub(crate) fn slot_available(
    index: usize,
    ready: usize,
    local: usize,
    per_replica: usize,
    active: usize,
    maximum: usize,
) -> bool {
    index < ready && local < per_replica && active < maximum
}

/// Four cache-line separated windows partition an existing budget. No
/// multiplication or rounded-up total, even at usize::MAX.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(w =>
    ensures
        w.0 as int + w.1 as int + w.2 as int + w.3 as int == total,
        w.0 >= w.1 && w.1 >= w.2 && w.2 >= w.3,
        w.0 as int <= w.3 as int + 1,
        total >= 4 ==> w.3 > 0,
))]
pub(crate) fn credit_windows(total: usize) -> (usize, usize, usize, usize) {
    let n = total / 4;
    let extra = total % 4;
    (
        if extra > 0 { n + 1 } else { n },
        if extra > 1 { n + 1 } else { n },
        if extra > 2 { n + 1 } else { n },
        n,
    )
}

/// Giving the same slot to the next ordinary waiter preserves both
/// counts. It must be the only possible choice and not be draining.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> !changing && !routed && !joint && count > 0 &&
            (count == 1 || (width == 1 && active == count)),
        ok && count > 1 ==> active == count && width == 1,
))]
pub(crate) fn direct_handoff(
    count: usize,
    width: usize,
    active: usize,
    changing: bool,
    routed: bool,
    joint: bool,
) -> bool {
    !changing && !routed && !joint && count > 0 && (count == 1 || (width == 1 && active == count))
}

/// With no flexible head, a return can only enable its own lane unless
/// the provider budget (not the physical slots) was the limiting factor.
/// The queue was work-conserving immediately before this return.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> !changing && !flexible && count > 0 &&
            (active < maximum || width as int <= active as int / count as int),
        ok && active >= maximum ==> count > 0 && width as int <= active as int / count as int,
))]
pub(crate) fn local_route(
    changing: bool,
    flexible: bool,
    active: usize,
    maximum: usize,
    count: usize,
    width: usize,
) -> bool {
    !changing && !flexible && count > 0 && (active < maximum || width <= active / count)
}

/// An unassigned head may consume a slot needed by a pinned head iff
/// demand exceeds the currently dispatchable capacity. Avoid adding the
/// two counts: either may be at the platform limit.
#[cfg(any(feature = "scheduling", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> pinned as int + flexible as int > capacity as int,
))]
pub(crate) fn covered_slot_allowed(capacity: usize, pinned: usize, flexible: usize) -> bool {
    pinned > capacity || flexible > capacity - pinned
}

/// A work-conserving host reserves one turn per window for the oldest
/// runnable target. Other turns may address a binding local capacity.
#[cfg(any(feature = "transport", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> phase > 0 && highest > 1 && highest >= host_rounds,
        phase == 0 ==> !ok,
))]
pub(crate) fn prefer_pressure(phase: usize, highest: usize, host_rounds: usize) -> bool {
    phase != 0 && highest > 1 && highest >= host_rounds
}

/// Only a burst larger than a whole window can reset this baseline.
#[cfg(any(feature = "transport", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    requires last <= current,
    ensures
        current as int - last as int <= width as int ==> result == low,
        current as int - last as int > width as int ==> result == usize::MAX,
))]
pub(crate) fn pacing_limit(last: u64, current: u64, width: u64, low: usize) -> usize {
    if current - last > width {
        usize::MAX
    } else {
        low
    }
}

#[cfg(any(feature = "transport", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> first <= low && first > second && local < width && first >= host_rounds,
        ok ==> host_rounds <= low,
        first > low ==> !ok,
))]
pub(crate) fn can_pace(
    first: usize,
    second: usize,
    local: usize,
    width: usize,
    host_rounds: usize,
    low: usize,
) -> bool {
    first <= low && first > second && local < width && first >= host_rounds
}

#[cfg(any(feature = "transport", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(next =>
    requires phase < width,
    ensures
        next < width,
        next == if phase + 1 == width { 0int } else { phase + 1 },
))]
pub(crate) fn advance_phase(phase: usize, width: usize) -> usize {
    if phase + 1 == width { 0 } else { phase + 1 }
}

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn ordered(edges: Seq<Vec<usize>>, n: int) -> bool {
    edges.len() == n && forall|i:int, j:int|
        0 <= i < n && 0 <= j < edges[i]@.len() ==> (#[trigger] edges[i]@[j]) < i
}

pub open spec fn eligible(ready: Seq<bool>, edges: Seq<Vec<usize>>, active: Seq<bool>, i: int) -> bool {
    ready[i] && (forall|j:int| 0 <= j < edges[i]@.len() ==> active[edges[i]@[j] as int])
}

pub open spec fn fixed_point(ready: Seq<bool>, edges: Seq<Vec<usize>>, active: Seq<bool>) -> bool {
    active.len() == ready.len() &&
    forall|i:int| 0 <= i < active.len() ==> (active[i] == eligible(ready, edges, active, i))
}
}

/// Given a topological ordering, compute the complete runnable subset.
/// Every row lists its required predecessor indices. Reject malformed plans.
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_some() <==> ordered(edges@, ready.len() as int),
        r.is_some() ==> fixed_point(ready@, edges@, r.unwrap()@),
))]
pub(crate) fn runnable(ready: &[bool], edges: &[Vec<usize>]) -> Option<Vec<bool>> {
    if edges.len() != ready.len() {
        return None;
    }
    let mut active = Vec::with_capacity(ready.len());
    let mut i = 0usize;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            i <= ready.len(),
            active.len() == i,
            edges.len() == ready.len(),
            forall|k:int, j:int| 0 <= k < i && 0 <= j < edges@[k]@.len() ==> (#[trigger] edges@[k]@[j]) < k,
            forall|k:int| 0 <= k < i ==> (active@[k] == eligible(ready@, edges@, active@, k)),
        decreases ready.len() - i,
    ))]
    while i < ready.len() {
        let row = &edges[i];
        let mut enabled = ready[i];
        let mut j = 0usize;
        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                i < ready.len(),
                edges.len() == ready.len(),
                active.len() == i,
                row == &edges@[i as int],
                j <= row.len(),
                forall|k:int| 0 <= k < j ==> row@[k] < i,
                enabled == (ready@[i as int] && (forall|k:int| 0 <= k < j ==> active@[row@[k] as int])),
            decreases row.len() - j,
        ))]
        while j < row.len() {
            let provider = row[j];
            if provider >= i {
                return None;
            }
            enabled = enabled && active[provider];
            j += 1;
        }
        active.push(enabled);
        i += 1;
    }
    Some(active)
}

/// A failed predicate has one explicit error at the commit boundary.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum PublicationFault {
    Closed,
    Ancestor,
    Catalog,
    Stale,
    Unavailable,
    AvailabilityChanged,
    Capacity,
}

/// Re-check the complete activation view before every factory and future poll.
/// Availability uses a change identity to detect loss followed by recovery.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum ActivationFault {
    Parent,
    Catalog,
    Availability,
    Revision,
}

#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_none() <==> parents && catalog && !changed && base == current,
        matches!(r, Some(ActivationFault::Parent)) ==> !parents,
        matches!(r, Some(ActivationFault::Catalog)) ==> !catalog,
        matches!(r, Some(ActivationFault::Availability)) ==> changed,
        matches!(r, Some(ActivationFault::Revision)) ==> base != current,
))]
pub(crate) fn activation_fault(
    parents: bool,
    catalog: bool,
    changed: bool,
    base: u64,
    current: u64,
) -> Option<ActivationFault> {
    if !parents {
        Some(ActivationFault::Parent)
    } else if !catalog {
        Some(ActivationFault::Catalog)
    } else if changed {
        Some(ActivationFault::Availability)
    } else if base != current {
        Some(ActivationFault::Revision)
    } else {
        None
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) struct Publication {
    pub(crate) open: bool,
    pub(crate) parents: bool,
    pub(crate) catalog: bool,
    pub(crate) base: u64,
    pub(crate) current: u64,
    pub(crate) unavailable: bool,
    pub(crate) changed: bool,
    pub(crate) room: bool,
}

#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_none() <==> p.open && p.parents && p.catalog && p.base == p.current && !p.unavailable && !p.changed && p.room,
        r.is_none() == publishable(p),
        matches!(r, Some(PublicationFault::Closed)) ==> !p.open,
        matches!(r, Some(PublicationFault::Ancestor)) ==> !p.parents,
        matches!(r, Some(PublicationFault::Catalog)) ==> !p.catalog,
        matches!(r, Some(PublicationFault::Stale)) ==> p.base != p.current,
        matches!(r, Some(PublicationFault::Unavailable)) ==> p.unavailable,
        matches!(r, Some(PublicationFault::AvailabilityChanged)) ==> p.changed,
        matches!(r, Some(PublicationFault::Capacity)) ==> !p.room,
))]
pub(crate) fn publication_fault(p: Publication) -> Option<PublicationFault> {
    if !p.open {
        Some(PublicationFault::Closed)
    } else if !p.parents {
        Some(PublicationFault::Ancestor)
    } else if !p.catalog {
        Some(PublicationFault::Catalog)
    } else if p.base != p.current {
        Some(PublicationFault::Stale)
    } else if p.unavailable {
        Some(PublicationFault::Unavailable)
    } else if p.changed {
        Some(PublicationFault::AvailabilityChanged)
    } else if !p.room {
        Some(PublicationFault::Capacity)
    } else {
        None
    }
}

#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r <==> !revoked && (previously_admitted || !closed),
        r == may_dispatch(previously_admitted, closed, revoked),
        revoked ==> !r,
        closed && !previously_admitted ==> !r,
        previously_admitted && !revoked ==> r,
))]
pub(crate) fn may_enter(previously_admitted: bool, closed: bool, revoked: bool) -> bool {
    !revoked && (previously_admitted || !closed)
}

/// Only for an already-admitted revision. Writers publish the flag before
/// withdrawing any provider. A true flag always requires a locked lookup.
#[cfg_attr(verus_keep_ghost, verus_spec(fast =>
    ensures
        fast == !withdrawals,
        fast ==> may_dispatch(true, true, false) && may_dispatch(true, false, false),
        withdrawals ==> !fast,
))]
pub(crate) fn pinned_fast_path(withdrawals: bool) -> bool {
    !withdrawals
}

/// Active revisions have no retirement waiters. The closer checks the
/// count under the same lock, so it also sees a return preceding close.
#[cfg_attr(verus_keep_ghost, verus_spec(wake =>
    ensures wake <==> last && closed,
))]
pub(crate) fn wake_after_return(last: bool, closed: bool) -> bool {
    last && closed
}

/// The mutable part of the admission gate, protected by the runtime's mutex.
#[derive(Default)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) struct CallGate {
    pub(crate) closed: bool,
    pub(crate) calls: usize,
}

#[cfg(verus_keep_ghost)]
verus! {
pub(crate) open spec fn take_step(before: CallGate, revoked: bool, after: CallGate, ok: bool) -> bool {
    &&& ok == (may_dispatch(false, before.closed, revoked) && before.calls < usize::MAX)
    &&& after.closed == before.closed
    &&& after.calls as int == before.calls as int + if ok { 1int } else { 0int }
}
pub(crate) open spec fn release_step(before: CallGate, after: CallGate, flags: Option<(bool,bool)>) -> bool {
    &&& flags.is_some() == (before.calls > 0)
    &&& after.closed == before.closed
    &&& after.calls as int == before.calls as int - if flags.is_some() { 1int } else { 0int }
    &&& flags.is_some() ==> flags.unwrap() == (after.calls == 0,after.closed)
}
pub(crate) open spec fn close_step(before: CallGate, after: CallGate) -> bool {
    after.closed && after.calls == before.calls
}

}

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures take_step(*old(gate), revoked, *final(gate), ok),
))]
pub(crate) fn take_call(gate: &mut CallGate, revoked: bool) -> bool {
    if !may_enter(false, gate.closed, revoked) || gate.calls == usize::MAX {
        return false;
    }
    gate.calls += 1;
    true
}

#[cfg_attr(verus_keep_ghost, verus_spec(flags =>
    ensures release_step(*old(gate), *final(gate), flags),
))]
pub(crate) fn release_call(gate: &mut CallGate) -> Option<(bool, bool)> {
    if gate.calls == 0 {
        return None;
    }
    gate.calls -= 1;
    Some((gate.calls == 0, gate.closed))
}

#[cfg_attr(verus_keep_ghost, verus_spec(
    ensures close_step(*old(gate), *final(gate)),
))]
pub(crate) fn retire(gate: &mut CallGate) {
    gate.closed = true;
}

#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r <==> current_incarnation && incoming > applied,
        incoming <= applied ==> !r,
        !current_incarnation ==> !r,
))]
pub(crate) fn accept_report(current_incarnation: bool, incoming: u64, applied: u64) -> bool {
    current_incarnation && incoming > applied
}

/// Move the most recently registered cleanup out exactly once.
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r.is_some() <==> old(stack)@.len() > 0,
        r.is_some() ==> old(stack)@ == final(stack)@.push(r.unwrap()),
        r.is_none() ==> final(stack)@ == old(stack)@,
))]
pub(crate) fn pop_cleanup<T>(stack: &mut Vec<T>) -> Option<T> {
    stack.pop()
}

/// One-shot listener delivery and explicit revocation consume the same slot.
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r == *old(slot),
        final(slot).is_none(),
))]
pub(crate) fn claim<T>(slot: &mut Option<T>) -> Option<T> {
    slot.take()
}

/// Late-bound grants cannot create an activation edge on the parent.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(edge =>
    ensures
        required ==> edge,
        dynamic && !required ==> !edge,
        !dynamic ==> edge,
))]
pub(crate) fn activation_edge(dynamic: bool, required: bool) -> bool {
    required || !dynamic
}

/// A local activation survives only when its registration and input
/// instances agree. Cancellation is permanent even if the input returns.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(keep =>
    ensures keep <==> same_registration && same_sources && !disposed,
))]
pub(crate) fn reuse_fiber(same_registration: bool, same_sources: bool, disposed: bool) -> bool {
    same_registration && same_sources && !disposed
}

/// An explicit restart cannot be vetoed. Accepting a config in place cannot
/// authorize reuse after replacement of a dependency or registration.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(keep =>
    ensures
        !eligible ==> !keep,
        changed && !updating ==> !keep,
        changed && updating ==> (keep == (eligible && accepted)),
        !changed ==> keep == eligible,
))]
pub(crate) fn keep_activation(
    eligible: bool,
    changed: bool,
    updating: bool,
    accepted: bool,
) -> bool {
    eligible && (!changed || (updating && accepted))
}

/// Presence of a service object alone cannot activate a dependent plugin.
#[cfg(any(feature = "ctx", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ready =>
    ensures ready <==> present && checked && !disposed,
))]
pub(crate) fn provision_ready(present: bool, checked: bool, disposed: bool) -> bool {
    present && checked && !disposed
}

/// Revision zero belongs to an unpublished candidate. A newly retained
/// activation belongs to the replacement, not the retiring generation.
#[cfg(any(all(feature = "ctx", feature = "scheduling"), verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(cancel =>
    ensures
        live == 0 ==> !cancel,
        live != departing ==> !cancel,
        live == departing && live > 0 ==> cancel,
))]
pub(crate) fn retire_branch(live: u64, departing: u64) -> bool {
    live != 0 && live == departing
}
