------------------------ MODULE CapacityResume -----------------------------
EXTENDS Naturals

\* A capacity rejection and the later installation of a waiter are distinct.
\* The same protocol applies to preparation, instance and retirement capacity.
CONSTANTS MaxHealth, MaxHolds
VARIABLES health, committed, phase, busy, holds, rejected
v == <<health,committed,phase,busy,holds,rejected>>

Init ==
    /\ health = 1 /\ committed = 0 /\ phase = "run"
    /\ busy \in BOOLEAN /\ holds = 0 /\ rejected = FALSE

HealthChange ==
    /\ health < MaxHealth
    /\ health' = health + 1
    /\ phase' = "run"
    /\ UNCHANGED <<committed,busy,holds,rejected>>

Hold ==
    /\ ~busy /\ holds < MaxHolds
    /\ busy' = TRUE /\ holds' = holds + 1
    /\ UNCHANGED <<phase,health,committed,rejected>>

Release ==
    /\ busy /\ busy' = FALSE
    /\ phase' = IF phase = "wait" THEN "run" ELSE phase
    /\ UNCHANGED <<health,committed,holds,rejected>>

Attempt ==
    /\ phase = "run"
    /\ IF busy THEN /\ phase' = "blocked" /\ UNCHANGED committed
       ELSE /\ phase' = "done" /\ committed' = health
    /\ UNCHANGED <<health,busy,holds,rejected>>

Arm ==
    /\ phase = "blocked"
    /\ phase' = IF busy THEN "wait" ELSE "run"
    /\ UNCHANGED <<health,committed,busy,holds,rejected>>

\* A failed, different host selection is never a new durable target.
RejectHostChange ==
    /\ busy /\ ~rejected /\ rejected' = TRUE
    /\ UNCHANGED <<health,committed,busy,holds,phase>>

Next == HealthChange \/ Hold \/ Release \/ Attempt \/ Arm \/ RejectHostChange \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Release) /\ WF_v(Attempt) /\ WF_v(Arm)

TypeOK ==
    /\ health \in 1..MaxHealth /\ committed \in 0..health
    /\ phase \in {"run","blocked","wait","done"}
    /\ busy \in BOOLEAN /\ holds \in 0..MaxHolds /\ rejected \in BOOLEAN

NoLostRelease == phase = "wait" => busy
LatestHealth == phase = "done" => committed = health
CommitOnlyOnCapacity == [][committed' # committed => ~busy /\ committed' = health]_v
NoRejectedReplay == [][rejected' # rejected => UNCHANGED <<health,committed,phase>>]_v
Converges == <>[](phase = "done" /\ committed = health)
=============================================================================
