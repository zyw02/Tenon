--------------------------- MODULE Scheduling ---------------------------------
EXTENDS Naturals, Sequences, FiniteSets

\* Two groups, four requests, two serial handlers. Reserve is distinct from
\* Begin: a woken future can be cancelled before polling the granted slot.
Ids == 1..4
Groups == 1..2
Slots == 1..2
Group(i) == IF i <= 3 THEN 1 ELSE 2
Bytes(i) == IF i = 2 THEN 2 ELSE 1
Members(q) == {q[j]: j \in 1..Len(q)}
Remove(q, i) == SelectSeq(q, LAMBDA j: j # i)
Capacity == 3
Budget == 3

VARIABLES phase, slot, q, turn, bytes, revoked, mode, wrong
v == <<phase,slot,q,turn,bytes,revoked,mode,wrong>>
Active == {i \in Ids: phase[i] \in {"selected","running","stopping"}}
Waiting == {i \in Ids: phase[i] = "waiting"}
Ready == IF mode = "wide" THEN Slots ELSE {1}
Available == Ready \ {slot[i]: i \in Active}
Init ==
    /\ phase = [i \in Ids |-> "new"] /\ slot = [i \in Ids |-> 0]
    /\ q = [g \in Groups |-> <<>>] /\ turn = <<>> /\ bytes = 0
    /\ revoked = {} /\ mode = "wide" /\ wrong = FALSE

Submit(i) ==
    LET g == Group(i) IN
    /\ phase[i] = "new"
    /\ Cardinality(Waiting) < Capacity /\ bytes + Bytes(i) <= Budget
    /\ phase' = [phase EXCEPT ![i] = "waiting"]
    /\ q' = [q EXCEPT ![g] = Append(@,i)]
    /\ turn' = IF Len(q[g]) = 0 THEN Append(turn,g) ELSE turn
    /\ bytes' = bytes + Bytes(i)
    /\ UNCHANGED <<slot,revoked,mode,wrong>>

Reserve ==
    /\ Len(turn) > 0 /\ Available # {}
    /\ LET g == Head(turn)
           i == Head(q[g])
           rest == Tail(turn) IN
        /\ q' = [q EXCEPT ![g] = Tail(@)]
        /\ turn' = IF Len(q[g]) = 1 THEN rest ELSE Append(rest,g)
        /\ phase' = [phase EXCEPT ![i] = "selected"]
        /\ \E s \in Available: slot' = [slot EXCEPT ![i] = s]
        /\ bytes' = bytes - Bytes(i)
    /\ UNCHANGED <<mode,revoked,wrong>>

Invalidate(i) ==
    /\ i \in Waiting \cup Active /\ i \notin revoked
    /\ revoked' = revoked \cup {i}
    /\ UNCHANGED <<phase,slot,q,turn,bytes,mode,wrong>>

Begin(i) ==
    /\ phase[i] = "selected" /\ i \notin revoked
    /\ wrong' = (wrong \/ i \in revoked)
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<q,turn,bytes,slot,revoked,mode>>

Cancel(i) ==
    LET g == Group(i) IN
    /\ i \in revoked /\ phase[i] \in {"waiting","selected","running"}
    /\ phase' = [phase EXCEPT ![i] = IF @ = "running" THEN "stopping" ELSE "done"]
    /\ slot' = IF phase[i] = "selected" THEN [slot EXCEPT ![i] = 0] ELSE slot
    /\ q' = [q EXCEPT ![g] = Remove(@,i)]
    /\ turn' = IF q[g] = <<i>> THEN Remove(turn,g) ELSE turn
    /\ bytes' = IF i \in Waiting THEN bytes - Bytes(i) ELSE bytes
    /\ UNCHANGED <<mode,revoked,wrong>>

Finish(i) ==
    /\ phase[i] \in {"running","stopping"}
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ slot' = [slot EXCEPT ![i] = 0]
    /\ UNCHANGED <<q,turn,bytes,mode,revoked,wrong>>

Resize ==
    /\ \/ mode = "wide" /\ mode' = "drain"
       \/ mode = "drain" /\ 2 \notin {slot[i]: i \in Active} /\ mode' = "small"
       \/ mode \in {"drain","small"} /\ mode' = "wide"
    /\ UNCHANGED <<phase,slot,q,turn,bytes,revoked,wrong>>

Next ==
    \/ Reserve \/ Resize
    \/ \E i \in Ids: Submit(i) \/ Invalidate(i) \/ Begin(i) \/ Cancel(i) \/ Finish(i)
    \/ UNCHANGED v
Spec == Init /\ [][Next]_v
    /\ WF_v(Reserve)
    /\ \A i \in Ids: WF_v(Begin(i)) /\ WF_v(Cancel(i)) /\ WF_v(Finish(i))

Bounded ==
    /\ Cardinality(Waiting) <= Capacity
    /\ bytes \in 0..Budget
    /\ bytes = Cardinality(Waiting) + Cardinality(Waiting \cap {2})
OnePlace ==
    /\ Members(turn) = {g \in Groups: Len(q[g]) > 0}
    /\ Len(turn) = Cardinality(Members(turn))
    /\ \A g \in Groups:
        /\ Members(q[g]) = {i \in Waiting: Group(i) = g}
        /\ Len(q[g]) = Cardinality(Members(q[g]))
KeptUntilExit ==
    /\ \A i \in Ids: (i \in Active) <=> (slot[i] \in Slots)
    /\ \A i,j \in Active: i # j => slot[i] # slot[j]
    /\ mode = "small" => \A i \in Active: slot[i] # 2
NoStaleStart == ~wrong
TakeTurns == [][ (Reserve /\ Len(turn) = 2) => Head(turn') = turn[2] ]_v
Drains == \A i \in Ids: (i \in Waiting \cup Active) ~> (phase[i] = "done")
=============================================================================
