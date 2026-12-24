//! Relate individual call identities in the view model to the executable
//! per-generation gate. All transitions below use the production contracts.
use crate::rules::{CallGate, Publication, publishable};
use crate::snapshots::{World, View, Change, boot, change, valid, pinned, preserves, view_of};
use vstd::prelude::*;

verus! {

/// A generation publishes the slow-path flag before the first revocation.
/// Given that invariant (GateDrain), a fast read by an admitted caller
/// cannot differ from a locked check, even after the revision closes.
pub(crate) fn pinned_read(flag: bool, closed: bool, revoked: bool) -> (ok: bool)
    requires revoked ==> flag,
    ensures ok == crate::rules::may_dispatch(true,closed,revoked),
{
    if crate::rules::pinned_fast_path(flag) {
        true
    } else {
        crate::rules::may_enter(true,closed,revoked)
    }
}

pub open spec fn users(s: World, rev: nat) -> Set<nat> {
    s.leases.dom().filter(|id:nat| s.leases[id] == rev)
}

pub(crate) open spec fn matches_view(s: World, rev: nat, g: CallGate) -> bool {
    valid(s) && s.views.contains_key(rev)
    && g.calls == users(s,rev).len() && g.closed == (rev != s.head)
}

pub(crate) proof fn initial(v: View)
    ensures matches_view(boot(v),0,CallGate{closed:false,calls:0}),
{
    crate::snapshots::valid_boot(v);
    assert(users(boot(v),0) =~= Set::empty());
}

/// The actual Rust increment can only add an admission to the current view.
pub(crate) fn begin(g: &mut CallGate, revoked: bool, Ghost(s): Ghost<World>,
                   Ghost(id): Ghost<nat>, Ghost(rev): Ghost<nat>) -> (ok: bool)
    requires matches_view(s,rev,*old(g)), !s.leases.contains_key(id),
    ensures
        !ok ==> matches_view(s,rev,*final(g)),
        ok ==> !revoked && rev == s.head,
        ok ==> matches_view(change(s,Change::Begin(id)),rev,*final(g)),
        ok ==> view_of(change(s,Change::Begin(id)),id) == s.views[rev],
        ok ==> final(g).calls > 0,
{
    let ok = crate::rules::take_call(g,revoked);
    proof {
        if ok {
            let t = change(s,Change::Begin(id));
            preserves(s,Change::Begin(id),id,0);
            assert(!users(s,rev).contains(id));
            assert(users(t,rev) =~= users(s,rev).insert(id));
        }
    }
    ok
}

/// The old gate closes without changing a single old lease. The new view
/// starts with no calls even if the new service implementation is identical.
pub(crate) fn publish(g: &mut CallGate, Ghost(s): Ghost<World>,
                     Ghost(p): Ghost<Publication>, Ghost(v): Ghost<View>, Ghost(id): Ghost<nat>)
    requires matches_view(s,s.head,*old(g)), publishable(p), p.current == s.head, p.current < u64::MAX,
    ensures ({
        let t = change(s,Change::Commit(p,v));
        &&& matches_view(t,s.head,*final(g))
        &&& matches_view(t,t.head,CallGate{closed:false,calls:0})
        &&& final(g).closed && t.head == s.head + 1
        &&& (s.leases.contains_key(id) ==> view_of(t,id) == view_of(s,id))
    }),
{
    crate::rules::retire(g);
    proof {
        let t = change(s,Change::Commit(p,v));
        preserves(s,Change::Commit(p,v),id,0);
        assert forall |n:nat| #[trigger] s.leases.contains_key(n) implies s.leases[n] <= s.head by {
            assert(s.views.contains_key(s.leases[n]));
        }
        assert(users(t,t.head) =~= Set::empty());
    }
}

/// The wake-on-last-return flag is equivalent to the absence of every other
/// admitted call to that retiring view, independent of the order of returns.
pub(crate) fn end(g: &mut CallGate, Ghost(s): Ghost<World>,
                 Ghost(id): Ghost<nat>, Ghost(rev): Ghost<nat>) -> (flags: Option<(bool,bool)>)
    requires matches_view(s,rev,*old(g)), s.leases.contains_key(id), s.leases[id] == rev,
    ensures ({
        let t = change(s,Change::End(id));
        &&& matches_view(t,rev,*final(g))
        &&& flags.is_some()
        &&& (flags == Some((true,true)) <==> rev != s.head && !pinned(t,rev))
    }),
{
    let flags = crate::rules::release_call(g);
    proof {
        let t = change(s,Change::End(id));
        preserves(s,Change::End(id),id,0);
        assert(users(s,rev).contains(id));
        assert(users(t,rev) =~= users(s,rev).remove(id));
        pins_iff_nonempty(t,rev);
    }
    if let Some((last,closed)) = flags {
        let wake = crate::rules::wake_after_return(last,closed);
        assert(wake <==> rev != s.head && !pinned(change(s,Change::End(id)),rev));
    }
    flags
}

proof fn pins_iff_nonempty(s: World, rev: nat)
    ensures pinned(s,rev) == (users(s,rev).len() > 0),
{
    if pinned(s,rev) {
        let id = choose |id:nat| s.leases.contains_key(id) && s.leases[id] == rev;
        assert(users(s,rev).contains(id));
    } else if users(s,rev).len() > 0 {
        let id = users(s,rev).choose();
        assert(users(s,rev).contains(id));
        assert(s.leases.contains_key(id));
    }
}

/// The production reclamation predicate is strong enough to remove the old
/// record without invalidating any admitted call or touching the current view.
pub(crate) fn reclaim(g: &CallGate, tasks_idle: bool, leases: usize, held: bool,
                     Ghost(s): Ghost<World>, Ghost(rev): Ghost<nat>, Ghost(id): Ghost<nat>) -> (ok: bool)
    requires matches_view(s,rev,*g),
    ensures ({
        let t = change(s,Change::Reap(rev));
        &&& (ok ==> valid(t) && !pinned(s,rev) && !t.views.contains_key(rev))
        &&& (ok ==> t.views[t.head] == s.views[s.head] && t.leases == s.leases)
        &&& (ok && s.leases.contains_key(id) ==> view_of(t,id) == view_of(s,id))
        &&& (pinned(s,rev) || rev == s.head || !tasks_idle || leases != 1 || held ==> !ok)
    }),
{
    let ok = crate::rules::may_reclaim(g.closed,g.calls,tasks_idle,leases,held);
    proof {
        pins_iff_nonempty(s,rev);
        preserves(s,Change::Reap(rev),id,0);
    }
    ok
}
}
