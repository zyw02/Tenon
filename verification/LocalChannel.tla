---------------------------- MODULE LocalChannel ----------------------------
EXTENDS Naturals
\* One pinned activation. A close notification can race with completion.
\* The supervisor eventually observes exit on failure. No such assumption
\* is needed for safety. Each ordinary callback eventually settles.
VARIABLES owner, native, pending, active, waiting, stopped, credit
v == <<owner,native,pending,active,waiting,stopped,credit>>
Cap == 2
Init ==
    /\ owner = "native" /\ native \in 0..Cap /\ pending \in 0..1
    /\ active = 0 /\ waiting = 0 /\ stopped = FALSE /\ credit = TRUE

FinishNative ==
    /\ owner = "native" /\ native > 0
    /\ native' = native - 1
    /\ UNCHANGED <<owner,pending,active,waiting,stopped,credit>>

AdmitNative ==
    /\ owner = "native" /\ pending > 0 /\ native < Cap
    /\ native' = native + 1 /\ pending' = pending - 1
    /\ UNCHANGED <<owner,active,waiting,stopped,credit>>

Delegate ==
    /\ owner = "native" /\ native = 0 /\ pending = 0
    /\ owner' = "worker" /\ credit' = FALSE
    /\ UNCHANGED <<native,pending,active,waiting,stopped>>

Arrive ==
    /\ owner = "worker" /\ waiting < 2
    /\ active' = IF active < Cap THEN active+1 ELSE active
    /\ waiting' = IF active = Cap THEN waiting+1 ELSE waiting
    /\ UNCHANGED <<owner,native,pending,stopped,credit>>

Complete ==
    /\ owner \in {"worker","closing"} /\ active > 0
    /\ active' = IF waiting = 0 THEN active - 1 ELSE active
    /\ waiting' = IF waiting = 0 THEN 0 ELSE waiting-1
    /\ UNCHANGED <<owner,native,pending,stopped,credit>>

Withdraw ==
    /\ owner = "worker"
    /\ owner' = "closing" /\ waiting' = 0
    /\ UNCHANGED <<native,pending,active,stopped,credit>>

Disconnect ==
    /\ owner \in {"worker","closing"}
    /\ owner' = "lost" /\ credit' = FALSE
    /\ UNCHANGED <<active,waiting,native,pending,stopped>>

Exit ==
    /\ owner = "lost"
    /\ owner' = "returned" /\ active' = 0 /\ waiting' = 0
    /\ stopped' = TRUE /\ credit' = TRUE
    /\ UNCHANGED <<native,pending>>

Receipt ==
    /\ owner = "closing" /\ active = 0 /\ waiting = 0
    /\ owner' = "returned" /\ credit' = TRUE
    /\ UNCHANGED <<native,pending,active,waiting,stopped>>

Next == FinishNative \/ AdmitNative \/ Delegate \/ Arrive \/ Complete
        \/ Withdraw \/ Disconnect \/ Exit \/ Receipt
Spec == Init /\ [][Next]_v /\ WF_v(FinishNative) /\ WF_v(AdmitNative) /\ WF_v(Delegate)
    /\ WF_v(Withdraw) /\ WF_v(Complete) /\ WF_v(Exit) /\ WF_v(Receipt)
Exclusive == (credit <=> owner \in {"native","returned"}) /\ (~credit => (native = 0 /\ pending = 0))
Drained == owner = "returned" => (active = 0 /\ waiting = 0)
Bounded == active+native <= Cap /\ waiting <= 2 /\ (waiting > 0 => active = Cap)
ProofOfExit == owner = "lost" => (~credit /\ ~stopped)
EventuallyReleased == <>(owner = "returned")
=============================================================================
