use vstd::prelude::*;
use crate::rules::{inherit_allowed, visible_policy};
use crate::rules::{authorized, same_access};

verus! {

/// One address in a chain of scopes. The closest scope is at the right.
/// A selected but unavailable local provider shadows the ancestor's service.
pub struct Layer {
    pub local: Option<nat>,
    pub blocked: bool,
}

pub open spec fn resolve(chain: Seq<Layer>) -> Option<nat>
    decreases chain.len()
{
    if chain.len() == 0 {
        None
    } else if chain.last().local.is_some() {
        chain.last().local
    } else if inherit_allowed(chain.last().blocked, true, false) {
        resolve(chain.drop_last())
    } else {
        None
    }
}

/// All ancestors above an explicit isolation boundary may change independently.
pub proof fn isolation(a: Seq<Layer>, b: Seq<Layer>, cut: Layer, below: Seq<Layer>)
    requires cut.blocked,
    ensures resolve(a.push(cut) + below) == resolve(b.push(cut) + below),
    decreases below.len(),
{
    if below.len() == 0 {
        assert(a.push(cut) + below =~= a.push(cut));
        assert(b.push(cut) + below =~= b.push(cut));
    } else {
        assert((a.push(cut) + below).last() == below.last());
        assert((b.push(cut) + below).last() == below.last());
        assert((a.push(cut) + below).drop_last() =~= a.push(cut) + below.drop_last());
        assert((b.push(cut) + below).drop_last() =~= b.push(cut) + below.drop_last());
        isolation(a, b, cut, below.drop_last());
    }
}

pub proof fn isolated_absence(chain: Seq<Layer>)
    ensures resolve(chain.push(Layer { local: None, blocked: true })) == None::<nat>,
{}

pub proof fn inheritance(chain: Seq<Layer>, local: nat, blocked: bool)
    ensures
        resolve(chain.push(Layer { local: None, blocked: false })) == resolve(chain),
        resolve(chain.push(Layer { local: Some(local), blocked })) == Some(local),
{
    assert(chain.push(Layer { local: None, blocked: false }).drop_last() =~= chain);
}

/// Tokens distinguish even equal-valued layers from different intercepts.
pub struct PolicyLayer {
    pub injected: bool,
    pub token: int,
}

/// The declaration snapshot contains requested service keys, not provider
/// addresses. A binding change alone cannot change this selection.
pub open spec fn policy_view(layers: Seq<PolicyLayer>, requested: nat, declared: Set<nat>)
    -> Seq<PolicyLayer>
{
    layers.filter(|layer: PolicyLayer| visible_policy(layer.injected, declared.contains(requested)))
}

/// For arbitrary layer order and multiplicity, only injection metadata may
/// disappear. All scope and consumer intercepts survive in the original order.
pub proof fn injection_shadowing(layers: Seq<PolicyLayer>, requested: nat, declared: Set<nat>)
    ensures
        !declared.contains(requested) ==> policy_view(layers, requested, declared) == layers,
        declared.contains(requested) ==> policy_view(layers, requested, declared) ==
            layers.filter(|layer: PolicyLayer| !layer.injected),
    decreases layers.len(),
{
    reveal(Seq::filter);
    if layers.len() > 0 {
        injection_shadowing(layers.drop_last(), requested, declared);
        assert(layers.drop_last().push(layers.last()) =~= layers);
    }
}

pub proof fn unrelated_declaration(layers: Seq<PolicyLayer>, requested: nat, other: nat, declared: Set<nat>)
    requires requested != other,
    ensures policy_view(layers, requested, declared.insert(other)) == policy_view(layers, requested, declared),
{
    injection_shadowing(layers, requested, declared);
    injection_shadowing(layers, requested, declared.insert(other));
}

/// Registration identity includes the scope lifetime, the activation instance
/// and the registration inside it. Plugin names are not ownership tokens.
pub struct Entry {
    pub scope: nat,
    pub owner: nat,
    pub slot: nat,
}

pub open spec fn revoke(table: Map<Entry, int>, scope: nat, owner: nat) -> Map<Entry, int> {
    Map::new(table.dom().filter(|key: Entry| !(key.scope == scope && key.owner == owner)),
             |key: Entry| table[key])
}

pub proof fn exact_withdrawal(t: Map<Entry, int>, s: nat, owner: nat, key: Entry)
    ensures
        key.scope == s && key.owner == owner ==> !revoke(t,s,owner).contains_key(key),
        t.contains_key(key) && (key.scope != s || key.owner != owner) ==>
            revoke(t,s,owner).contains_key(key) && revoke(t,s,owner)[key] == t[key],
        revoke(revoke(t,s,owner),s,owner) == revoke(t,s,owner),
{
    assert(revoke(revoke(t,s,owner),s,owner) =~= revoke(t,s,owner));
}

pub proof fn removal_order(t: Map<Entry, int>, a: nat, x: nat, b: nat, y: nat)
    ensures revoke(revoke(t,a,x),b,y) == revoke(revoke(t,b,y),a,x),
{
    assert(revoke(revoke(t,a,x),b,y) =~= revoke(revoke(t,b,y),a,x));
}

pub proof fn old_cleanup_cannot_erase_new(t: Map<Entry, int>, s: nat, old_owner: nat, new_key: Entry, value: int)
    requires new_key.owner != old_owner || new_key.scope != s,
    ensures revoke(t.insert(new_key,value),s,old_owner) == revoke(t,s,old_owner).insert(new_key,value),
{
    assert(revoke(t.insert(new_key,value),s,old_owner) =~= revoke(t,s,old_owner).insert(new_key,value));
}

// One inherited address in one named scope. Fresh allocation identities are
// represented by strictly increasing logical numbers. The executable check
// only compares identities, so it never stores or increments such a counter.
pub struct Path {
    pub scope: nat,
    pub provider: nat,
    pub upstream: Option<nat>,
}
pub struct Grant {
    pub serial: nat,
    pub path: Option<Path>,
}

pub open spec fn update(g: Grant, path: Option<Path>) -> Grant {
    if path.is_none() {
        Grant { path, ..g }
    } else if g.path.is_some() && g.path.unwrap().scope == path.unwrap().scope &&
              same_access(g.path.unwrap().provider == path.unwrap().provider,
                          g.path.unwrap().upstream == path.unwrap().upstream) {
        g
    } else {
        Grant { path, serial: g.serial + 1 }
    }
}

pub open spec fn accepts(g: Grant, serial: nat, provider: nat) -> bool {
    authorized(g.path.is_some() && g.path.unwrap().provider == provider,
               true,g.path.is_some(),g.serial == serial)
}

pub open spec fn revoked(g: Grant, serial: nat) -> bool {
    serial < g.serial || (serial == g.serial && g.path.is_none())
}

pub proof fn continuous_grant(g: Grant, path: Option<Path>)
    requires g.path.is_some(),
    ensures
        update(g,path).path == path,
        (update(g,path) == g) == (path == g.path),
        accepts(update(g,path),g.serial,g.path.unwrap().provider) == (path == g.path),
        path != g.path ==> revoked(update(g,path),g.serial),
{}

pub open spec fn changes(g: Grant, history: Seq<Option<Path>>) -> Grant
    decreases history.len()
{
    if history.len() == 0 { g }
    else { update(changes(g,history.drop_last()), history.last()) }
}

/// Unrelated changes preserve an existing grant. After any loss of authority
/// even an identical reattachment of the original provider needs a new grant.
pub proof fn no_revival(g: Grant, history: Seq<Option<Path>>, serial: nat, provider: nat)
    requires revoked(g,serial),
    ensures
        revoked(changes(g,history),serial),
        !accepts(changes(g,history),serial,provider),
    decreases history.len(),
{
    if history.len() > 0 {
        no_revival(g,history.drop_last(),serial,provider);
    }
}
}
