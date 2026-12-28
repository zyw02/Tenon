//! Executable bridge decisions, compiled unmodified by Verus.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

// Compare the full resolution of Duration. Embedders need not use whole
// milliseconds. A request can outlast many heartbeats or the idle budget.
#[cfg_attr(verus_keep_ghost, verus_spec(admit =>
    ensures
        admit ==> 1_000_000 <= heartbeat < idle <= 86_400_000_000_000,
        admit ==> 1_000_000 <= request <= 86_400_000_000_000,
        admit ==> 1_000_000 <= handshake <= 86_400_000_000_000,
        1_000_000 <= heartbeat < idle <= 86_400_000_000_000
            && 1_000_000 <= request <= 86_400_000_000_000
            && 1_000_000 <= handshake <= 86_400_000_000_000 ==> admit,
))]
pub(crate) fn valid_timing(heartbeat: u128, idle: u128, request: u128, handshake: u128) -> bool {
    let floor = 1_000_000;
    let ceiling = 86_400_000_000_000;
    floor <= heartbeat
        && heartbeat < idle
        && idle <= ceiling
        && floor <= request
        && request <= ceiling
        && floor <= handshake
        && handshake <= ceiling
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> sender != 0 && active == sender && seen < incoming,
))]
pub(crate) fn newer(active: u64, sender: u64, seen: u64, incoming: u64) -> bool {
    active != 0 && sender == active && incoming > seen
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> sender > 0 && sender == active,
))]
pub(crate) fn owns(active: u64, sender: u64) -> bool {
    active != 0 && active == sender
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> (current as int) + (cost as int) <= limit as int,
))]
pub(crate) fn room(current: usize, cost: usize, limit: usize) -> bool {
    current <= limit && cost <= limit - current
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> permitted && offered > 0 && active == offered,
))]
pub(crate) fn matches_grant(active: u64, offered: u64, permitted: bool) -> bool {
    active != 0 && active == offered && permitted
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> !isolated && !reserved && (hops as int) > 0 && hops <= maximum,
))]
pub(crate) fn importable(isolated: bool, reserved: bool, hops: usize, maximum: usize) -> bool {
    !isolated && !reserved && hops > 0 && hops <= maximum
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> permitted && !returns && (hops as int) + 1 <= maximum as int,
))]
pub(crate) fn forward(permitted: bool, returns: bool, hops: usize, maximum: usize) -> bool {
    permitted && !returns && hops < maximum
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> outbound && (!automatic || inbound),
))]
pub(crate) fn relay_granted(outbound: bool, automatic: bool, inbound: bool) -> bool {
    outbound && (!automatic || inbound)
}

#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> offered != 0 && (same || offered > previous),
))]
pub(crate) fn fresh_lease(previous: u64, offered: u64, same: bool) -> bool {
    offered != 0 && (offered > previous || same)
}

// Intermediates may forward an event only along an actual advertised
// path, with transit enabled in BOTH directions and no local exclusion.
#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> negotiated && sender && receiver && !excluded && advertised,
))]
pub(crate) fn event_route(
    negotiated: bool,
    sender: bool,
    receiver: bool,
    excluded: bool,
    advertised: bool,
) -> bool {
    negotiated && sender && receiver && !excluded && advertised
}

// Only the first compatible live route for an origin wins. The route
// list has already been ordered by hop count and then by the node path.
#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> compatible && online && !already_selected,
))]
pub(crate) fn choose(compatible: bool, online: bool, already_selected: bool) -> bool {
    compatible && online && !already_selected
}

// Each incoming request remembers the last Notify on that same connection.
// The sole exception is a callback being polled by its own notifying stack.
#[cfg_attr(verus_keep_ghost, verus_spec(ready =>
    ensures ready <==> nested || delivered >= preceding,
))]
pub(crate) fn event_ready(delivered: u64, preceding: u64, nested: bool) -> bool {
    nested || preceding <= delivered
}

// Reviving a disabled connection must not revive a previous hello.
#[cfg_attr(verus_keep_ghost, verus_spec(accept =>
    ensures accept <==> !suspended && current == started,
))]
pub(crate) fn admit_link(started: u64, current: u64, suspended: bool) -> bool {
    started == current && !suspended
}

// Recheck the exact incarnation and admission gate before dispatch.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allow =>
    ensures allow <==> requested && same_instance && !draining,
))]
pub(crate) fn route_allowed(requested: bool, same_instance: bool, draining: bool) -> bool {
    requested && same_instance && !draining
}

// A drain observation may preserve already bound traffic only by explicit
// host policy. Target identity and current binding are checked separately.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allow =>
    ensures allow <==> !draining || (retain_bound && bound_call),
))]
pub(crate) fn member_call_allowed(draining: bool, retain_bound: bool, bound_call: bool) -> bool {
    !draining || (retain_bound && bound_call)
}

// A missing id may skip probes only when every live grant returned a
// distinct, revalidated candidate. Partial views remain useful for listing.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(reuse =>
    ensures reuse <==> fresh && unchanged
        && (!locating || (grants > 0 && confirmed == grants && unanswered == 0)),
))]
pub(crate) fn reuse_sample(
    fresh: bool,
    unchanged: bool,
    locating: bool,
    grants: usize,
    confirmed: usize,
    unanswered: usize,
) -> bool {
    fresh && unchanged && (!locating || (grants != 0 && grants == confirmed && unanswered == 0))
}

// A cached locator cannot cross a connection epoch or an export change.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allow =>
    ensures allow <==> same_peer && epoch == live_epoch && lease == live_lease,
))]
pub(crate) fn same_grant(
    same_peer: bool,
    epoch: u64,
    live_epoch: u64,
    lease: u64,
    live_lease: u64,
) -> bool {
    same_peer && epoch == live_epoch && lease == live_lease
}

// Pending may be higher than the last published snapshot if the update
// was cancelled while an old session was being withdrawn.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allow =>
    ensures allow <==> revision > applied && revision >= pending
        && (revision != pending || identical),
))]
pub(crate) fn membership_update(
    applied: u64,
    pending: u64,
    revision: u64,
    identical: bool,
) -> bool {
    revision > applied && (revision > pending || (revision == pending && identical))
}

// A source's local version is a cursor, never an authorization. The binding
// issuing the view must still be the selected one when it is installed.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allow =>
    ensures allow <==> current && bounded && (revision > previous
        || (previous > 0 && revision == previous && exact_relist)),
))]
pub(crate) fn source_update(
    current: bool,
    bounded: bool,
    previous: u64,
    revision: u64,
    exact_relist: bool,
) -> bool {
    current
        && bounded
        && (revision > previous || (exact_relist && revision == previous && previous != 0))
}

/// A directory read authorizes only the exact current binding on this export.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allow =>
    ensures allow <==> same_key && same_instance && offered > 0 && live == offered,
))]
pub(crate) fn bound_call(same_key: bool, same_instance: bool, live: u64, offered: u64) -> bool {
    same_key && same_instance && offered > 0 && live == offered
}

/// A sealed activation with no remaining ownership can never acquire more.
/// Compare components individually, even for the largest possible counts.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(stop =>
    ensures
        prior ==> stop,
        !prior ==> (stop <==> active as int + draining as int + ready as int == 0),
))]
pub(crate) fn retirement_closed(prior: bool, active: u64, draining: u64, ready: u64) -> bool {
    prior || (active == 0 && draining == 0 && ready == 0)
}

// A disconnection can omit kernel reconciliation only when neither the
// complete grant nor the live state can affect assembly. Epoch validation
// and removal from the live connection map are still mandatory.
#[cfg_attr(verus_keep_ghost, verus_spec(skip =>
    ensures skip <==> !pending && !granted && !imports && !plugins && !topics,
))]
pub(crate) fn forget_link(
    pending: bool,
    granted: bool,
    imports: bool,
    plugins: bool,
    topics: bool,
) -> bool {
    !(pending || granted || imports || plugins || topics)
}

// Only requests overlapping the same inconclusive search can share its
// failure. Neither a later lookup nor a changed grant may reuse that result.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(join =>
    ensures join <==> locating && overlapping && unchanged,
))]
pub(crate) fn join_search(locating: bool, overlapping: bool, unchanged: bool) -> bool {
    locating && overlapping && unchanged
}

#[cfg(verus_keep_ghost)]
verus! {
    pub open spec fn distance(start: int, total: int, i: int) -> int {
        if i >= start { i - start } else { i + total - start }
    }
}

// Continue a circular scan exactly where the previous one stopped. Compute
// (start + total - deferred) % total without overflowing usize.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(next =>
    ensures
        (start < total && deferred <= total) ==> next < total
            && ((next as int) + (deferred as int) == start as int
                || (next as int) + (deferred as int) == (start as int) + (total as int)),
        (start >= total || deferred > total) ==> next == 0,
        // Under stable enumeration, every grant outside the processed
        // block gets strictly closer by exactly the number of slots used.
        forall|i: int| start < total && deferred < total && 0 <= i < total as int
            && (#[trigger] distance(start as int, total as int, i)) >= (total as int) - (deferred as int)
            ==> 0 <= distance(next as int, total as int, i)
                == distance(start as int, total as int, i) - ((total as int) - (deferred as int)),
))]
pub(crate) fn next_probe(start: usize, total: usize, deferred: usize) -> usize {
    if start >= total || deferred > total {
        0
    } else if start >= deferred {
        start - deferred
    } else {
        total - (deferred - start)
    }
}

/// A matching Rust transport type alone does not identify the business
/// contract behind an incremental service. Bind all approval dimensions.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(accepted =>
    ensures accepted <==> address && schema && issuer && target
        && offered >= requested && methods,
))]
pub(crate) fn route_contract(
    address: bool,
    schema: bool,
    issuer: bool,
    target: bool,
    offered: u16,
    requested: u16,
    methods: bool,
) -> bool {
    address && schema && issuer && target && offered >= requested && methods
}

// This is the delay between completed samples absent an earlier event.
// The caller's outer deadline can still truncate the wait or the sample.
#[cfg(any(feature = "routing", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(delay =>
    ensures
        50 <= delay <= 1000,
        cached_hint ==> delay == 50,
        !cached_hint && partial ==> delay == 100,
        !cached_hint && !partial && budget >= 3000 ==> delay == 1000,
        !cached_hint && !partial && budget < 300 ==> delay == 100,
        !cached_hint && !partial && 300 <= budget < 3000 ==> delay == budget / 3,
        budget >= 300 ==> 3 * (delay as int) <= budget as int,
))]
pub(crate) fn refresh_ms(cached_hint: bool, partial: bool, budget: u64) -> u64 {
    if cached_hint {
        50
    } else if partial || budget < 300 {
        100
    } else if budget >= 3000 {
        1000
    } else {
        budget / 3
    }
}
