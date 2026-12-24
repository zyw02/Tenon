//! Executable bridge decisions, compiled unmodified by Verus.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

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
