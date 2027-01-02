//! Decisions shared verbatim by plugin-host and the Verus proof crate.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// A profile grant belongs to the reviewed root and its original contract.
/// Matching the ID on a new image is insufficient, even after removal.
#[cfg(any(feature = "bridge", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(allowed =>
    ensures
        granted && allowed ==> root && reviewed,
        !granted || (root && reviewed) ==> allowed,
))]
pub(crate) fn eligible_role(granted: bool, root: bool, reviewed: bool) -> bool {
    !granted || (root && reviewed)
}

/// A handoff only extends an authenticated, directory-backed binding.
/// A plain or identity-only pool still needs no binding directory.
#[cfg(any(feature = "bridge", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures
        ok && handoff ==> bound && issuer && directory,
        ok && bound ==> issuer && directory,
        !bound && !handoff ==> ok,
        bound && issuer && directory ==> ok,
))]
pub(crate) fn affinity_profile(handoff: bool, bound: bool, issuer: bool, directory: bool) -> bool {
    if bound { issuer && directory } else { !handoff }
}

/// Only the approved directory may offer the private extension. Require it
/// there when this host actually serves requests for it.
#[cfg(any(feature = "bridge", verus_keep_ghost))]
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> (!extension || store) && (!store || !required || extension),
))]
pub(crate) fn directory_role(store: bool, extension: bool, required: bool) -> bool {
    if store {
        !required || extension
    } else {
        !extension
    }
}

/// Changing the image behind an authority, exported instance or owned
/// component requires a new activation. Reapplying unchanged state is safe.
#[cfg_attr(verus_keep_ghost, verus_spec(rotate =>
    ensures
        policy_changed ==> rotate,
        changed && (granted || owned) ==> rotate,
        !policy_changed && !changed ==> !rotate,
        !policy_changed && !granted && !owned ==> !rotate,
))]
pub(crate) fn reactivate(policy_changed: bool, changed: bool, granted: bool, owned: bool) -> bool {
    policy_changed || (changed && (granted || owned))
}

/// Publication invalidates plans even on an implementation-only edit.
/// A later cleanup failure cannot turn identical input into an edit.
#[cfg_attr(verus_keep_ghost, verus_spec(published =>
    ensures
        published <==> edited || !same_image || !same_version,
))]
pub(crate) fn selection_changed(edited: bool, same_image: bool, same_version: bool) -> bool {
    edited || !same_image || !same_version
}

type WithCleanup<T, E> = (T, Option<E>);

/// A collector can report a problem alongside either outcome. Only the
/// business call determines which branch the caller receives.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        match request {
            Ok(value) => out == Ok((value, cleanup)),
            Err(error) => out == Err((error, cleanup)),
        },
))]
pub(crate) fn after_cleanup<T, E>(
    request: Result<T, E>,
    cleanup: Option<E>,
) -> Result<WithCleanup<T, E>, WithCleanup<E, E>> {
    match request {
        Ok(value) => Ok((value, cleanup)),
        Err(error) => Err((error, cleanup)),
    }
}

/// Evidence for one step at the time the host returned the receipt.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(
    not(verus_keep_ghost),
    derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)
)]
#[cfg_attr(not(verus_keep_ghost), serde(rename_all = "snake_case"))]
pub enum UpdateStage {
    Completed,
    Pending,
    Failed,
    Unknown,
    NotApplicable,
}

/// Only the previous serials of the changed slot count toward release.
#[cfg_attr(verus_keep_ghost, verus_spec(stage =>
    ensures
        matches!(stage, UpdateStage::NotApplicable) <==> !published || !tracked,
        matches!(stage, UpdateStage::Failed) <==> published && tracked && isolated,
        matches!(stage, UpdateStage::Pending) <==> published && tracked && !isolated && live,
        matches!(stage, UpdateStage::Completed) <==> published && tracked && !isolated && !live,
))]
pub(crate) fn release_stage(
    published: bool,
    tracked: bool,
    live: bool,
    isolated: bool,
) -> UpdateStage {
    if !published || !tracked {
        UpdateStage::NotApplicable
    } else if isolated {
        UpdateStage::Failed
    } else if live {
        UpdateStage::Pending
    } else {
        UpdateStage::Completed
    }
}

/// A conditional request needs a live preview generation and the exact inputs
/// it reviewed. The ordinary unconditional operator command is unchanged.
#[cfg_attr(verus_keep_ghost, verus_spec(allowed =>
    ensures
        !conditional ==> allowed,
        conditional && allowed ==> issued && same_inputs,
        issued && same_inputs ==> allowed,
))]
pub(crate) fn admit_plan(conditional: bool, issued: bool, same_inputs: bool) -> bool {
    !conditional || (issued && same_inputs)
}

/// All parts fixed by the running builder must still match the candidate.
#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok <==> same_provider && same_execution && same_bridge,
))]
pub(crate) fn compatible_profile(
    same_provider: bool,
    same_execution: bool,
    same_bridge: bool,
) -> bool {
    same_provider && same_execution && same_bridge
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_load_requires_a_live_matching_plan() {
        for issued in [false, true] {
            for matches in [false, true] {
                assert!(admit_plan(false, issued, matches));
                assert_eq!(admit_plan(true, issued, matches), issued && matches);
            }
        }
    }

    #[test]
    fn startup_settings_must_all_match_for_an_online_load() {
        for provider in [false, true] {
            for execution in [false, true] {
                for bridge in [false, true] {
                    assert_eq!(
                        compatible_profile(provider, execution, bridge),
                        [provider, execution, bridge].into_iter().all(|same| same)
                    );
                }
            }
        }
    }

    #[test]
    fn replacement_never_preserves_an_authorized_image_identity() {
        for granted in [false, true] {
            for owned in [false, true] {
                assert!(!reactivate(false, false, granted, owned));
                assert!(reactivate(true, false, granted, owned));
                assert_eq!(reactivate(false, true, granted, owned), granted || owned);
            }
        }
    }

    #[cfg(feature = "bridge")]
    #[test]
    fn handoff_requires_a_bound_profile_and_the_same_directory() {
        for required in [false, true] {
            assert!(affinity_profile(required, true, true, true));
            assert!(!affinity_profile(required, true, false, true));
            assert!(!affinity_profile(required, true, true, false));
            assert_eq!(affinity_profile(required, false, true, true), !required);
            assert!(directory_role(true, true, required));
            assert_eq!(directory_role(true, false, required), !required);
            assert!(!directory_role(false, true, required));
            assert!(directory_role(false, false, required));
        }
    }

    #[cfg(feature = "bridge")]
    #[test]
    fn a_grant_cannot_follow_a_new_owner_or_a_new_interface() {
        assert!(eligible_role(true, true, true));
        assert!(!eligible_role(true, true, false));
        assert!(!eligible_role(true, false, true));
        assert!(eligible_role(false, false, false));
    }
}
