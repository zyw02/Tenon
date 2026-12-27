---------------------------- MODULE RoutedDeadline --------------------------
EXTENDS Naturals
\* A routed method, one request, no application retry. The scheduler can
\* expire before the adapter runs, during its work, or while a reply waits.
\* Losing the caller does not retract an in-flight request or stop a handler.
VARIABLES phase, remote, sent, calls, entered
v == <<phase,remote,sent,calls,entered>>
Init ==
    /\ phase = "queued" /\ remote = "idle"
    /\ sent = 0 /\ calls = 0 /\ entered = FALSE
Enter ==
    /\ phase = "queued" /\ phase' = "routed" /\ entered' = TRUE
    /\ UNCHANGED <<remote,sent,calls>>
Send ==
    /\ phase = "routed" /\ phase' = "waiting"
    /\ remote' = "wire" /\ sent' = sent + 1
    /\ UNCHANGED <<calls,entered>>
Reject ==
    /\ remote = "wire" /\ remote' = "refused"
    /\ UNCHANGED <<phase,sent,calls,entered>>
Execute ==
    /\ remote = "wire" /\ remote' = "started" /\ calls' = calls + 1
    /\ UNCHANGED <<sent,phase,entered>>
Complete ==
    /\ remote = "started" /\ remote' = "reply"
    /\ UNCHANGED <<sent,phase,calls,entered>>
Receive ==
    /\ phase = "waiting" /\ remote \in {"refused","reply"}
    /\ phase' = IF remote = "refused" THEN "rejected" ELSE "success"
    /\ UNCHANGED <<remote,sent,calls,entered>>
Expire ==
    /\ phase \in {"queued","routed","waiting"}
    /\ phase' = IF phase = "queued" THEN "expired" ELSE "unknown"
    /\ UNCHANGED <<remote,sent,calls,entered>>
Next == Enter \/ Send \/ Reject \/ Execute \/ Complete \/ Receive \/ Expire
        \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Expire)
HonestFailure == phase \in {"expired","rejected"} => calls = 0
HonestSuccess == phase = "success" => remote = "reply"
NoReplay == sent <= 1 /\ calls <= sent
DefiniteEarly == phase = "unknown" => entered
\* Assuming the caller continues to poll and its deadline eventually fires.
Terminates == <>(phase \in {"expired","unknown","rejected","success"})
============================================================================
