------------------------- MODULE RetirementReceipts --------------------------
EXTENDS Naturals, FiniteSets

\* Reuse the existing reaper ownership, interruption and publication model.
\* In the peer case, count two kinds of admitted callback and a single
\* awaited cleanup event under a preapproved outgoing grant. Errors here
\* are outcomes supplied to the Bridge by its cleanup APIs.
CONSTANT Depth, Fault
VARIABLES active, held, retired, stack, claimed, failed, finished, parked, cancelled,
          mode, observer, lastFailure, peer

cleanup == INSTANCE EffectCleanup
v == <<active, held, retired, stack, claimed, failed, finished, parked, cancelled,
       mode, observer, lastFailure, peer>>
Revisions == {1, 2}
Callbacks == {"listener", "notification"}

Init ==
    /\ cleanup!Init /\ mode \in {"kernel", "peer"}
    /\ observer = [phase |-> "idle", through |-> 0, original |-> 0, sampledFailure |-> 0, laterPending |-> FALSE,
                   registered |-> FALSE, cancelled |-> FALSE, ticks |-> 0]
    /\ lastFailure = 0
    /\ \E grant \in BOOLEAN :
          peer = [phase |-> "live", admitted |-> {}, approved |-> grant,
                  event |-> "none", failed |-> FALSE, receipt |-> "none",
                  ingressExact |-> TRUE, sendExact |-> TRUE]

Pending(through) == {r \in (retired \ finished) \cap Revisions : r <= through}
Failures(through) == {r \in failed \cap finished \cap Revisions : r <= through}
Bound(set) == IF 2 \in set THEN 2 ELSE 1

KernelStep ==
    /\ mode = "kernel"
    /\ (\/ cleanup!Swap
        \/ \E w \in cleanup!Work : cleanup!Release(w)
        \/ \E r \in Revisions :
             cleanup!Withdraw(r) \/ cleanup!Claim(r) \/ cleanup!Interrupt(r)
             \/ cleanup!Advance(r))
    /\ LET newFailures == (finished' \ finished) \cap failed'
       IN lastFailure' = IF newFailures = {} THEN lastFailure ELSE Bound(newFailures)
    /\ observer' =
          IF Fault = "follow a later revision" /\ observer.phase = "waiting"
             /\ 2 \in (retired' \ retired)
          THEN [observer EXCEPT !.through = 2] ELSE observer
    /\ UNCHANGED <<mode, peer>>

StartWait ==
    /\ mode = "kernel" /\ 1 \in retired /\ observer.phase = "idle"
    /\ LET through == Bound(retired \cap Revisions)
       IN observer' = [observer EXCEPT !.phase = "work", !.through = through, !.original = through]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

WorkDrained ==
    /\ observer.phase = "work" /\ held = {}
    /\ observer' = [observer EXCEPT !.phase = "collect"]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

RegisterWait ==
    /\ observer.phase = "collect" /\ Pending(observer.through) # {}
    /\ observer' = [observer EXCEPT !.phase = "waiting", !.registered = TRUE]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

\* A reaper can own a callback even when admitted work has reached zero.
\* Wait only for the captured prefix. The host can coalesce failures to its
\* latest one, even after an empty collection, so long as it reports error.
ObserveResult ==
    /\ observer.phase \in {"collect", "waiting"}
    /\ (Pending(observer.through) = {} \/ Fault = "idle counts as published")
    /\ LET errors == Failures(observer.through)
           later == Pending(2) \ Pending(observer.through) # {}
           incomplete == later /\ Fault # "ignore later retirement"
           failure ==
               IF Fault = "empty collection skips failure" /\ observer.phase = "collect"
               THEN 0
               ELSE IF Fault = "filter away the latest failure" /\ errors # {}
                       /\ lastFailure \notin errors
                    THEN 0 ELSE lastFailure
       IN observer' = [observer EXCEPT
                        !.laterPending = later,
                        !.phase = IF failure # 0 \/ incomplete THEN "error" ELSE "ok",
                        !.sampledFailure = lastFailure,
                        !.registered = FALSE]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

CancelWait ==
    /\ observer.phase = "waiting"
    /\ observer' = [observer EXCEPT !.phase = "cancelled", !.cancelled = TRUE,
                    !.registered = (Fault = "cancel leaks wait slot")]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

TimeoutWait ==
    /\ observer.phase \in {"work", "collect", "waiting"}
    /\ observer' = IF observer.ticks = 2
                   THEN [observer EXCEPT !.phase = "timeout", !.registered = FALSE]
                   ELSE [observer EXCEPT !.ticks = @ + 1]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

LateWake ==
    /\ Fault = "cancelled wait sends receipt" /\ observer.cancelled
    /\ Pending(observer.through) = {} /\ lastFailure = 0
    /\ observer' = [observer EXCEPT !.phase = "ok"]
    /\ UNCHANGED <<mode, active, held, retired, stack, claimed, failed, finished,
                   parked, cancelled, lastFailure, peer>>

impl == <<mode, observer, active, held, retired, stack, claimed, failed, finished,
           parked, cancelled, lastFailure>>

Accept(w) ==
    /\ mode = "peer" /\ w \notin peer.admitted
    /\ (peer.phase = "live" \/ Fault = "readmit after withdrawal")
    /\ peer' = [peer EXCEPT !.admitted = @ \cup {w}, !.ingressExact = (peer.phase = "live")]
    /\ UNCHANGED impl

FinishCallback(w) ==
    /\ w \in peer.admitted
    /\ peer' = [peer EXCEPT !.admitted = @ \ {w}]
    /\ UNCHANGED impl

WithdrawPeer ==
    /\ mode = "peer" /\ peer.phase = "live"
    /\ peer' = [peer EXCEPT !.phase = "withdrawn"]
    /\ UNCHANGED impl

BeginPeerCleanup ==
    /\ peer.phase = "withdrawn"
    /\ (peer.admitted = {} \/ Fault = "cleanup skips admitted listener")
    /\ peer' = [peer EXCEPT !.phase = "cleaning"]
    /\ UNCHANGED impl

SendCleanupEvent ==
    /\ peer.event = "none"
    /\ (peer.phase = "cleaning" \/ (Fault = "event after receipt" /\ peer.phase = "closed"))
    /\ (peer.approved \/ Fault = "cleanup bypasses grants")
    /\ peer' = [peer EXCEPT !.event = "pending",
                 !.sendExact = (peer.phase = "cleaning" /\ peer.approved)]
    /\ UNCHANGED impl

FinishCleanupEvent(error) ==
    /\ peer.event = "pending"
    /\ peer' = [peer EXCEPT !.event = "done", !.failed = @ \/ error]
    /\ UNCHANGED impl

FinishPeerCleanup(error) ==
    /\ peer.phase = "cleaning"
    /\ (peer.event # "pending" \/ Fault = "receipt skips cleanup event")
    /\ peer' = [peer EXCEPT !.phase = "closed", !.failed = @ \/ error]
    /\ UNCHANGED impl

PeerReceipt ==
    /\ peer.receipt = "none"
    /\ (peer.phase = "closed"
        \/ (Fault = "unload acknowledges early" /\ peer.phase = "withdrawn" /\ peer.admitted # {}))
    /\ peer' = [peer EXCEPT !.receipt =
           IF peer.failed /\ Fault # "acknowledge failed cleanup" THEN "error" ELSE "ok"]
    /\ UNCHANGED impl

Next ==
    \/ KernelStep \/ StartWait \/ WorkDrained \/ RegisterWait \/ ObserveResult
    \/ CancelWait \/ TimeoutWait \/ LateWake
    \/ WithdrawPeer \/ BeginPeerCleanup \/ SendCleanupEvent \/ PeerReceipt
    \/ \E w \in Callbacks : Accept(w) \/ FinishCallback(w)
    \/ \E error \in BOOLEAN : FinishCleanupEvent(error) \/ FinishPeerCleanup(error)

Spec ==
    /\ Init /\ [][Next]_v
    /\ WF_v(TimeoutWait)
    /\ \A w \in Callbacks : WF_v(FinishCallback(w))
    /\ WF_v(BeginPeerCleanup)
    /\ WF_v(\E error \in BOOLEAN : FinishCleanupEvent(error))
    /\ WF_v(\E error \in BOOLEAN : FinishPeerCleanup(error))
    /\ WF_v(PeerReceipt)

TypeOK ==
    /\ cleanup!TypeOK /\ mode \in {"kernel", "peer"} /\ lastFailure \in 0..2
    /\ observer.phase \in {"idle", "work", "collect", "waiting", "ok", "error",
                          "cancelled", "timeout"}
    /\ observer.through \in 0..2 /\ observer.original \in 0..2 /\ observer.ticks \in 0..2
    /\ observer.laterPending \in BOOLEAN
    /\ observer.sampledFailure \in 0..2
    /\ <<observer.registered, observer.cancelled>> \in BOOLEAN \X BOOLEAN
    /\ peer.phase \in {"live", "withdrawn", "cleaning", "closed"}
    /\ peer.admitted \subseteq Callbacks
    /\ peer.event \in {"none", "pending", "done"} /\ peer.receipt \in {"none", "ok", "error"}
    /\ <<peer.approved, peer.failed, peer.ingressExact, peer.sendExact>>
       \in BOOLEAN \X BOOLEAN \X BOOLEAN \X BOOLEAN

NoEarlyHostReceipt == observer.phase = "ok" => Pending(observer.through) = {} /\ ~observer.laterPending
NoSilentHostFailure == observer.phase = "ok" =>
    Failures(observer.through) = {} /\ observer.sampledFailure = 0
FixedWait == observer.through = observer.original
ReleasedWaitSlot == (observer.phase = "waiting") <=> observer.registered
CancelledWait == observer.cancelled => observer.phase = "cancelled"
NoNewIngress == peer.ingressExact
DrainBeforeCleanup == peer.phase \in {"cleaning", "closed"} => peer.admitted = {}
AuthorizedCleanupEgress == peer.sendExact
NoEarlyPeerReceipt == peer.receipt # "none" =>
    peer.phase = "closed" /\ peer.admitted = {} /\ peer.event # "pending"
NoSilentPeerFailure == peer.receipt = "ok" => ~peer.failed
HostWaitSettles == (observer.phase \in {"work", "collect", "waiting"})
                   ~> (observer.phase \in {"ok", "error", "cancelled", "timeout"})
PeerUnloadSettles == (peer.phase = "withdrawn") ~> (peer.receipt # "none")
=============================================================================
