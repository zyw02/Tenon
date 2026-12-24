//! Track the identity of each cleanup registration, including the one an
//! interrupted collector is waiting on. Slot numbers are local to one owner.
use crate::ownership::{Action, Life, safe, start, step, preserves};
use vstd::prelude::*;

verus! {

pub struct Ledger {
    pub life: Life,
    pub stack: Seq<nat>,
    pub current: Option<nat>,
    pub completed: Seq<nat>,
}

pub open spec fn ordered(s: Ledger, n: nat) -> bool {
    &&& safe(s.life,n)
    &&& s.stack.len() == s.life.pending
    &&& s.completed.len() == s.life.done
    &&& s.current.is_some() == (s.life.running || s.life.parked)
    &&& s.current.is_some() ==> s.current.unwrap() == s.stack.len()
    &&& forall |i:int| 0 <= i < s.stack.len() ==> s.stack[i] == i
    &&& forall |i:int| 0 <= i < s.completed.len() ==> s.completed[i] + i + 1 == n
}

pub open spec fn record(s: Ledger, event: Action) -> Ledger {
    let next = step(s.life,event);
    if next.pending < s.life.pending {
        Ledger { life: next, stack: s.stack.drop_last(), current: Some(s.stack.last()), ..s }
    } else if next.done > s.life.done {
        Ledger { life: next, current: None, completed: s.completed.push(s.current.unwrap()), ..s }
    } else {
        Ledger { life: next, ..s }
    }
}

pub proof fn maintain_order(s: Ledger, n: nat, event: Action)
    requires ordered(s,n),
    ensures ({
        let t = record(s,event);
        &&& ordered(t,n)
        &&& (event == Action::Interrupt || event == Action::Resume ==>
             t.current == s.current && t.stack == s.stack && t.completed == s.completed)
        &&& (t.completed.len() > s.completed.len() ==>
            t.completed.last() == s.current.unwrap() && s.life.running)
    }),
{
    preserves(s.life,event,n);
    let t = record(s,event);
    match event {
        Action::Begin => {
            if t.life.pending < s.life.pending {
                assert(s.stack[s.stack.len()-1] == s.stack.len()-1);
            }
        },
        Action::Success => {},
        Action::Error => {},
        _ => {},
    }
}

pub open spec fn replay(n: nat, events: Seq<Action>) -> Ledger
    decreases events.len()
{
    if events.len() == 0 {
        Ledger { life: start(n), stack: Seq::new(n,|i:int| i as nat),
                 current: None, completed: Seq::empty() }
    } else {
        record(replay(n,events.drop_last()),events.last())
    }
}

pub proof fn exactly_once(n: nat, events: Seq<Action>)
    ensures ({
        let end = replay(n,events);
        &&& ordered(end,n)
        &&& end.life == crate::ownership::execute(n,events)
        &&& (forall|i:int,j:int| 0 <= i < j < end.completed.len() ==>
              end.completed[i] > end.completed[j])
        &&& (end.life.released ==> forall|slot:nat| slot < n ==>
              #[trigger] end.completed[n-slot-1] == slot)
    }),
    decreases events.len(),
{
    if events.len() != 0 {
        exactly_once(n,events.drop_last());
        maintain_order(replay(n,events.drop_last()),n,events.last());
    }
    let end = replay(n,events);
    assert(ordered(end,n));
    if end.life.released {
        assert(end.completed.len() == n);
    }
}
}
