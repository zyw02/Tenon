use vstd::prelude::*;
use crate::rules::{CallGate, close_step, drained, may_dispatch, release_step, take_step};
use crate::rules::{PollState, poll_step, wake_step};

verus! {

/// One generation with an arbitrary number of holders and cleanup entries.
/// Extra references include candidates, saved views and draining consumers.
pub struct Life {
    pub closed: bool,
    pub revoked: bool,
    pub calls: nat,
    pub tasks: nat,
    pub children: nat,
    pub extra: nat,
    pub pending: nat,
    pub running: bool,
    pub parked: bool,
    pub done: nat,
    pub errors: nat,
    pub released: bool,
}

pub enum Action {
    Admit, StartTask, PinChild, Hold,
    Return, StopTask, UnpinChild, DropHold,
    Retire, Revoke,
    Begin, Interrupt, Resume, Success, Error, Release,
}

pub open spec fn idle(s: Life) -> bool {
    drained(s.calls as int, s.tasks == 0, s.children as int + 1, s.extra != 0)
}

pub open spec fn can_start(s: Life) -> bool {
    may_dispatch(false,s.closed,s.revoked)
}

pub open spec fn step(s: Life, a: Action) -> Life {
    match a {
        Action::Admit if can_start(s) => Life { calls: s.calls + 1, ..s },
        Action::StartTask if can_start(s) => Life { tasks: s.tasks + 1, ..s },
        Action::PinChild if can_start(s) => Life { children: s.children + 1, ..s },
        Action::Hold if can_start(s) => Life { extra: s.extra + 1, ..s },
        Action::Return if s.calls > 0 => Life { calls: (s.calls - 1) as nat, ..s },
        Action::StopTask if s.tasks > 0 => Life { tasks: (s.tasks - 1) as nat, ..s },
        Action::UnpinChild if s.children > 0 => Life { children: (s.children - 1) as nat, ..s },
        Action::DropHold if s.extra > 0 => Life { extra: (s.extra - 1) as nat, ..s },
        Action::Retire => Life { closed: true, ..s },
        Action::Revoke => Life { revoked: true, ..s },
        Action::Begin if s.closed && idle(s) && !s.running && !s.parked && s.pending > 0 =>
            Life { pending: (s.pending - 1) as nat, running: true, ..s },
        Action::Interrupt if s.running => Life { running: false, parked: true, ..s },
        Action::Resume if s.parked => Life { running: true, parked: false, ..s },
        Action::Success if s.running => Life { running: false, done: s.done + 1, ..s },
        Action::Error if s.running => Life { running: false, done: s.done + 1, errors: s.errors + 1, ..s },
        Action::Release if s.closed && idle(s) && !s.running && !s.parked && s.pending == 0 =>
            Life { released: true, ..s },
        _ => s,
    }
}

pub open spec fn safe(s: Life, total: nat) -> bool {
    &&& !(s.running && s.parked)
    &&& s.pending + s.done + (if s.running || s.parked { 1nat } else { 0nat }) == total
    &&& s.errors <= s.done
    &&& (s.running || s.parked || s.done > 0 || s.released) ==> s.closed && idle(s)
    &&& s.released ==> s.done == total && !s.running && !s.parked && s.pending == 0
}

pub open spec fn start(entries: nat) -> Life {
    Life { closed:false, revoked:false, calls:0, tasks:0, children:0, extra:0,
           pending:entries, running:false, parked:false, done:0, errors:0, released:false }
}

pub proof fn preserves(s: Life, a: Action, total: nat)
    requires safe(s,total),
    ensures
        safe(step(s,a),total),
        step(s,a).errors >= s.errors,
        step(s,a).done >= s.done,
        s.closed ==> !can_start(step(s,a)),
        s.revoked ==> !may_dispatch(true, step(s,a).closed, step(s,a).revoked),
        s.calls > 0 || s.tasks > 0 || s.children > 0 || s.extra > 0 ==> !step(s,a).released,
        s.released ==> step(s,a).released && step(s,a).done == s.done,
{
    match a {
        Action::Admit => {}, Action::StartTask => {}, Action::PinChild => {}, Action::Hold => {},
        Action::Return => {}, Action::StopTask => {}, Action::UnpinChild => {}, Action::DropHold => {},
        Action::Retire => {}, Action::Revoke => {}, Action::Begin => {}, Action::Interrupt => {},
        Action::Resume => {}, Action::Success => {}, Action::Error => {}, Action::Release => {},
    }
}

pub open spec fn execute(n: nat, history: Seq<Action>) -> Life
    decreases history.len()
{
    if history.len() == 0 { start(n) }
    else { step(execute(n,history.drop_last()),history.last()) }
}

/// Induction over every finite prefix. No fixed bound on history, credits or effects.
pub proof fn every_prefix(n: nat, history: Seq<Action>)
    ensures safe(execute(n,history),n),
    decreases history.len(),
{
    if history.len() > 0 {
        every_prefix(n,history.drop_last());
        preserves(execute(n,history.drop_last()),history.last(),n);
    }
}

pub open spec fn rank(s: Life) -> nat {
    s.calls + s.tasks + s.extra + s.children + 3*s.pending
        + (if s.parked { 2nat } else if s.running { 1nat } else { 0nat })
        + (if s.released { 0nat } else { 1nat })
}

pub open spec fn advance(s: Life, error: bool) -> Action {
    if s.calls > 0 { Action::Return }
    else if s.tasks > 0 { Action::StopTask }
    else if s.extra > 0 { Action::DropHold }
    else if s.children > 0 { Action::UnpinChild }
    else if s.parked { Action::Resume }
    else if s.running { if error { Action::Error } else { Action::Success } }
    else if s.pending > 0 { Action::Begin }
    else { Action::Release }
}

/// Once holders cooperate and interruptions stop, a complete cleanup schedule
/// exists and every progress step decreases a natural-number ranking function.
pub proof fn decreases_during_drain(s: Life, n: nat, error: bool)
    requires safe(s,n), s.closed, !s.released,
    ensures
        safe(step(s,advance(s,error)),n),
        rank(step(s,advance(s,error))) < rank(s),
{
    preserves(s,advance(s,error),n);
}

/// An arbitrary suffix of error choices models successful and failing callbacks.
/// Gaps in the map choose success, with no bound on the number of entries.
pub open spec fn drain(s: Life, outcomes: Map<nat,bool>) -> Life
    decreases rank(s)
{
    let action = advance(s, outcomes.contains_key(s.done) && outcomes[s.done]);
    let next = step(s,action);
    if s.released || rank(next) >= rank(s) { s }
    else { drain(next,outcomes) }
}

/// The decreasing schedule actually reaches release and accounts for every
/// entry, including the operation parked by an interrupted cleanup.
pub proof fn drain_completes(s: Life, n: nat, outcomes: Map<nat,bool>)
    requires safe(s,n), s.closed,
    ensures
        safe(drain(s,outcomes),n),
        drain(s,outcomes).released,
        drain(s,outcomes).done == n,
        drain(s,outcomes).errors >= s.errors,
    decreases rank(s),
{
    if !s.released {
        let error = outcomes.contains_key(s.done) && outcomes[s.done];
        decreases_during_drain(s,n,error);
        preserves(s,advance(s,error),n);
        drain_completes(step(s,advance(s,error)),n,outcomes);
    }
}

/// Refinement of the actual call counter. The implementation uses usize and
/// rejects saturation; it cannot turn saturation into a zero reference count.
pub(crate) open spec fn represents(g: CallGate, s: Life) -> bool {
    g.closed == s.closed && g.calls == s.calls
}

pub(crate) proof fn admission_refines_life(s: Life, n: nat, g: CallGate, next: CallGate, ok: bool)
    requires safe(s,n), represents(g,s), take_step(g,s.revoked,next,ok),
    ensures
        ok ==> can_start(s) && represents(next,step(s,Action::Admit)),
        !ok ==> represents(next,s),
        ok ==> safe(step(s,Action::Admit),n) && !idle(step(s,Action::Admit)),
        g.calls == usize::MAX ==> !ok,
{
    preserves(s,Action::Admit,n);
}

pub(crate) proof fn return_refines_life(s: Life, n: nat, g: CallGate, next: CallGate, flags: Option<(bool,bool)>)
    requires safe(s,n), represents(g,s), release_step(g,next,flags),
    ensures
        represents(next,step(s,Action::Return)), safe(step(s,Action::Return),n),
        flags.is_none() == (s.calls == 0),
        (flags == Some((true,true))) == (s.closed && s.calls == 1),
{
    preserves(s,Action::Return,n);
}

pub(crate) proof fn retirement_refines_life(s: Life, n: nat, g: CallGate, next: CallGate)
    requires safe(s,n), represents(g,s), close_step(g,next),
    ensures
        represents(next,step(s,Action::Retire)), safe(step(s,Action::Retire),n),
        !can_start(step(s,Action::Retire)),
        s.calls > 0 ==> !idle(step(s,Action::Retire)),
{
    preserves(s,Action::Retire,n);
}

/// If the runtime's task, child and shared-ownership counts represent this
/// protocol state, the tested reclamation predicate is precisely its idle test.
pub(crate) fn gate_matches_idle(Ghost(s): Ghost<Life>, g: &CallGate,
                              pins: usize, tasks_idle: bool, held: bool) -> (accepted: bool)
    requires represents(*g,s), pins == s.children + 1,
             tasks_idle == (s.tasks == 0), held == (s.extra > 0),
    ensures
        accepted == (s.closed && idle(s)),
        accepted ==> !can_start(s),
        s.pending > 0 && !s.running && !s.parked ==>
            (accepted == step(s,Action::Begin).running),
{
    crate::rules::may_reclaim(g.closed, g.calls, tasks_idle, pins, held)
}

/// 'issued' counts all wakeups. 'covered' is the number seen when the current
/// or last poll was scheduled. Repeated wakeups can share a single next poll.
pub(crate) open spec fn accounted(g: PollState, issued: nat, covered: nat) -> bool {
    &&& covered <= issued
    &&& g.notified == (covered < issued)
    &&& g.notified ==> g.running
    &&& g.running ==> covered > 0
}

pub(crate) proof fn polling_starts_idle()
    ensures accounted(PollState { running: false, notified: false },0,0),
{}

pub(crate) proof fn request_preserves_wakes(g: PollState, t: PollState, enter: bool,
                                            issued: nat, covered: nat)
    requires accounted(g,issued,covered), wake_step(g,t,enter),
    ensures
        accounted(t,issued+1, if enter { issued+1 } else { covered }),
        enter == !g.running, t.running, !enter ==> t.notified,
{}

/// No serial order of wake / finish can leave the driver idle with an
/// unaccounted notification. This is the induction step on the actual
/// two booleans, with no bound on the number of wakeups.
pub(crate) proof fn finish_preserves_wakes(g: PollState, t: PollState, again: bool,
                                           issued: nat, covered: nat)
    requires accounted(g,issued,covered), g.running, poll_step(g,t,again),
    ensures
        accounted(t,issued,issued), again == (covered < issued),
        !t.running ==> covered == issued, again == t.running,
{}

/// The stack operation's real Rust postcondition implements the Begin action.
pub fn cleanup_refines_life<T>(stack: &mut Vec<T>, Ghost(s): Ghost<Life>, Ghost(n): Ghost<nat>) -> (item: Option<T>)
    requires safe(s,n), s.closed, idle(s), !s.running, !s.parked,
        old(stack)@.len() == s.pending,
    ensures
        safe(step(s,Action::Begin),n),
        final(stack)@.len() == step(s,Action::Begin).pending,
        item.is_some() == step(s,Action::Begin).running,
        item.is_some() ==> item.unwrap() == old(stack)@.last(),
{
    let result = crate::rules::pop_cleanup(stack);
    proof { preserves(s,Action::Begin,n); }
    result
}
}
