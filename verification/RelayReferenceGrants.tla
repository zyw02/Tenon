------------------------- MODULE RelayReferenceGrants -------------------------
EXTENDS Naturals

CONSTANT Fault
Children == {"first", "second"}
VARIABLES downstream, last, upstream, phases, owner, accepted, sibling, wrongBinding
vars == <<downstream, last, upstream, phases, owner, accepted, sibling, wrongBinding>>

\* An upstream value stands for the actual Wire, its epoch and service lease.
\* Each child atom represents one reserved observer slot. A request may
\* commit before its receipt arrives. Parent and sibling grants preexist.
Init ==
    /\ downstream = 1
    /\ last = 1
    /\ upstream = 1
    /\ phases = [c \in Children |-> "idle"]
    /\ owner = [c \in Children |-> 0]
    /\ accepted = [c \in Children |-> 0]
    /\ sibling = TRUE
    /\ wrongBinding = FALSE

Send(c) ==
    /\ downstream # 0
    /\ phases[c] = "idle"
    /\ phases' = [phases EXCEPT ![c] = "pending"]
    /\ owner' = [owner EXCEPT ![c] = downstream]
    /\ accepted' = [accepted EXCEPT ![c] = upstream]
    /\ UNCHANGED <<downstream, last, upstream, sibling, wrongBinding>>

Mint(c) ==
    /\ phases[c] = "pending"
    /\ accepted[c] = upstream
    /\ phases' = [phases EXCEPT ![c] = "receipt"]
    /\ UNCHANGED <<downstream, last, upstream, owner, accepted, sibling, wrongBinding>>

Receive(c) ==
    /\ phases[c] = "receipt"
    /\ phases' = [phases EXCEPT ![c] =
          IF owner[c] = downstream THEN "held"
          ELSE IF Fault = "forget late receipt" THEN "lost" ELSE "release"]
    /\ UNCHANGED <<downstream, last, upstream, owner, accepted, sibling, wrongBinding>>

Withdraw ==
    /\ downstream # 0
    /\ downstream' = 0
    /\ phases' = [c \in Children |-> IF phases[c] = "held" THEN "release" ELSE phases[c]]
    /\ UNCHANGED <<last, upstream, owner, accepted, sibling, wrongBinding>>

Reconnect ==
    /\ downstream = 0 /\ last = 1
    /\ downstream' = 2 /\ last' = 2
    /\ UNCHANGED <<upstream, phases, owner, accepted, sibling, wrongBinding>>

Release(c) ==
    /\ phases[c] = "release"
    /\ (accepted[c] = upstream \/ Fault = "retarget cleanup")
    /\ phases' = [phases EXCEPT ![c] = "ended"]
    /\ sibling' = IF Fault = "release sibling" THEN FALSE ELSE sibling
    /\ wrongBinding' = (wrongBinding \/ accepted[c] # upstream)
    /\ UNCHANGED <<downstream, last, upstream, owner, accepted>>

DiscardClosed(c) ==
    /\ phases[c] = "release"
    /\ accepted[c] # upstream
    /\ phases' = [phases EXCEPT ![c] = "ended"]
    /\ UNCHANGED <<downstream, last, upstream, owner, accepted, sibling, wrongBinding>>

ClientRelease(c) ==
    /\ phases[c] = "held"
    /\ phases' = [phases EXCEPT ![c] = "ended"]
    /\ UNCHANGED <<downstream, last, upstream, owner, accepted, sibling, wrongBinding>>

ReplaceUpstream ==
    /\ upstream = 1
    /\ upstream' = 2
    /\ phases' = [c \in Children |-> IF phases[c] \in {"idle", "release"}
                                     THEN phases[c] ELSE "ended"]
    /\ UNCHANGED <<downstream, last, owner, accepted, sibling, wrongBinding>>

Cleanup(c) == Release(c) \/ DiscardClosed(c)

Next == (\E c \in Children: Send(c) \/ Mint(c) \/ Receive(c) \/ Cleanup(c) \/ ClientRelease(c))
        \/ Withdraw \/ Reconnect \/ ReplaceUpstream

\* The liveness check supposes an exact cleanup eventually obtains an
\* upstream admission or discovers its Wire has closed.
Spec == Init /\ [][Next]_vars /\ (\A c \in Children: WF_vars(Cleanup(c)))

Safe ==
    /\ sibling /\ ~wrongBinding
    /\ \A c \in Children:
        /\ phases[c] # "lost"
        /\ (phases[c] = "held") => (downstream = owner[c] /\ accepted[c] = upstream)

EventuallyClean == \A c \in Children: (phases[c] = "release") ~> (phases[c] = "ended")
=============================================================================
