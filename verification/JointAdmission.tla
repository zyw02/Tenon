--------------------------- MODULE JointAdmission ---------------------------
EXTENDS Naturals, FiniteSets
\* One eligible head per activation, two unit-capacity downstream lanes.
\* A flexible head joins both waiting lists with a single ticket.
\* Wake deliveries can interleave. Only a grant takes capacity and a grant
\* to a waiting future remains charged until the call finishes or is dropped.
Ids == 1..4
Lanes == 1..2
Paths(i) == CASE i = 1 -> {1} [] i = 2 -> {2} [] OTHER -> Lanes
VARIABLES phase, held, listed, ticket, next, ordered
v == <<phase, held, listed, ticket, next, ordered>>
Waiting == {i \in Ids: phase[i] = "waiting"}
Active == {i \in Ids: phase[i] \in {"reserved","running"}}
First(i,l) == \A j \in listed[l]: ticket[i] <= ticket[j]
Clear(i) == [l \in Lanes |-> listed[l] \ {i}]

Init ==
    /\ phase = [i \in Ids |-> "new"]
    /\ held = [i \in Ids |-> 0]
    /\ listed = [l \in Lanes |-> {}]
    /\ ticket = [i \in Ids |-> 0]
    /\ next = 1 /\ ordered = TRUE

Join(i) ==
    /\ phase[i] = "new"
    /\ phase' = [phase EXCEPT ![i] = "waiting"]
    /\ ticket' = [ticket EXCEPT ![i] = next]
    /\ next' = next + 1
    /\ listed' = [l \in Lanes |-> IF l \in Paths(i) THEN listed[l] \cup {i} ELSE listed[l]]
    /\ UNCHANGED <<held, ordered>>

Grant(i) ==
    /\ i \in Waiting
    /\ \E l \in Paths(i):
        /\ First(i,l)
        /\ \A j \in Active: held[j] # l
        /\ held' = [held EXCEPT ![i] = l]
        /\ ordered' = (\A j \in Waiting: l \notin Paths(j) \/ ticket[i] <= ticket[j])
    /\ listed' = Clear(i)
    /\ phase' = [phase EXCEPT ![i] = "reserved"]
    /\ UNCHANGED <<ticket, next>>

Begin(i) ==
    /\ phase[i] = "reserved"
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<held, listed, ticket, next, ordered>>

CancelWaiting(i) ==
    /\ i \in Waiting
    /\ listed' = Clear(i)
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<held, ticket, next, ordered>>

Return(i) ==
    /\ i \in Active
    /\ held' = [held EXCEPT ![i] = 0]
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<listed, ticket, next, ordered>>

Next == \E i \in Ids: Join(i) \/ Grant(i) \/ Begin(i) \/ CancelWaiting(i) \/ Return(i)
Spec == Init /\ [][Next]_v /\ (\A i \in Ids: WF_v(Grant(i)) /\ WF_v(Return(i)))
Membership == \A l \in Lanes: listed[l] = {i \in Waiting: l \in Paths(i)}
Charge == \A i \in Ids: IF i \in Active THEN held[i] \in Paths(i) ELSE held[i] = 0
Exclusive == \A i,j \in Active: i = j \/ held[i] # held[j]
Ordered == ordered
Progress == \A i \in Ids: (i \in Waiting) ~> (phase[i] = "done")
=============================================================================
