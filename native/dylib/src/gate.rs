//! Executed by the join supervisor and verified from the same source.
use crate::native_rules;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_spec(clean =>
    ensures clean <==> calls == 0 && futures == 0 && hooks == 0 && jobs == 0 && instances == 0,
))]
pub(crate) fn empty(
    calls: usize,
    futures: usize,
    hooks: usize,
    jobs: usize,
    instances: usize,
) -> bool {
    calls == 0 && futures == 0 && hooks == 0 && jobs == 0 && instances == 0
}

#[cfg_attr(verus_keep_ghost, verus_spec(grant =>
    ensures grant <==> leases == 1 && joined && stopped && empty && in_time,
))]
pub(crate) fn permit(
    leases: usize,
    joined: bool,
    stopped: bool,
    empty: bool,
    in_time: bool,
) -> bool {
    native_rules::may_close(leases, joined, stopped) && empty && in_time
}

/// Screen the sealed image before any initializer or factory can run. Static
/// checks complement the caller's unsafe approval, they cannot establish it.
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> !shared || (!tls && !callbacks),
))]
pub(crate) fn owner_allowed(shared: bool, tls: bool, callbacks: bool) -> bool {
    !shared || (!tls && !callbacks)
}
