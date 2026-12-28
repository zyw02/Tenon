-------------------------------- MODULE DialRetry ---------------------------
EXTENDS Naturals
\* One supervisor after an observed handshake failure. Time is abstract:
\* slow rejected-peer probes wait longer than uncertain transport retries.
\* A local pause and resume makes a new activation with an immediate attempt.
Transport == "transport"
Rejected == {"authentication", "protocol"}
Wait(kind) == IF kind = Transport THEN 1 ELSE 3
VARIABLES kind, phase, left, repaired, linked, violation
v == <<kind, phase, left, repaired, linked, violation>>
Init ==
    /\ kind \in {Transport} \cup Rejected
    /\ phase = 0 /\ left = Wait(kind)
    /\ repaired = FALSE /\ linked = FALSE /\ violation = FALSE
Tick ==
    /\ phase # 1 /\ left > 0 /\ left' = left - 1
    /\ UNCHANGED <<kind, phase, repaired, linked, violation>>
Retry ==
    /\ ~linked /\ phase # 1 /\ left = 0
    /\ linked' = repaired
    /\ left' = IF repaired THEN 0 ELSE Wait(kind)
    /\ violation' = (violation \/ left > 0 \/ phase = 1)
    /\ UNCHANGED <<kind, phase, repaired>>
Repair ==
    /\ ~repaired /\ repaired' = TRUE
    /\ UNCHANGED <<kind, phase, left, linked, violation>>
Pause ==
    /\ phase = 0 /\ phase' = 1
    /\ linked' = FALSE
    /\ UNCHANGED <<kind, left, repaired, violation>>
Resume ==
    /\ phase = 1 /\ phase' = 2 /\ left' = 0
    /\ UNCHANGED <<kind, repaired, linked, violation>>
Next == Tick \/ Retry \/ Repair \/ Pause \/ Resume \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Tick) /\ WF_v(Retry) /\ WF_v(Resume)
NoEarlyAttempt == ~violation
Recover == repaired ~> linked
=============================================================================
