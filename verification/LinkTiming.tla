----------------------------- MODULE LinkTiming -----------------------------
EXTENDS Naturals
\* One established link, one call, no reconnection. While healthy, a complete
\* frame arrives at each pulse. Cut prevents further complete frames. Local
\* work, partial input and outbound pings do not complete a read.
VARIABLES plan, silent, alive, beat, credit, sinceFrame, budget, elapsed
v == <<plan, silent, alive, beat, credit, sinceFrame, budget, elapsed>>
Plans == {p \in [pulse : 1..2, idle : 2..4, request : {1,5}] : p.pulse < p.idle}
Init ==
    /\ plan \in Plans /\ silent = FALSE /\ alive = TRUE
    /\ beat = plan.pulse /\ credit = plan.idle /\ sinceFrame = 0
    /\ budget = plan.request /\ elapsed = 0
Cut ==
    /\ alive /\ ~silent /\ silent' = TRUE
    /\ UNCHANGED <<plan,alive,beat,credit,sinceFrame,budget,elapsed>>
Tick ==
    /\ alive
    /\ LET inbound == ~silent /\ beat = 1
           left == IF inbound THEN plan.idle ELSE credit - 1
       IN /\ credit' = left
          /\ alive' = (left > 0)
          /\ sinceFrame' = IF inbound THEN 0 ELSE sinceFrame + 1
    /\ beat' = IF beat = 1 THEN plan.pulse ELSE beat - 1
    /\ budget' = IF budget > 0 THEN budget - 1 ELSE 0
    /\ elapsed' = IF elapsed < plan.request THEN elapsed + 1 ELSE elapsed
    /\ UNCHANGED <<plan,silent>>
Spec == Init /\ [][Cut \/ Tick]_v /\ WF_v(Tick)
ExactRead == credit + sinceFrame = plan.idle
Expires == alive = (sinceFrame < plan.idle)
Independent == budget + elapsed = plan.request
Healthy == ~silent => alive
Withdraw == silent ~> ~alive
Terminates == <>(~alive \/ budget = 0)
=============================================================================
