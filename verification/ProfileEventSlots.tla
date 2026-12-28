---------------------------- MODULE ProfileEventSlots ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Fault
VARIABLES policy, ports, serial, source, listener, senders, pending, last

vars == <<policy, ports, serial, source, listener, senders, pending, last>>
Slots == {1, 2}
Peers == {"a", "b"}
NoPeer == ""
CatalogShapes == {"notice-v1", "notice-other-schema", "policy-v1", "undeclared"}
FixedSlot(peer) == IF peer = "a" THEN 1 ELSE 2

\* The spelling of an event on the wire represents its approved contract,
\* including signature and mode. Sharing a display name does not grant access.
Contract(peer) == IF policy = "group" \/ peer = "a" THEN "notice-v1" ELSE "policy-v1"
Port(peer, epoch, phase) == [peer |-> peer, epoch |-> epoch, phase |-> phase]
Free == Port(NoPeer, 0, "free")
Frame(slot, peer, epoch, contract) ==
    [slot |-> slot, peer |-> peer, epoch |-> epoch, contract |-> contract]
EmptyFrame == Frame(0, NoPeer, 0, "")
Outcome(kind, current, declared, sourceLive, listenerLive, echoed) ==
    [kind |-> kind, current |-> current, declared |-> declared, sourceLive |-> sourceLive,
     listenerLive |-> listenerLive, echoed |-> echoed]

Init ==
    /\ policy \in {"fixed", "group"}
    /\ ports = [s \in Slots |-> Free]
    /\ serial = 0 /\ source = TRUE /\ listener = TRUE
    /\ senders = [s \in Slots |-> 0]
    /\ pending = EmptyFrame
    /\ last = Outcome("none", TRUE, TRUE, TRUE, TRUE, FALSE)

Allocate(s, peer) ==
    /\ source /\ peer \in Peers /\ ports[s] = Free /\ serial < 3
    /\ \A t \in Slots : ports[t].peer # peer
    /\ IF policy = "fixed" THEN s = FixedSlot(peer) ELSE s = 1
    /\ serial' = serial + 1
    /\ ports' = [ports EXCEPT ![s] = Port(peer, serial', "live")]
    /\ UNCHANGED <<policy, source, listener, senders, pending, last>>

\* Revocation stops admission immediately. Retirement must finish before
\* another authenticated connection can reuse this slot.
Revoke(s) ==
    /\ ports[s].phase = "live"
    /\ ports' = [ports EXCEPT ![s].phase = "retiring"]
    /\ senders' = [senders EXCEPT ![s] = 0]
    /\ UNCHANGED <<policy, serial, source, listener, pending, last>>

FinishRetirement(s) ==
    /\ ports[s].phase = "retiring"
    /\ ports' = [ports EXCEPT ![s] = Free]
    /\ UNCHANGED <<policy, serial, source, listener, senders, pending, last>>

\* The approved source can become invalid before the asynchronous worker
\* withdraws the old view and stops its wires.
SourceLost ==
    /\ source /\ source' = FALSE
    /\ UNCHANGED <<policy, ports, serial, listener, senders, pending, last>>

Relist ==
    /\ ~source /\ \A s \in Slots : ports[s] = Free
    /\ source' = TRUE
    /\ UNCHANGED <<policy, ports, serial, listener, senders, pending, last>>

ListenerChange ==
    /\ listener' = ~listener
    /\ UNCHANGED <<policy, ports, serial, source, senders, pending, last>>

Catalog(s, contract) ==
    /\ ports[s].phase = "live"
    /\ senders' = [senders EXCEPT ![s] =
           IF contract = Contract(ports[s].peer) THEN ports[s].epoch ELSE 0]
    /\ UNCHANGED <<policy, ports, serial, source, listener, pending, last>>

Send(s) ==
    /\ (source \/ Fault = "ignore source") /\ ports[s].phase = "live"
    /\ senders[s] = ports[s].epoch
    /\ last' = Outcome("send", TRUE, TRUE, source, TRUE, FALSE)
    /\ UNCHANGED <<policy, ports, serial, source, listener, senders, pending>>

Enqueue(s, contract) ==
    /\ pending = EmptyFrame /\ ports[s].phase = "live"
    /\ pending' = Frame(s, ports[s].peer, ports[s].epoch, contract)
    /\ UNCHANGED <<policy, ports, serial, source, listener, senders, last>>

\* The queued copy models work that was observed on the old link. The slot
\* number alone confers no permission, even when the peer name also repeats.
Deliver ==
    /\ pending # EmptyFrame
    /\ LET p == ports[pending.slot]
           current == p.peer = pending.peer /\ p.epoch = pending.epoch
           declared == pending.contract = Contract(p.peer)
       IN /\ p.phase = "live"
          /\ (current \/ Fault = "ignore wire epoch")
          /\ (declared \/ Fault = "ignore event grant")
          /\ (source \/ Fault = "ignore source")
          /\ (listener \/ Fault = "ignore listener")
          /\ last' = Outcome("receive", current, declared, source, listener,
                             Fault = "reflect received")
    /\ pending' = EmptyFrame
    /\ UNCHANGED <<policy, ports, serial, source, listener, senders>>

Drop ==
    /\ pending # EmptyFrame /\ pending' = EmptyFrame
    /\ UNCHANGED <<policy, ports, serial, source, listener, senders, last>>

Next ==
    \/ SourceLost \/ Relist \/ ListenerChange \/ Deliver \/ Drop
    \/ \E s \in Slots :
          \E peer \in Peers : Allocate(s, peer)
    \/ \E s \in Slots :
          Revoke(s) \/ FinishRetirement(s) \/ Send(s)
          \/ \E contract \in CatalogShapes : Catalog(s, contract) \/ Enqueue(s, contract)

Spec == Init /\ [][Next]_vars

BoundedAllocation ==
    /\ \A s \in Slots : ports[s].phase = "free"
       \/ (ports[s].peer \in Peers
           /\ IF policy = "fixed" THEN s = FixedSlot(ports[s].peer) ELSE s = 1)
    /\ \A s, t \in Slots : s = t \/ ports[s] = Free \/ ports[t] = Free \/ ports[s].peer # ports[t].peer

SenderOwned ==
    \A s \in Slots : senders[s] = 0
        \/ (ports[s].phase = "live" /\ senders[s] = ports[s].epoch)

FreshIngress == last.kind = "receive" => last.current
DeclaredContract == last.kind = "receive" => last.declared
SourcePermission == last.kind # "none" => last.sourceLive
LiveListener == last.kind = "receive" => last.listenerLive
NoEcho == ~last.echoed

===============================================================================
