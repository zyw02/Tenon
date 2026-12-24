//! Stable service, setting and Hook selection across arbitrary interleavings.
//! A revision is a single immutable record. A fault can block an instance,
//! but cannot redirect an admitted call to a replacement instance.
use vstd::prelude::*;
use crate::rules::{Publication, publishable, may_dispatch, listener_order};
use crate::extensions::{Edge, policy};

verus! {

pub struct View {
    pub providers: Map<nat,nat>,
    pub hooks: Seq<nat>,
    pub settings: Seq<nat>,
    pub imports: Set<Edge>,
    pub scope_policies: Map<nat,Seq<int>>,
    pub import_policies: Map<Edge,Seq<int>>,
}

pub struct World {
    pub head: nat,
    pub views: Map<nat,View>,
    pub leases: Map<nat,nat>,
    pub revoked: Set<nat>,
}

pub(crate) enum Change {
    Commit(Publication, View),
    Begin(nat),
    End(nat),
    Revoke(nat),
    Reap(nat),
}

pub open spec fn boot(v: View) -> World {
    World { head: 0, views: Map::empty().insert(0,v), leases: Map::empty(), revoked: Set::empty() }
}

pub open spec fn valid(s: World) -> bool {
    &&& s.views.contains_key(s.head)
    &&& forall|rev: nat| #[trigger] s.views.contains_key(rev) ==> rev <= s.head
    &&& forall|id: nat| #[trigger] s.leases.contains_key(id) ==> s.views.contains_key(s.leases[id])
}

pub open spec fn pinned(s: World, rev: nat) -> bool {
    exists|id: nat| #[trigger] s.leases.contains_key(id) && s.leases[id] == rev
}

pub open spec fn view_of(s: World, id: nat) -> View {
    s.views[s.leases[id]]
}

pub open spec fn route(s: World, id: nat, key: nat) -> Option<nat> {
    let v = view_of(s,id);
    if s.leases.contains_key(id) && v.providers.contains_key(key)
        && may_dispatch(true,s.leases[id] != s.head,s.revoked.contains(v.providers[key])) {
        Some(v.providers[key])
    } else {
        None
    }
}

/// A dependency can be entered after an earlier lookup. Both endpoints must
/// still be live. The import and its metadata come from the original call.
pub open spec fn invoke(s: World, id: nat, edge: Edge) -> Option<(nat,Seq<int>)> {
    let v = view_of(s,id);
    let destination = route(s,id,edge.actual);
    if v.imports.contains(edge) && !s.revoked.contains(edge.caller) && destination.is_some() {
        let layers = if v.scope_policies.contains_key(edge.actual) {
            v.scope_policies[edge.actual]
        } else { Seq::empty() };
        Some((destination.unwrap(),policy(layers,v.import_policies,edge)))
    } else { None }
}

pub(crate) open spec fn change(s: World, e: Change) -> World {
    match e {
        Change::Commit(p,v) if publishable(p) && p.current == s.head && p.current < u64::MAX =>
            World { head: s.head+1, views: s.views.insert(s.head+1,v), ..s },
        Change::Begin(id) if !s.leases.contains_key(id) =>
            World { leases: s.leases.insert(id,s.head), ..s },
        Change::End(id) => World { leases: s.leases.remove(id), ..s },
        Change::Revoke(provider) => World { revoked: s.revoked.insert(provider), ..s },
        Change::Reap(rev) if rev != s.head && !pinned(s,rev) =>
            World { views: s.views.remove(rev), ..s },
        _ => s,
    }
}

/// A surviving admission sees a bit-for-bit equal view, not a recomputed
/// lookup on the new head. Revocation may turn an existing route into None.
pub(crate) proof fn preserves(s: World, e: Change, id: nat, key: nat)
    requires valid(s),
    ensures ({
        let t = change(s,e);
        &&& valid(t)
        &&& s.revoked.subset_of(t.revoked)
        &&& s.head <= t.head <= s.head + 1
        &&& (s.leases.contains_key(id) && t.leases.contains_key(id) ==>
            t.leases[id] == s.leases[id] && view_of(t,id) == view_of(s,id)
            && (route(t,id,key).is_some() ==> route(t,id,key) == route(s,id,key)))
        &&& (!s.leases.contains_key(id) && t.leases.contains_key(id) ==>
            t.leases[id] == t.head && view_of(t,id) == t.views[t.head])
        &&& (route(t,id,key).is_some() ==> !t.revoked.contains(route(t,id,key).unwrap()))
    }),
{
    let t = change(s,e);
    match e {
        Change::Commit(p,v) => {
            assert forall|n: nat| #[trigger] s.leases.contains_key(n) implies s.leases[n] <= s.head by {
                assert(s.views.contains_key(s.leases[n]));
            }
        },
        Change::Begin(n) => {},
        Change::End(n) => {},
        Change::Revoke(provider) => {},
        Change::Reap(rev) => {
            if !pinned(s,rev) {
                assert forall|n: nat| #[trigger] s.leases.contains_key(n) implies s.leases[n] != rev by {}
            }
        },
    }
    assert(valid(t));
    if s.leases.contains_key(id) && t.leases.contains_key(id) {
        assert(view_of(s,id) == view_of(t,id));
    }
}

pub(crate) open spec fn run(s: World, history: Seq<Change>) -> World
    decreases history.len()
{
    if history.len() == 0 { s }
    else { change(run(s,history.drop_last()),history.last()) }
}

/// The held call can span any number of publishes, competing admissions,
/// retirements and faults before its own End.
pub(crate) proof fn stable_for_history(s: World, history: Seq<Change>, id: nat, key: nat)
    requires valid(s), s.leases.contains_key(id),
        forall |i:int| 0 <= i < history.len() ==> history[i] != Change::End(id),
    ensures ({
        let end = run(s,history);
        &&& valid(end)
        &&& s.revoked.subset_of(end.revoked)
        &&& end.leases.contains_key(id)
        &&& view_of(end,id) == view_of(s,id)
        &&& (route(end,id,key).is_some() ==> route(end,id,key) == route(s,id,key))
    }),
    decreases history.len(),
{
    if history.len() != 0 {
        stable_for_history(s,history.drop_last(),id,key);
        let before = run(s,history.drop_last());
        let event = history.last();
        assert(event != Change::End(id));
        preserves(before,event,id,key);
        match event {
            Change::Commit(_,_) => {},
            Change::Begin(_) => {},
            Change::End(n) => { assert(n != id); },
            Change::Revoke(_) => {},
            Change::Reap(_) => {},
        }
    }
}

/// Across any number of intervening commits, faults and cleanups, an
/// invocation can only retain the exact provider and metadata or be denied.
pub(crate) proof fn pinned_invocation(s: World, history: Seq<Change>, id: nat, edge: Edge)
    requires valid(s), s.leases.contains_key(id),
        forall |i:int| 0 <= i < history.len() ==> history[i] != Change::End(id),
    ensures ({
        let end = run(s,history);
        let outcome = invoke(end,id,edge);
        &&& (outcome.is_some() ==> outcome == invoke(s,id,edge))
        &&& (outcome.is_some() ==> !end.revoked.contains(edge.caller)
                                  && !end.revoked.contains(outcome.unwrap().0))
        &&& (!view_of(s,id).imports.contains(edge) ==> outcome.is_none())
        &&& (invoke(s,id,edge).is_none() ==> outcome.is_none())
    }),
{
    stable_for_history(s,history,id,edge.actual);
    let end = run(s,history);
    if invoke(end,id,edge).is_some() {
        assert(!s.revoked.contains(edge.caller));
        assert(route(end,id,edge.actual) == route(s,id,edge.actual));
    }
}

/// Only for an unshadowed, single-valued declared edge. The index records
/// the registration identity, never its mutable value or a decision to admit.
pub open spec fn prepared_provider(v: View, e: Edge) -> Option<nat> {
    if v.imports.contains(e) && v.providers.contains_key(e.actual) {
        Some(v.providers[e.actual])
    } else {
        None
    }
}

pub open spec fn enter_prepared(s: World, id: nat, e: Edge, cached: Option<nat>)
    -> Option<(nat, Seq<int>)>
{
    let view = view_of(s, id);
    if s.leases.contains_key(id) && cached.is_some()
        && !s.revoked.contains(e.caller) && !s.revoked.contains(cached.unwrap()) {
        let config = if view.scope_policies.contains_key(e.actual) {
            view.scope_policies[e.actual]
        } else { Seq::empty() };
        Some((cached.unwrap(), policy(config, view.import_policies, e)))
    } else { None }
}

/// Resolve first, then wait across publishes/withdrawals, then enter. Compare
/// with the complete lookup at the time of entry, including rejection and policy.
pub(crate) proof fn pre_resolving_preserves_invocation(s: World, history: Seq<Change>, id: nat, e: Edge)
    requires valid(s), s.leases.contains_key(id),
        forall |i:int| 0 <= i < history.len() ==> history[i] != Change::End(id),
    ensures enter_prepared(run(s, history), id, e, prepared_provider(view_of(s, id), e))
         == invoke(run(s, history), id, e),
{
    stable_for_history(s, history, id, e.actual);
}

pub(crate) proof fn valid_boot(v: View)
    ensures valid(boot(v)),
{}

pub(crate) proof fn commit_contract(s: World,p: Publication,v: View)
    requires valid(s),
    ensures ({
        let t = change(s,Change::Commit(p,v));
        &&& (t.head != s.head <==> publishable(p) && p.current == s.head && p.current < u64::MAX)
        &&& (t.head != s.head ==> t.views[t.head] == v)
        &&& (!p.catalog || !p.parents || p.base != s.head ==> t == s)
    }),
{}

/// No conflicting keys in either listener order, even for two callbacks
/// of one retained component. Unique keys make the sort history independent.
pub(crate) proof fn unique_order(a: bool, i: nat, j: nat, b: bool, k: nat, l: nat)
    ensures listener_order(a,i as int,j as int) == listener_order(b,k as int,l as int)
        <==> a == b && i == k && j == l,
{}
}
