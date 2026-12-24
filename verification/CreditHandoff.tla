-------------------------- MODULE CreditHandoff ---------------------------
EXTENDS Naturals, FiniteSets, Sequences
\* Abstract successful local operations, the all-stripe snapshot (or bitmap
\* exchange), queued handoff before wake, and cancellation before re-poll.
\* A slot stands for one credit. A multiplexed stripe can have many credits.
Ids == 1..4
Slots == 1..2
Empty == [s \in Slots |-> 0]
VARIABLES central, local, shared, phase, q, admissions, finished
v == <<central,local,shared,phase,q,admissions,finished>>
Held == {i \in Ids: phase[i] \in {"running", "reserved"}}
Waiting == {i \in Ids: phase[i] = "waiting"}
Owners(a) == {a[s]: s \in Slots} \ {0}
Used(a) == {s \in Slots: a[s] # 0}
Init == /\ central = FALSE /\ local = Empty /\ shared = Empty
        /\ phase = [i \in Ids |-> "new"] /\ q = <<>>
        /\ admissions = 0 /\ finished = 0
Take(i,s) ==
    /\ phase[i] = "new" /\ q = <<>>
    /\ IF central THEN
        /\ shared[s] = 0 /\ shared' = [shared EXCEPT ![s] = i] /\ UNCHANGED local
       ELSE
        /\ local[s] = 0 /\ local' = [local EXCEPT ![s] = i] /\ UNCHANGED shared
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ admissions' = admissions + 1 /\ UNCHANGED <<central,q,finished>>
\* At a racing miss any subset may already have returned. The caller
\* checks the resulting counters again before deciding whether to wait.
Collect ==
    /\ ~central /\ local # Empty /\ central' = TRUE
    /\ shared' = local /\ local' = Empty
    /\ UNCHANGED <<q,phase,admissions,finished>>
Enqueue(i) ==
    /\ central /\ Used(shared) = Slots /\ phase[i] = "new"
    /\ q' = Append(q,i) /\ phase' = [phase EXCEPT ![i] = "waiting"]
    /\ UNCHANGED <<central,local,shared,admissions,finished>>
Cancel(i) ==
    /\ i \in Waiting /\ q' = SelectSeq(q,LAMBDA t: t # i)
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<central,local,shared,admissions,finished>>
Claim(i) ==
    /\ phase[i] = "reserved" /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<central,local,shared,q,admissions,finished>>
\* Both normal completion and cancellation of an unclaimed reservation.
Return(i,s) ==
    /\ i \in Held /\ UNCHANGED central
    /\ finished' = finished + 1
    /\ IF central THEN
        /\ shared[s] = i /\ shared' = [shared EXCEPT ![s] = IF q = <<>> THEN 0 ELSE Head(q)]
        /\ UNCHANGED local
       ELSE
        /\ local[s] = i /\ local' = [local EXCEPT ![s] = 0] /\ UNCHANGED shared
    /\ IF q = <<>> THEN
        /\ phase' = [phase EXCEPT ![i] = "done"] /\ UNCHANGED <<q,admissions>>
       ELSE
        /\ q' = Tail(q) /\ admissions' = admissions + 1
        /\ phase' = [phase EXCEPT ![i] = "done", ![Head(q)] = "reserved"]
Reopen ==
    /\ central /\ shared = Empty /\ q = <<>> /\ central' = FALSE
    /\ UNCHANGED <<shared,local,q,phase,admissions,finished>>
Progress(i) == Claim(i) \/ (\E s \in Slots: Return(i,s))
Next == Collect \/ Reopen \/ (\E i \in Ids:
    (\E s \in Slots: Take(i,s)) \/ Enqueue(i) \/ Cancel(i) \/ Progress(i))
Spec == Init /\ [][Next]_v /\ (\A i \in Ids: WF_v(Progress(i))) /\ WF_v(Reopen)
Exclusive == IF central THEN local = Empty ELSE shared = Empty /\ q = <<>>
Accounted == /\ Held = Owners(local) \cup Owners(shared)
             /\ Cardinality(Held) = Cardinality(Used(local)) + Cardinality(Used(shared))
             /\ admissions = Cardinality(Held) + finished
Bounded == Cardinality(Held) <= Cardinality(Slots) /\ admissions <= Cardinality(Ids)
NoLostWait == /\ Waiting = {q[i]: i \in DOMAIN q}
              /\ Len(q) = Cardinality(Waiting)
              /\ (Len(q) > 0 => Used(shared) = Slots)
Served == \A i \in Ids: i \in Waiting \cup Held ~> phase[i] = "done"
Resumes == central ~> ~central
=============================================================================
