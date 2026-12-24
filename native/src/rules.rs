//! These same guards are compiled by Cargo and Verus.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn can_unload(holders: int, joined: bool, stopped: bool) -> bool {
    joined && stopped && holders == 1
}
pub open spec fn confirmed(success: bool, mapped: Option<bool>) -> bool {
    success && mapped == Some(false)
}
}

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> !blocked && count < limit && (used as int) + (size as int) <= budget as int,
))]
pub(crate) fn may_reserve(
    blocked: bool,
    count: usize,
    limit: usize,
    used: u64,
    size: u64,
    budget: u64,
) -> bool {
    !blocked && count < limit && used <= budget && size <= budget - used
}

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> can_unload(holders as int, joined, stopped),
))]
pub(crate) fn may_close(holders: usize, joined: bool, stopped: bool) -> bool {
    holders == 1 && joined && stopped
}

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok <==> confirmed(success, mapped),
))]
pub(crate) fn released(success: bool, mapped: Option<bool>) -> bool {
    success && matches!(mapped, Some(false))
}
