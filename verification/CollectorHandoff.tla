--------------------------- MODULE CollectorHandoff ---------------------------
EXTENDS Naturals
\* Last holder releases an automatic cleanup. One explicit collector joins.
\* Removing the retired revision and signalling the peer are separate steps.
VARIABLES phase, owner, paused, retired, runs, observer, deadline, turn
work == <<phase,owner,paused,retired,runs,observer,deadline>>
v == <<phase,owner,paused,retired,runs,observer,deadline,turn>>

\* A fresh automatic sweep may have been requested in a hosted call poll.
\* A peer collector can still run. Only this poll's automatic wake is held.
Init ==
    /\ turn \in {"polling", "released"}
    /\ phase = "ready" /\ owner = "none" /\ paused = FALSE
    /\ retired = TRUE /\ runs = 0 /\ observer = "waiting" /\ deadline = FALSE

FinishPoll ==
    /\ turn = "polling" /\ turn' \in {"settled", "pending", "unwind"}
    /\ UNCHANGED work
Dispatch ==
    /\ turn \in {"settled", "pending", "unwind"} /\ turn' = "released"
    /\ UNCHANGED work

Claim(w) ==
    /\ phase = "ready" /\ owner = "none"
    /\ (w = "auto" /\ turn = "released") \/ (w = "manual" /\ observer = "waiting")
    /\ phase' = "running" /\ owner' = w
    /\ UNCHANGED <<turn,paused,retired,runs,observer,deadline>>
Park ==
    /\ phase = "running" /\ owner = "auto" /\ ~paused
    /\ phase' = "ready" /\ paused' = TRUE /\ owner' = "none"
    /\ UNCHANGED <<turn,retired,runs,observer,deadline>>
Cleanup ==
    /\ phase = "running" /\ phase' = "cleaned" /\ runs' = runs + 1
    /\ UNCHANGED <<turn,owner,paused,retired,observer,deadline>>
Publish ==
    /\ phase = "cleaned" /\ phase' = "removed" /\ retired' = FALSE
    /\ UNCHANGED <<turn,owner,paused,runs,observer,deadline>>
Notify ==
    /\ phase = "removed" /\ phase' = "done" /\ owner' = "none"
    /\ UNCHANGED <<turn,retired,paused,runs,observer,deadline>>
Timeout ==
    /\ observer = "waiting" /\ owner = "auto" /\ retired /\ ~deadline
    /\ deadline' = TRUE /\ observer' = "pending"
    /\ UNCHANGED <<turn,phase,owner,paused,retired,runs>>
Observe ==
    /\ observer = "waiting" /\ phase = "done"
    /\ observer' = "complete"
    /\ UNCHANGED <<turn,phase,owner,paused,retired,runs,deadline>>

Next == Claim("auto") \/ Claim("manual") \/ Park \/ Cleanup \/ Publish \/
        Notify \/ Timeout \/ Observe \/ FinishPoll \/ Dispatch \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Claim("auto")) /\ WF_v(Cleanup) /\
        WF_v(Publish) /\ WF_v(Notify) /\ WF_v(Observe)
        /\ WF_v(FinishPoll) /\ WF_v(Dispatch)
AfterPoll == owner = "auto" => turn = "released"
SingleCleanup == runs <= 1 /\ (~retired => runs = 1)
PublishBeforeNotify == (phase = "done" \/ observer = "complete") => ~retired
Budget == observer = "pending" => deadline
Progress == <>(~retired /\ observer # "waiting" /\ turn = "released")
=============================================================================
