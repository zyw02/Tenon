//! Verus root. The dependency resolver and guard functions are imported from
//! the same module Cargo compiles. No mirrored Rust implementation is used.
#![feature(proc_macro_hygiene)]
#[path = "../src/rules.rs"]
mod rules;
#[path = "../native/shared/unload.rs"]
mod native_rules;
#[path = "../native/dylib/sdk/src/receipt.rs"]
mod receipt;
#[path = "../bridge/src/rules.rs"]
mod bridge_rules;
#[path = "../host/src/runtime/rules.rs"]
mod profile_rules;
#[path = "../sdk/src/affinity_rules.rs"]
mod affinity_rules;
mod native_unload;
mod admissions;
mod cleanup_order;
mod extensions;
mod ordering;
mod ownership;
mod scope_proof;
mod snapshots;

use vstd::prelude::*;
use rules::{eligible, fixed_point, ordered};

verus! {

proof fn same_node(ready: Seq<bool>, edges: Seq<Vec<usize>>, left: Seq<bool>, right: Seq<bool>, i: int)
    requires
        ordered(edges, ready.len() as int),
        fixed_point(ready, edges, left),
        fixed_point(ready, edges, right),
        0 <= i < ready.len(),
    ensures left[i] == right[i],
    decreases i,
{
    assert forall|j:int| 0 <= j < edges[i]@.len() implies
        left[edges[i]@[j] as int] == right[edges[i]@[j] as int] by {
        same_node(ready, edges, left, right, edges[i]@[j] as int);
    }
    assert(eligible(ready, edges, left, i) == eligible(ready, edges, right, i));
}

/// No two histories can lead to different runnable sets for one validated graph
/// with the same effective availability.
pub proof fn unique_assembly(ready: Seq<bool>, edges: Seq<Vec<usize>>, a: Seq<bool>, b: Seq<bool>)
    requires
        ordered(edges, ready.len() as int),
        fixed_point(ready, edges, a),
        fixed_point(ready, edges, b),
    ensures a == b,
{
    assert(a =~= b) by {
        assert forall|i:int| 0 <= i < ready.len() implies a[i] == b[i] by {
            same_node(ready,edges,a,b,i);
        }
    }
}

/// A valid subset may omit ready components, but may not include an
/// unavailable component or a consumer without all mandatory providers.
pub open spec fn closed(ready: Seq<bool>, edges: Seq<Vec<usize>>, members: Seq<bool>) -> bool {
    members.len() == ready.len() &&
    forall |i:int| 0 <= i < members.len() && members[i] ==> eligible(ready,edges,members,i)
}

pub open spec fn included(left: Seq<bool>, right: Seq<bool>) -> bool {
    left.len() == right.len() &&
    forall |i:int| 0 <= i < left.len() && left[i] ==> right[i]
}

proof fn covers_node(ready: Seq<bool>, edges: Seq<Vec<usize>>, actual: Seq<bool>, other: Seq<bool>, i: int)
    requires ordered(edges,ready.len() as int), fixed_point(ready,edges,actual),
        closed(ready,edges,other), 0 <= i < other.len(), other[i],
    ensures actual[i],
    decreases i,
{
    assert(eligible(ready,edges,other,i));
    assert forall|j:int| 0 <= j < edges[i]@.len() implies actual[edges[i]@[j] as int] by {
        covers_node(ready,edges,actual,other,edges[i]@[j] as int);
    }
    assert(eligible(ready,edges,actual,i));
}

/// Completeness in addition to soundness: the executable resolver's answer
/// contains every subset which could run with the same services.
pub proof fn greatest_closed_subset(ready: Seq<bool>, edges: Seq<Vec<usize>>, actual: Seq<bool>, other: Seq<bool>)
    requires ordered(edges,ready.len() as int), fixed_point(ready,edges,actual),
        closed(ready,edges,other),
    ensures closed(ready,edges,actual), included(other,actual),
{
    assert forall|i:int| 0 <= i < other.len() && other[i] implies actual[i] by {
        covers_node(ready,edges,actual,other,i);
    }
}

/// On a fixed binding graph, restoring a provider cannot disable a healthy
/// consumer. The converse applies to losses by exchanging the two reports.
pub proof fn recovery_monotone(old_ready: Seq<bool>, ready: Seq<bool>, edges: Seq<Vec<usize>>,
                               old_active: Seq<bool>, active: Seq<bool>)
    requires ordered(edges,ready.len() as int), included(old_ready,ready),
        fixed_point(old_ready,edges,old_active), fixed_point(ready,edges,active),
    ensures included(old_active,active),
{
    assert forall|i:int| 0 <= i < old_active.len() && old_active[i] implies
        eligible(ready,edges,old_active,i) by {
        assert(eligible(old_ready,edges,old_active,i));
    }
    greatest_closed_subset(ready,edges,active,old_active);
}

/// Each accepted retry strictly shrinks the finite set of as-yet untried
/// factories in a stable catalog. A failed rollback never advances the plan.
pub proof fn retry_progress(selected: Set<nat>, failed: Set<nat>, candidate: nat,
                            clean: bool, reviewed: bool, stale_child: bool, alternative: bool)
    requires
        selected.contains(candidate),
        rules::retry_allowed(clean,reviewed,failed.contains(candidate),stale_child,alternative),
    ensures
        clean, !reviewed,
        (selected - failed.insert(candidate)).len() < (selected - failed).len(),
        !rules::retry_allowed(clean,reviewed,failed.insert(candidate).contains(candidate),stale_child,alternative),
{
    assert(selected - failed.insert(candidate) =~= (selected - failed).remove(candidate));
}

}
