//! Protocol proof for one mapped generation. Counts are unbounded. Reopening
//! identical bytes creates a separate generation, never a transition from
//! Released back to Open. The guards are shared with the executable loader.
use vstd::prelude::*;
use crate::native_rules::{can_unload, confirmed};

verus! {

pub struct Image {
    pub open: bool,
    pub calls: nat,
    pub tasks: nat,
    pub tls: bool,
    pub stopped: bool,
    pub joined: bool,
    pub attempted: bool,
    pub released: bool,
    pub quarantined: bool,
}

pub enum Event {
    Admit, Return, Spawn, TaskDone, Seal, Stop, TlsDone, Join,
    Abandon, Close(nat, bool, Option<bool>),
}

pub open spec fn initial() -> Image {
    Image { open:true, calls:0, tasks:0, tls:true, stopped:false, joined:false,
            attempted:false, released:false, quarantined:false }
}

pub open spec fn safe(s: Image) -> bool {
    &&& s.stopped ==> !s.open && s.calls == 0 && s.tasks == 0
    &&& !s.tls ==> s.stopped
    &&& s.joined ==> !s.tls
    &&& s.attempted ==> s.joined && s.stopped
    &&& s.released ==> s.attempted && !s.quarantined
    &&& s.quarantined ==> !s.open && !s.released
    &&& s.attempted ==> s.released || s.quarantined
}

pub open spec fn transition(s: Image, e: Event) -> Image {
    match e {
        Event::Admit if s.open => Image {calls:s.calls+1, ..s},
        Event::Return if s.calls > 0 => Image {calls:(s.calls-1) as nat, ..s},
        Event::Spawn if s.open => Image {tasks:s.tasks+1, ..s},
        Event::TaskDone if s.tasks > 0 => Image {tasks:(s.tasks-1) as nat, ..s},
        Event::Seal => Image {open:false, ..s},
        Event::Stop if !s.open && s.calls == 0 && s.tasks == 0 => Image {stopped:true, ..s},
        Event::TlsDone if s.stopped => Image {tls:false, ..s},
        Event::Join if s.stopped && !s.tls && !s.joined => Image {joined:true, ..s},
        // Timeout, failed acknowledgement and thread failure have the same
        // disposition. Even a later termination cannot authorize a close.
        Event::Abandon if !s.open && !s.attempted => Image {quarantined:true, ..s},
        Event::Close(holders, ok, observation)
            if !s.attempted && !s.quarantined && can_unload(holders as int, s.joined, s.stopped) =>
            Image {attempted:true, released:confirmed(ok,observation),
                   quarantined:!confirmed(ok,observation), ..s},
        _ => s,
    }
}

pub proof fn initialized()
    ensures safe(initial()),
{}

pub proof fn preserves(s: Image, e: Event)
    requires safe(s),
    ensures
        safe(transition(s,e)),
        !s.open ==> !transition(s,e).open,
        s.quarantined ==> transition(s,e).quarantined && !transition(s,e).released,
        s.released ==> transition(s,e).released,
        (s.calls > 0 || s.tasks > 0 || s.tls) ==> !transition(s,e).attempted,
        (!s.released && transition(s,e).released) ==>
            e == Event::Close(1,true,Some(false)),
{
    match e {
        Event::Admit => {}, Event::Return => {}, Event::Spawn => {}, Event::TaskDone => {},
        Event::Seal => {}, Event::Stop => {}, Event::TlsDone => {}, Event::Join => {},
        Event::Abandon => {}, Event::Close(_,_,_) => {},
    }
}

// If every task and admitted call has finished and the platform reports
// success plus a negative mapping observation, the finite suffix suffices.
pub proof fn normal_finish(s: Image)
    requires safe(s), s.calls == 0, s.tasks == 0, !s.quarantined,
    ensures ({
        let a = transition(transition(s,Event::Seal),Event::Stop);
        let b = transition(transition(a,Event::TlsDone),Event::Join);
        transition(b,Event::Close(1,true,Some(false))).released
    }),
{}

}
