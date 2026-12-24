--------------------------- MODULE CollectorHandoff ---------------------------
EXTENDS Naturals
\* Last holder releases an automatic cleanup. One explicit collector joins.
\* Removing the retired revision and signalling the peer are separate steps.
VARIABLES phase, owner, paused, retired, runs, observer, deadline
v == <<phase,owner,paused,retired,runs,observer,deadline>>

Init ==
    /\ phase = "ready" /\ owner = "none" /\ paused = FALSE
    /\ retired = TRUE /\ runs = 0 /\ observer = "waiting" /\ deadline = FALSE

Claim(w) ==
    /\ phase = "ready" /\ owner = "none"
    /\ w = "auto" \/ (w = "manual" /\ observer = "waiting")
    /\ phase' = "running" /\ owner' = w
    /\ UNCHANGED <<paused,retired,runs,observer,deadline>>
Park ==
    /\ phase = "running" /\ owner = "auto" /\ ~paused
    /\ phase' = "ready" /\ paused' = TRUE /\ owner' = "none"
    /\ UNCHANGED <<retired,runs,observer,deadline>>
Cleanup ==
    /\ phase = "running" /\ phase' = "cleaned" /\ runs' = runs + 1
    /\ UNCHANGED <<owner,paused,retired,observer,deadline>>
Publish ==
    /\ phase = "cleaned" /\ phase' = "removed" /\ retired' = FALSE
    /\ UNCHANGED <<owner,paused,runs,observer,deadline>>
Notify ==
    /\ phase = "removed" /\ phase' = "done" /\ owner' = "none"
    /\ UNCHANGED <<retired,paused,runs,observer,deadline>>
Timeout ==
    /\ observer = "waiting" /\ owner = "auto" /\ retired /\ ~deadline
    /\ deadline' = TRUE /\ observer' = "pending"
    /\ UNCHANGED <<phase,owner,paused,retired,runs>>
Observe ==
    /\ observer = "waiting" /\ phase = "done"
    /\ observer' = "complete"
    /\ UNCHANGED <<phase,owner,paused,retired,runs,deadline>>

Next == Claim("auto") \/ Claim("manual") \/ Park \/ Cleanup \/ Publish \/
        Notify \/ Timeout \/ Observe \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Claim("auto")) /\ WF_v(Cleanup) /\
        WF_v(Publish) /\ WF_v(Notify) /\ WF_v(Observe)
SingleCleanup == runs <= 1 /\ (~retired => runs = 1)
PublishBeforeNotify == (phase = "done" \/ observer = "complete") => ~retired
Budget == observer = "pending" => deadline
Progress == <>(~retired /\ observer # "waiting")
=============================================================================
