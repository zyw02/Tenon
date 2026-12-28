//! The compare-and-set decision shared by resident and image directories.
//! Key and activation are compared in their opaque types at the call site.
//! No transport error, absence or non-active tombstone enters this function.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum Phase {
    Active,
    Draining,
    Ready,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum Step {
    Freeze,
    Quiesce,
    Activate,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum Decision {
    Draining,
    Ready,
    Activate,
    Retired,
    Stale,
    Exhausted,
}

#[cfg_attr(verus_keep_ghost, verus_spec(next =>
    ensures
        next.is_some() <==> 0 < generation < u64::MAX,
        next.is_some() ==> next.unwrap() as int == generation as int + 1,
))]
pub(crate) fn successor(generation: u64) -> Option<u64> {
    if generation == 0 || generation == u64::MAX {
        None
    } else {
        Some(generation + 1)
    }
}

#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures
        matches!(result, Decision::Activate) <==>
            same_key && same_activation && live == expected && 0 < live < u64::MAX &&
            matches!(phase, Phase::Ready) && matches!(step, Step::Activate) && !sealed,
        matches!(result, Decision::Retired) <==>
            same_key && same_activation && live == expected && 0 < live < u64::MAX &&
            matches!(phase, Phase::Ready) && matches!(step, Step::Activate) && sealed,
        matches!(result, Decision::Ready) <==>
            same_key && same_activation && live == expected && 0 < live < u64::MAX &&
            ((matches!(phase, Phase::Ready) && !matches!(step, Step::Activate)) ||
             (matches!(phase, Phase::Draining) && matches!(step, Step::Quiesce))),
        matches!(result, Decision::Draining) <==>
            same_key && same_activation && live == expected && 0 < live < u64::MAX &&
            !matches!(phase, Phase::Ready) && matches!(step, Step::Freeze),
        matches!(result, Decision::Exhausted) <==>
            same_key && same_activation && live == expected && (live == 0 || live == u64::MAX),
        (!same_key || !same_activation || live != expected) ==> matches!(result, Decision::Stale),
))]
pub(crate) fn transition(
    phase: Phase,
    step: Step,
    same_key: bool,
    same_activation: bool,
    live: u64,
    expected: u64,
    sealed: bool,
) -> Decision {
    if !same_key || !same_activation || live != expected {
        return Decision::Stale;
    }
    if successor(live).is_none() {
        return Decision::Exhausted;
    }
    match (phase, step) {
        (Phase::Active | Phase::Draining, Step::Freeze) => Decision::Draining,
        (Phase::Draining, Step::Quiesce) | (Phase::Ready, Step::Freeze | Step::Quiesce) => {
            Decision::Ready
        }
        (Phase::Ready, Step::Activate) => {
            if sealed {
                Decision::Retired
            } else {
                Decision::Activate
            }
        }
        _ => Decision::Stale,
    }
}
