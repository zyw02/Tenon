---------------------------- MODULE DeadlineTransfer ---------------------------
EXTENDS Integers
\* Integer time without clock jumps. Pairwise offset is at most Skew.
\* Zero result means the receiver did not admit the call. Each accepted
\* deadline is expressed here in physical time to compare the budgets.
Offsets == -1..1
Skew == 2
Arrivals == 0..5
Caps == 1..3
VARIABLES phase, origin, first, second, arrival, localLimit
v == <<phase, origin, first, second, arrival, localLimit>>
LocalEnd(parent, sender, receiver, now, cap) ==
    LET left == parent + sender - (now + receiver) - Skew
    IN IF left <= 0 THEN 0 ELSE now + (IF left < cap THEN left ELSE cap)
Init ==
    /\ phase = 0 /\ origin \in 1..5
    /\ first = 0 /\ second = 0 /\ arrival = 0 /\ localLimit = 0
Receive(now, sender, receiver, cap) ==
    /\ phase = 0 /\ phase' = 1
    /\ first' = LocalEnd(origin, sender, receiver, now, cap)
    /\ arrival' = now /\ localLimit' = now + cap
    /\ UNCHANGED <<origin, second>>
Forward(now, sender, receiver, cap) ==
    /\ phase = 1 /\ first > 0 /\ now >= arrival /\ phase' = 2
    /\ second' = LocalEnd(first, sender, receiver, now, cap)
    /\ arrival' = now /\ localLimit' = now + cap
    /\ UNCHANGED <<origin, first>>
Next ==
    \E now \in Arrivals, sender \in Offsets, receiver \in Offsets, cap \in Caps:
        Receive(now, sender, receiver, cap) \/ Forward(now, sender, receiver, cap)
Spec == Init /\ [][Next]_v
NeverExtends == (first = 0 \/ first <= origin) /\ (second = 0 \/ second <= first)
LocalCap == (phase = 1 => first <= localLimit) /\ (phase = 2 => second <= localLimit)
===============================================================================
