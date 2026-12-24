//! Deterministic Kahn planning over arbitrary finite dependencies. Vertex
//! numbers stand for lexical ranks of component identifiers. The pending set
//! includes optional bindings for ordering; only mandatory edges later gate
//! availability.
use vstd::prelude::*;

verus! {

pub type Graph = Map<nat,Set<nat>>;

pub open spec fn ready(g: Graph, remaining: Set<nat>, v: nat) -> bool {
    remaining.contains(v) &&
    forall|p:nat| #[trigger] g[v].contains(p) ==> !remaining.contains(p)
}

pub open spec fn frontier(g: Graph, remaining: Set<nat>) -> Set<nat> {
    remaining.filter(|v:nat| ready(g,remaining,v))
}

/// Match the real indegree update to removing one provider from the
/// mathematical graph. The reverse index supplies each distinct edge once.
pub(crate) fn edge_matches_frontier(count: &mut usize, Ghost(g): Ghost<Graph>,
    Ghost(pending): Ghost<Set<nat>>, Ghost(v): Ghost<nat>, Ghost(p): Ghost<nat>) -> (add: bool)
    requires
        pending.subset_of(g.dom()), pending.contains(v),
        ready(g,pending,p), g[v].contains(p),
        *old(count) == (pending * g[v]).len(),
    ensures
        *final(count) == (pending.remove(p) * g[v]).len(),
        !ready(g,pending,v), add == ready(g,pending.remove(p),v),
{
    let ghost incoming = pending * g[v];
    proof {
        assert(v != p);
        assert(incoming.contains(p));
        assert(pending.remove(p) * g[v] =~= incoming.remove(p));
    }
    let result = crate::rules::complete_edge(count);
    proof {
        if *count == 0 {
            assert forall |q:nat| #[trigger] g[v].contains(q) implies !pending.remove(p).contains(q) by {
                assert(!incoming.remove(p).contains(q));
            }
        } else {
            assert(incoming.remove(p).len() > 0);
            let q = incoming.remove(p).choose();
            assert(incoming.remove(p).contains(q));
            assert(g[v].contains(q));
            assert(pending.remove(p).contains(q));
        }
    }
    result.unwrap()
}

pub open spec fn minimum(s: Set<nat>, v: nat) -> bool {
    s.contains(v) && forall |w:nat| #[trigger] s.contains(w) ==> v <= w
}

pub open spec fn first(s: Set<nat>) -> nat {
    choose |v:nat| minimum(s,v)
}

proof fn has_minimum(s: Set<nat>)
    requires s.len() > 0,
    ensures minimum(s,first(s)),
    decreases s.len(),
{
    let x = s.choose();
    let tail = s.remove(x);
    if tail.len() == 0 {
        assert(minimum(s,x));
    } else {
        has_minimum(tail);
        let y = first(tail);
        if x < y {
            assert(minimum(s,x));
        } else {
            assert(minimum(s,y));
        }
    }
    assert(exists|v:nat| minimum(s,v));
}

pub open spec fn legal(g: Graph, remaining: Set<nat>, path: Seq<nat>) -> bool
    decreases path.len()
{
    if path.len() == 0 { remaining.len() == 0 }
    else { ready(g,remaining,path[0]) && legal(g,remaining.remove(path[0]),path.skip(1)) }
}

pub open spec fn canonical(g: Graph, remaining: Set<nat>) -> Option<Seq<nat>>
    decreases remaining.len()
{
    if remaining.len() == 0 { Some(Seq::empty()) }
    else {
        let choices = frontier(g,remaining);
        let v = first(choices);
        if !remaining.contains(v) || !choices.contains(v) { None }
        else {
            let tail = canonical(g,remaining.remove(v));
            if tail.is_none() { None } else { Some(seq![v] + tail.unwrap()) }
        }
    }
}

pub open spec fn stuck(g: Graph, s: Set<nat>) -> bool {
    s.len() > 0 &&
    forall|v:nat| #[trigger] s.contains(v) ==> exists|p:nat| g[v].contains(p) && s.contains(p)
}

pub open spec fn walk(g: Graph, s: Set<nat>, path: Seq<nat>) -> bool {
    &&& path.len() > 0
    &&& forall |i:int| 0 <= i < path.len() ==> s.contains(path[i])
    &&& forall |i:int| 0 <= i < path.len()-1 ==> g[path[i]].contains(path[i+1])
}

pub open spec fn cycle(g: Graph, s: Set<nat>, path: Seq<nat>) -> bool {
    walk(g,s,path) && path.len() >= 2 && path[0] == path.last()
}

/// Follow any outstanding provider until a vertex repeats. The suffix from
/// its first occurrence to that vertex is a closed walk of actual edges.
proof fn follow_blocked_edges(g: Graph, s: Set<nat>, unseen: Set<nat>, path: Seq<nat>)
    requires s.subset_of(g.dom()), stuck(g,s), walk(g,s,path),
        forall |v:nat| s.contains(v) && !unseen.contains(v) ==> path.contains(v),
    ensures exists |w:Seq<nat>| cycle(g,s,w),
    decreases unseen.len(),
{
    let v = path.last();
    assert(s.contains(v));
    let p = choose|p:nat| g[v].contains(p) && s.contains(p);
    if unseen.contains(p) {
        let next = path.push(p);
        assert(walk(g,s,next));
        assert forall |q:nat| s.contains(q) && !unseen.remove(p).contains(q)
            implies next.contains(q) by {
            if q == p {
                assert(next[path.len() as int] == q);
            } else {
                assert(path.contains(q));
                let i = choose|i:int| 0 <= i < path.len() && path[i] == q;
                assert(next[i] == q);
            }
        }
        follow_blocked_edges(g,s,unseen.remove(p),next);
    } else {
        assert(path.contains(p));
        let start = choose|i:int| 0 <= i < path.len() && path[i] == p;
        let w = path.skip(start).push(p);
        assert forall |i:int| 0 <= i < w.len()-1 implies g[w[i]].contains(w[i+1]) by {
            if i+start == path.len()-1 {
                assert(w[i] == v && w[i+1] == p);
            } else {
                assert(w[i] == path[i+start] && w[i+1] == path[i+start+1]);
            }
        }
        assert(cycle(g,s,w));
    }
}

pub proof fn failure_contains_cycle(g: Graph)
    requires canonical(g,g.dom()).is_none(),
    ensures exists |w:Seq<nat>| cycle(g,g.dom(),w),
{
    classify(g,g.dom());
    let s = choose |s:Set<nat>| s.subset_of(g.dom()) && stuck(g,s);
    let v = s.choose();
    assert(s.contains(v));
    follow_blocked_edges(g,s,s,seq![v]);
    let w = choose|w:Seq<nat>| cycle(g,s,w);
    assert(cycle(g,g.dom(),w));
}

/// Every pick removes a ready vertex. If no complete ordering exists the
/// remaining nonempty subgraph certifies the failure: every member has an
/// unresolved prerequisite inside that subgraph.
pub proof fn classify(g: Graph, remaining: Set<nat>)
    requires remaining.subset_of(g.dom()),
    ensures
        canonical(g,remaining).is_some() ==> legal(g,remaining,canonical(g,remaining).unwrap()),
        canonical(g,remaining).is_none() ==> exists|s:Set<nat>| s.subset_of(remaining) && stuck(g,s),
    decreases remaining.len(),
{
    if remaining.len() > 0 {
        let f = frontier(g,remaining);
        if f.len() == 0 {
            assert forall|v:nat| #[trigger] remaining.contains(v)
                implies exists|p:nat| g[v].contains(p) && remaining.contains(p) by {
                assert(!f.contains(v));
                assert(!ready(g,remaining,v));
            }
            assert(stuck(g,remaining));
            assert(remaining.subset_of(remaining));
        } else {
            has_minimum(f);
            let v = first(f);
            assert(f.contains(v));
            assert(ready(g,remaining,v));
            let rest = remaining.remove(v);
            classify(g,rest);
            if canonical(g,rest).is_none() {
                let s = choose|s:Set<nat>| s.subset_of(rest) && stuck(g,s);
                assert(s.subset_of(remaining));
            } else {
                let suffix = canonical(g,rest).unwrap();
                let path = seq![v] + suffix;
                assert(path[0] == v);
                assert(path.skip(1) =~= suffix);
                assert(legal(g,remaining,path));
            }
        }
    }
}

proof fn no_order_contains_stuck_set(g: Graph, remaining: Set<nat>, s: Set<nat>, path: Seq<nat>)
    requires remaining.subset_of(g.dom()), s.subset_of(remaining), stuck(g,s), legal(g,remaining,path),
    ensures false,
    decreases path.len(),
{
    if path.len() == 0 {
        assert(remaining.len() == 0);
        assert(remaining.contains(s.choose()));
    } else {
        let v = path[0];
        if s.contains(v) {
            let p = choose|p:nat| g[v].contains(p) && s.contains(p);
            assert(remaining.contains(p));
        }
        assert(s.subset_of(remaining.remove(v)));
        no_order_contains_stuck_set(g,remaining.remove(v),s,path.skip(1));
    }
}

pub open spec fn lexical_le(a: Seq<nat>, b: Seq<nat>) -> bool
    decreases a.len()
{
    a.len() == 0 || (b.len() > 0 && (a[0] < b[0] ||
        (a[0] == b[0] && lexical_le(a.skip(1),b.skip(1)))))
}

/// Any valid alternative witnesses that planning must succeed. It cannot sort
/// earlier than the chosen order, regardless of registration order.
pub proof fn least_legal_order(g: Graph, remaining: Set<nat>, other: Seq<nat>)
    requires remaining.subset_of(g.dom()), legal(g,remaining,other),
    ensures
        canonical(g,remaining).is_some(),
        legal(g,remaining,canonical(g,remaining).unwrap()),
        lexical_le(canonical(g,remaining).unwrap(), other),
    decreases other.len(),
{
    classify(g,remaining);
    if canonical(g,remaining).is_none() {
        let s = choose|s:Set<nat>| s.subset_of(remaining) && stuck(g,s);
        no_order_contains_stuck_set(g,remaining,s,other);
    }
    if other.len() > 0 {
        let f = frontier(g,remaining);
        assert(f.contains(other[0]));
        has_minimum(f);
        let v = first(f);
        let path = canonical(g,remaining).unwrap();
        assert(remaining.contains(v));
        assert(path[0] == v);
        if v == other[0] {
            least_legal_order(g,remaining.remove(v),other.skip(1));
            assert(path.skip(1) =~= canonical(g,remaining.remove(v)).unwrap());
        }
    }
}
}
