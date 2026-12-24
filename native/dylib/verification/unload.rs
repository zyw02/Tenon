//! Directly verify the two executable guards, including the shared GNU/Linux
//! close predicates, and separately prove the lifecycle protocol by induction.
#![feature(proc_macro_hygiene)]
#[path="../../shared/unload.rs"]
mod native_rules;
#[path="../src/gate.rs"]
mod gate;
use vstd::prelude::*;

verus! {

// One generation, arbitrary finite counts. Each Begin consumes an accepted
// request. The owner may begin a queued call after admission is closed.
pub struct State {
    pub accepting: bool, pub queue: nat, pub calls: nat, pub futures: nat,
    pub hooks: nat, pub jobs: nat, pub job_tls: nat, pub objects: nat,
    pub stopped: bool, pub owner_tls: bool, pub joined: bool,
    pub issued: bool, pub released: bool, pub blocked: bool,
}

pub enum Step {
    Enqueue, Begin, DropFuture, Return, CallerGone, Seal,
    JobReturned, JobTlsDone, DropHook, DropObject, Stop, ExitTls, Join,
    Permit(nat), Observe(bool,Option<bool>), Fail,
}

pub open spec fn start(hooks:nat, jobs:nat, objects:nat) -> State {
    State {accepting:true,queue:0,calls:0,futures:0,hooks:hooks,jobs:jobs,job_tls:0,
           objects:objects,stopped:false,owner_tls:true,joined:false,
           issued:false,released:false,blocked:false}
}

pub open spec fn idle(s:State)->bool {
    s.queue == 0 && s.calls == 0 && s.futures == 0
}

pub open spec fn clear(s:State)->bool {
    s.calls == 0 && s.futures == 0 && s.hooks == 0 && s.jobs == 0 && s.objects == 0
}

pub open spec fn safe(s:State)->bool {
    &&& s.futures <= s.calls
    &&& s.stopped ==> !s.accepting && idle(s) && clear(s) && s.job_tls == 0
    &&& !s.owner_tls ==> s.stopped
    &&& s.joined ==> !s.owner_tls
    &&& s.issued ==> s.joined && s.stopped && !s.accepting && idle(s) && clear(s)
                        && !s.owner_tls && s.job_tls == 0
    &&& s.released ==> s.issued && !s.blocked
    &&& s.blocked ==> !s.accepting && !s.released
}

pub open spec fn step(s:State,e:Step)->State {
    if s.blocked || s.released { s } else {
    match e {
        Step::Enqueue if s.accepting => State{queue:s.queue+1,..s},
        Step::Begin if s.queue>0 =>
            State{queue:(s.queue-1) as nat,calls:s.calls+1,futures:s.futures+1,..s},
        Step::DropFuture if s.futures>0 => State{futures:(s.futures-1) as nat,..s},
        Step::Return if s.calls>s.futures => State{calls:(s.calls-1) as nat,..s},
        // Delivery cancellation is not evidence that plugin code exited.
        Step::CallerGone => s,
        Step::Seal => State{accepting:false,..s},
        Step::JobReturned if s.jobs>0 => State{jobs:(s.jobs-1) as nat,job_tls:s.job_tls+1,..s},
        Step::JobTlsDone if s.job_tls>0 => State{job_tls:(s.job_tls-1) as nat,..s},
        Step::DropHook if !s.accepting && idle(s) && s.jobs+s.job_tls == 0 && s.hooks>0 =>
            State{hooks:(s.hooks-1) as nat,..s},
        Step::DropObject if !s.accepting && idle(s) && s.jobs+s.job_tls+s.hooks == 0 && s.objects>0 =>
            State{objects:(s.objects-1) as nat,..s},
        Step::Stop if !s.accepting && idle(s) && clear(s) && s.job_tls == 0 => State{stopped:true,..s},
        Step::ExitTls if s.stopped => State{owner_tls:false,..s},
        Step::Join if !s.owner_tls => State{joined:true,..s},
        Step::Permit(n) if !s.issued && native_rules::can_unload(n as int,s.joined,s.stopped) && clear(s) =>
            State{issued:true,..s},
        Step::Observe(ok,m) if s.issued =>
            State{released:native_rules::confirmed(ok,m),blocked:!native_rules::confirmed(ok,m),..s},
        Step::Fail if !s.accepting => State{blocked:true,..s},
        _ => s,
    }
    }
}

pub proof fn initial(h:nat,j:nat,o:nat)
    ensures safe(start(h,j,o)),
{}

pub proof fn preserve(s:State,e:Step)
    requires safe(s),
    ensures
        safe(step(s,e)),
        !s.accepting ==> !step(s,e).accepting,
        s.issued ==> step(s,e).issued,
        s.released || s.blocked ==> step(s,e)==s,
        !s.issued && step(s,e).issued ==> e==Step::Permit(1),
        !s.released && step(s,e).released ==> e==Step::Observe(true,Some(false)),
        (s.accepting || !idle(s) || !clear(s) || s.job_tls>0 || s.owner_tls) ==> !step(s,e).issued,
        e==Step::CallerGone ==> step(s,e)==s,
{
    match e {
        Step::Enqueue=>{},Step::Begin=>{},Step::DropFuture=>{},Step::Return=>{},
        Step::CallerGone=>{},Step::Seal=>{},Step::JobReturned=>{},Step::JobTlsDone=>{},
        Step::DropHook=>{},Step::DropObject=>{},Step::Stop=>{},Step::ExitTls=>{},
        Step::Join=>{},Step::Permit(_)=>{},Step::Observe(_,_)=>{},Step::Fail=>{},
    }
}

// Construct an actual decreasing retirement path. This does not force a
// plugin to cooperate or a scheduler to select an enabled action.
pub open spec fn rank(s:State)->nat {
    3*s.queue + s.calls + s.futures + 2*s.jobs + s.job_tls + s.hooks + s.objects
        + (if s.stopped {0nat} else {1nat}) + (if s.owner_tls {1nat} else {0nat})
        + (if s.joined {0nat} else {1nat}) + (if s.issued {0nat} else {1nat})
        + (if s.released {0nat} else {1nat})
}

pub open spec fn progress(s:State)->Step {
    if s.queue>0 {Step::Begin}
    else if s.futures>0 {Step::DropFuture}
    else if s.calls>0 {Step::Return}
    else if s.jobs>0 {Step::JobReturned}
    else if s.job_tls>0 {Step::JobTlsDone}
    else if s.hooks>0 {Step::DropHook}
    else if s.objects>0 {Step::DropObject}
    else if !s.stopped {Step::Stop}
    else if s.owner_tls {Step::ExitTls}
    else if !s.joined {Step::Join}
    else if !s.issued {Step::Permit(1)}
    else {Step::Observe(true,Some(false))}
}

pub proof fn decreases_when_cooperative(s:State)
    requires safe(s),!s.accepting,!s.released,!s.blocked,
    ensures
        safe(step(s,progress(s))),
        !step(s,progress(s)).blocked,
        !step(s,progress(s)).accepting,
        rank(step(s,progress(s)))<rank(s),
{
    preserve(s,progress(s));
    match progress(s) {
        Step::Enqueue=>{},Step::Begin=>{},Step::DropFuture=>{},Step::Return=>{},
        Step::CallerGone=>{},Step::Seal=>{},Step::JobReturned=>{},Step::JobTlsDone=>{},
        Step::DropHook=>{},Step::DropObject=>{},Step::Stop=>{},Step::ExitTls=>{},
        Step::Join=>{},Step::Permit(_)=>{},Step::Observe(_,_)=>{},Step::Fail=>{},
    }
}
}
