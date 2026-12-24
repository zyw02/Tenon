------------------------- MODULE ReplicaRouting ---------------------------
EXTENDS Naturals, FiniteSets

\* One plugin activation, two single-call handlers, two routing grants.
\* Requests 1,2 arrive in that order for the same key. Request 3 is independent.
\* A grant closes to new calls before its outstanding reservations drain.
Ids == 1..3
Keys == 1..2
Key(i) == IF i = 3 THEN 2 ELSE 1
VARIABLES phase, owner, slot, open, available
v == <<phase, owner, slot, open, available>>
Active == {i \in Ids: phase[i] \in {"reserved","running"}}
Waiting == {i \in Ids: phase[i] = "waiting"}
Held(k) == {i \in (Active \cup Waiting): Key(i) = k}
Init ==
    /\ phase = [i \in Ids |-> "new"]
    /\ owner = [k \in Keys |-> 0]
    /\ slot = [i \in Ids |-> 0]
    /\ open = Keys /\ available = {1,2}

Enqueue(i) ==
    /\ phase[i] = "new" /\ Key(i) \in open
    /\ i # 2 \/ phase[1] # "new"
    /\ phase' = [phase EXCEPT ![i] = "waiting"]
    /\ UNCHANGED <<owner,slot,open,available>>

Reserve(i) ==
    /\ i \in Waiting
    /\ \A j \in Held(Key(i)): i <= j
    /\ \E s \in available:
        /\ \A j \in Active: slot[j] # s
        /\ owner[Key(i)] \in {0,s}
        /\ owner' = [owner EXCEPT ![Key(i)] = s]
        /\ slot' = [slot EXCEPT ![i] = s]
    /\ phase' = [phase EXCEPT ![i] = "reserved"]
    /\ UNCHANGED <<open,available>>

Begin(i) ==
    /\ phase[i] = "reserved"
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<owner,slot,open,available>>

\* Waiting and reserved futures may be dropped. A running handler must exit.
Return(i) ==
    /\ i \in (Active \cup Waiting)
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<owner,slot,open,available>>

Close(k) ==
    /\ k \in open /\ open' = open \ {k}
    /\ UNCHANGED <<phase,owner,slot,available>>

Forget(k) ==
    /\ k \notin open /\ Held(k) = {} /\ owner[k] # 0
    /\ owner' = [owner EXCEPT ![k] = 0]
    /\ UNCHANGED <<phase,slot,open,available>>

Shrink ==
    /\ 2 \in available /\ 2 \notin {owner[k]: k \in Keys}
    /\ available' = {1}
    /\ UNCHANGED <<phase,owner,slot,open>>

Next == Shrink \/ (\E k \in Keys: Close(k) \/ Forget(k))
        \/ (\E i \in Ids: Enqueue(i) \/ Reserve(i) \/ Begin(i) \/ Return(i))
Spec == Init /\ [][Next]_v
    /\ (\A i \in Ids: WF_v(Reserve(i)) /\ WF_v(i \in Active /\ Return(i)))
    /\ (\A k \in Keys: WF_v(Forget(k)))

Ordered == 2 \in Active => phase[1] = "done"
Exclusive == \A i,j \in Active: i = j \/ (slot[i] # slot[j] /\ Key(i) # Key(j))
Stable == slot[1] # 0 /\ slot[2] # 0 => slot[1] = slot[2]
LiveOwner == \A k \in Keys: owner[k] = 0 \/ owner[k] \in available
Reserved == \A i \in Active: slot[i] = owner[Key(i)]
Progress == \A i \in Ids: (i \in Waiting) ~> (phase[i] = "done")
Collected == \A k \in Keys: (k \notin open) ~> (owner[k] = 0 /\ Held(k) = {})
=============================================================================
