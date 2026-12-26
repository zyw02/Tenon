//! Protocol lemmas for plugin-owned assembly. The graph below is exactly
//! the shape consumed by rules::runnable. Ownership contributes required
//! edges, but never a service permission.
use crate::rules::{eligible, fixed_point, ordered};
use crate::scope_proof::Entry;
use vstd::prelude::*;

verus! {

/// A key denotes a default service family. Reserved families include own
/// exports, explicit imports, groups and resident contracts. A shape id
/// represents the complete version, arity and signature tuple.
pub open spec fn projected(compiled: Map<nat,nat>, grants: Set<nat>, reserved: Set<nat>)
    -> Map<nat,nat>
{
    compiled.restrict(grants.difference(reserved))
}

pub open spec fn accepted(shapes: Map<nat,nat>, catalog: Map<nat,nat>) -> bool {
    forall|k:nat| #[trigger] shapes.dom().contains(k) ==>
        catalog.dom().contains(k) && shapes[k] == catalog[k]
}

/// Adding compiled interfaces cannot widen the grants or override a route.
/// Once the catalog accepts both sides, every selected live provider agrees
/// with the consumer, regardless of which side registered first.
pub proof fn typed_discovery(compiled: Map<nat,nat>, grants: Set<nat>, reserved: Set<nat>,
                             catalog: Map<nat,nat>, providers: Map<nat,nat>, key: nat)
    requires
        accepted(projected(compiled,grants,reserved),catalog),
        accepted(providers,catalog),
    ensures
        projected(compiled,grants,reserved).dom().contains(key) <==>
            compiled.dom().contains(key) && grants.contains(key) && !reserved.contains(key),
        projected(compiled,grants,reserved).dom().contains(key) && providers.dom().contains(key)
            ==> compiled[key] == providers[key],
{
    let selected = projected(compiled,grants,reserved);
    if selected.dom().contains(key) && providers.dom().contains(key) {
        assert(selected[key] == compiled[key]);
        assert(selected[key] == catalog[key]);
        assert(providers[key] == catalog[key]);
    }
}

/// A missing list leaves scope visibility unchanged. An explicit list
/// can only restrict it, including the empty list.
pub open spec fn discovery_view(visible: Set<nat>, allow: Option<Set<nat>>) -> Set<nat> {
    match allow {
        None => visible,
        Some(names) => visible.intersect(names),
    }
}

pub proof fn scoped_discovery(visible: Set<nat>, allow: Option<Set<nat>>, key: nat)
    ensures
        discovery_view(visible,allow).contains(key) ==> visible.contains(key),
        discovery_view(visible,None).contains(key) == visible.contains(key),
        !discovery_view(visible,Some(Set::empty())).contains(key),
        allow.is_some() ==> (discovery_view(visible,allow).contains(key)
            <==> visible.contains(key) && allow.unwrap().contains(key)),
{}

/// The adapter projects complete import and export addresses onto public
/// families before registration. Distinct addresses can reserve the same key.
/// Rust tests cover the actual name encoding and the adapter entry points.
pub open spec fn fallback_names(visible: Set<nat>, allow: Option<Set<nat>>,
                               imports: Map<nat,nat>, exports: Map<nat,nat>) -> Set<nat> {
    discovery_view(visible,allow).difference(imports.values().union(exports.values()))
}

pub proof fn reserved_families(visible: Set<nat>, allow: Option<Set<nat>>,
                               imports: Map<nat,nat>, exports: Map<nat,nat>,
                               slot: nat, key: nat)
    ensures
        imports.dom().contains(slot) ==>
            !fallback_names(visible,allow,imports,exports).contains(imports[slot]),
        exports.dom().contains(slot) ==>
            !fallback_names(visible,allow,imports,exports).contains(exports[slot]),
        fallback_names(visible,allow,imports,exports).contains(key) <==>
            discovery_view(visible,allow).contains(key)
            && !imports.values().contains(key) && !exports.values().contains(key),
{
    if imports.dom().contains(slot) {
        assert(imports.values().contains(imports[slot]));
    }
    if exports.dom().contains(slot) {
        assert(exports.values().contains(exports[slot]));
    }
}

/// Each filter is represented by the names it accepts. The host set can
/// itself be the result of previous filters. A later adapter can only narrow
/// it, and names of adapter types stay reserved alongside family names.
pub open spec fn restrict_names(candidates: Set<nat>, types: Set<nat>,
                               host: Set<nat>, adapter: Set<nat>) -> Set<nat> {
    candidates.difference(types).intersect(host).intersect(adapter)
}

pub proof fn cumulative_filters(candidates: Set<nat>, types: Set<nat>,
                                host: Set<nat>, adapter: Set<nat>, key: nat)
    ensures
        restrict_names(candidates,types,host,adapter).contains(key) <==>
            candidates.contains(key) && !types.contains(key)
            && host.contains(key) && adapter.contains(key),
        restrict_names(candidates,types,host,adapter).contains(key) ==
            restrict_names(candidates,types,adapter,host).contains(key),
        !restrict_names(Set::empty(),types,host,adapter).contains(key),
{}

/// A later typed grant reserves its name in the enclosing manifest. A
/// private view can hide further names without changing the parent's set.
pub proof fn derived_discovery(candidates: Set<nat>, types: Set<nat>, late: nat,
                              local: Set<nat>, host: Set<nat>, adapter: Set<nat>, key: nat)
    ensures
        restrict_names(candidates,types.insert(late),host,adapter).contains(key) <==>
            restrict_names(candidates,types,host,adapter).contains(key) && key != late,
        restrict_names(candidates,types.insert(late).union(local),host,adapter).contains(key) <==>
            restrict_names(candidates,types.insert(late),host,adapter).contains(key)
            && !local.contains(key),
{}

/// A path starts at a child and follows direct ownership (or required
/// service) edges towards its ancestors. The path may have any finite depth.
pub open spec fn follows(edges: Seq<Vec<usize>>, path: Seq<int>) -> bool {
    &&& forall|i:int| 0 <= i < path.len() ==> 0 <= (#[trigger] path[i]) < edges.len()
    &&& forall|i:int| 0 <= i < path.len() - 1 ==>
        exists|j:int| 0 <= j < edges[#[trigger] path[i]]@.len() &&
            edges[path[i]]@[j] == path[i + 1]
}

/// A running descendant implies a running ancestor, with its activation
/// ordered first. Conversely an absent ancestor excludes every descendant.
pub proof fn recursive_withdrawal(ready: Seq<bool>, edges: Seq<Vec<usize>>,
                                   active: Seq<bool>, path: Seq<int>, i: int)
    requires
        ordered(edges,ready.len() as int),
        fixed_point(ready,edges,active),
        follows(edges,path), 0 <= i < path.len(),
    ensures
        active[path[0]] ==> active[path[i]],
        !active[path[i]] ==> !active[path[0]],
        i > 0 ==> path[i] < path[0],
    decreases i,
{
    if i > 0 {
        recursive_withdrawal(ready,edges,active,path,i-1);
        let child = path[i-1];
        let j = choose|j:int| 0 <= j < edges[child]@.len() && edges[child]@[j] == path[i];
        assert(edges[child]@[j] < child);
        if active[child] {
            assert(eligible(ready,edges,active,child));
            assert(active[edges[child]@[j] as int]);
        }
    }
}

/// A local dependency failure cannot change the runnable state of a parent
/// or sibling outside its transitive consumers. 'stable' may be any set
/// closed under predecessors whose own inputs are unchanged.
pub proof fn local_activation(a: Seq<bool>, b: Seq<bool>, edges: Seq<Vec<usize>>,
                               x: Seq<bool>, y: Seq<bool>, stable: Set<int>, i: int)
    requires
        a.len() == b.len(), ordered(edges,a.len() as int),
        fixed_point(a,edges,x), fixed_point(b,edges,y),
        0 <= i < a.len(), stable.contains(i),
        forall|k:int| 0 <= k < a.len() && stable.contains(k) ==> a[k] == b[k],
        forall|k:int,j:int| 0 <= k < a.len() && stable.contains(k)
          && 0 <= j < edges[k]@.len() ==> stable.contains(edges[k]@[j] as int),
    ensures x[i] == y[i],
    decreases i,
{
    assert forall|j:int| 0 <= j < edges[i]@.len() implies
        x[edges[i]@[j] as int] == y[edges[i]@[j] as int] by {
        local_activation(a,b,edges,x,y,stable,edges[i]@[j] as int);
    }
    assert(eligible(a,edges,x,i) == eligible(b,edges,y,i));
}

pub proof fn prune_progress(requests: Set<nat>, surviving: Set<nat>, removed: nat)
    requires surviving.subset_of(requests), requests.contains(removed), !surviving.contains(removed),
    ensures surviving.len() < requests.len(),
{
    assert(surviving.subset_of(requests.remove(removed)));
    vstd::set_lib::lemma_len_subset(surviving,requests.remove(removed));
}

/// Associate a local instance with its topological index in one candidate.
/// Registrations in other scopes do not depend on this candidate's bitset.
pub open spec fn visible(entries: Map<Entry,int>, scope: nat, active: Seq<bool>) -> Map<Entry,int> {
    Map::new(entries.dom().filter(|k:Entry|
        k.scope != scope || (k.owner < active.len() && active[k.owner as int])),
        |k:Entry| entries[k])
}

/// Execute the same solver as the kernel, then project a registry. For any
/// ownership path, losing even a distant ancestor must hide a descendant's
/// registrations, leave every other scope unchanged, and keep every local
/// registration whose instance stayed eligible. This is a claim about
/// logical visibility. The reclamation proofs handle deferred destruction.
pub(crate) fn resolve_and_withdraw(
    ready: &[bool], edges: &[Vec<usize>], Ghost(path): Ghost<Seq<int>>,
    Ghost(entries): Ghost<Map<Entry,int>>, Ghost(scope): Ghost<nat>, Ghost(key): Ghost<Entry>,
) -> (out: Option<Vec<bool>>)
    requires ordered(edges@,ready.len() as int), follows(edges@,path), path.len() > 0,
    ensures out.is_some(),
        ({
            let active = out.unwrap()@;
            let seen = visible(entries,scope,active);
            &&& fixed_point(ready@,edges@,active)
            &&& (key.scope == scope && key.owner == path[0] && !ready@[path.last()]
                  ==> !seen.contains_key(key))
            &&& (entries.contains_key(key) && (key.scope != scope
                   || (key.owner < active.len() && active[key.owner as int]))
                  ==> seen.contains_key(key) && seen[key] == entries[key])
        }),
{
    let result = crate::rules::runnable(ready,edges);
    proof {
        let active = result.unwrap()@;
        let i = path.len()-1;
        recursive_withdrawal(ready@,edges@,active,path,i);
        assert(0 <= path[i] < ready.len());
        assert(active[path[i]] == eligible(ready@,edges@,active,path[i]));
    }
    result
}

/// Caller-specific metadata is addressed by the calling scope, instance,
/// declared import, final service address and policy type, never by provider
/// alone. A service may have multiple aliases in the same call.
pub struct Edge {
    pub scope: nat,
    pub caller: nat,
    pub declared: nat,
    pub actual: nat,
    pub kind: nat,
}
pub open spec fn value(m: Map<Edge, Seq<int>>, key: Edge) -> Seq<int> {
    if m.contains_key(key) { m[key] } else { Seq::empty() }
}
pub open spec fn policy(scope: Seq<int>, rules: Map<Edge, Seq<int>>, key: Edge) -> Seq<int> {
    scope + value(rules,key)
}

pub proof fn dispatch_isolation(scope: Seq<int>, rules: Map<Edge, Seq<int>>, a: Edge, b: Edge, v: Seq<int>)
    requires a != b,
    ensures
        policy(scope,rules.insert(b,v),a) == policy(scope,rules,a),
        policy(scope,rules.remove(b),a) == policy(scope,rules,a),
        policy(scope,rules.insert(a,v),a) == scope + v,
        forall|i:int| 0 <= i < v.len() ==> policy(scope,rules.insert(a,v),a)[scope.len() + i] == #[trigger] v[i],
{
    assert(policy(scope,rules.insert(a,v),a) == scope + v);
}

/// Editing an authorization can neither create a declaration nor change the
/// other edges. Requiring live caller and provider is additional to matching
/// an interface; a retained view does not override a health revocation.
pub open spec fn accepts(declared: Set<Edge>, live: Set<nat>, routes: Map<Edge,nat>,
                         edge: Edge, provider: nat) -> bool {
    declared.contains(edge) && live.contains(edge.caller) && live.contains(provider) &&
        routes.contains_key(edge) && routes[edge] == provider
}

pub proof fn denied(declared: Set<Edge>, live: Set<nat>, routes: Map<Edge,nat>,
                     edge: Edge, provider: nat)
    ensures
        !accepts(declared.remove(edge),live,routes,edge,provider),
        !accepts(declared,live.remove(edge.caller),routes,edge,provider),
        !accepts(declared,live.remove(provider),routes,edge,provider),
        !accepts(declared,live,routes.remove(edge),edge,provider),
{}

/// Represent each change of a watched input by a fresh, monotonically
/// increasing logical identity. A loss followed by recovery gets a new
/// identity even if the key, value or service address compares equal.
pub open spec fn history_ok(history: Seq<nat>) -> bool {
    forall|i:int| 0 <= i < history.len()-1 ==> (#[trigger] history[i]) <= history[i+1]
}

pub proof fn no_stale_activation(history: Seq<nat>, i: int, j: int)
    requires history_ok(history), 0 <= i <= j < history.len(),
    ensures
        history[i] <= history[j],
        history[0] == history[j] ==> history[i] == history[0],
        history[i] > history[0] ==> history[j] != history[0],
    decreases j,
{
    if j > 0 {
        no_stale_activation(history,0,j-1);
        assert(history[j-1] <= history[j]);
        if i < j {
            no_stale_activation(history,i,j-1);
        }
    }
}
}
