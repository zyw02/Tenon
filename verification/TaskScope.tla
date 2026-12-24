---------------------------- MODULE TaskScope ----------------------------
EXTENDS Naturals, FiniteSets
\* Groups 1 and 2 form a subtree. 3 owns independent work on the same
\* activation. Each may submit once. All three share ONE service permit.
Ids == 1..3
Below(g) == IF g = 1 THEN {1,2} ELSE {g}
VARIABLES phase, closed, stopped, charged, pending, joined, legal, isolated
v == <<phase, closed, stopped, charged, pending, joined, legal, isolated>>
Live == {i \in Ids : phase[i] \in {"queued","granted","running"}}
Held == {i \in Ids : phase[i] \in {"granted","running"}}
Init ==
    /\ phase = [i \in Ids |-> "idle"]
    /\ closed = {} /\ stopped = {} /\ charged = {}
    /\ pending = [i \in Ids |-> 0] /\ joined = {}
    /\ legal = TRUE /\ isolated = TRUE

Submit(i) ==
    /\ phase[i] = "idle" /\ i \notin closed
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ pending' = [g \in Ids |-> IF i \in Below(g) THEN pending[g]+1 ELSE pending[g]]
    /\ UNCHANGED <<closed, stopped, charged, joined, legal, isolated>>

Grant(i) ==
    /\ phase[i] = "queued" /\ charged = {}
    /\ phase' = [phase EXCEPT ![i] = "granted"]
    /\ charged' = {i}
    /\ UNCHANGED <<closed, stopped, pending, joined, legal, isolated>>

Begin(i) ==
    /\ phase[i] = "granted" /\ i \notin stopped
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ legal' = (i \notin stopped)
    /\ UNCHANGED <<closed, stopped, charged, pending, joined, isolated>>

Seal(g) ==
    /\ g \notin closed
    /\ closed' = closed \cup Below(g)
    /\ UNCHANGED <<phase, stopped, charged, pending, joined, legal, isolated>>

Cancel(s) ==
    /\ ~(s \subseteq stopped)
    /\ stopped' = stopped \cup s
    /\ closed' = closed \cup s
    /\ isolated' = ((stopped' \ stopped) \subseteq s)
    /\ UNCHANGED <<phase, charged, pending, joined, legal>>

Leave(i) ==
    /\ i \in Live /\ (phase[i] = "running" \/ i \in stopped)
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ charged' = charged \ {i}
    /\ pending' = [g \in Ids |-> IF i \in Below(g) THEN pending[g]-1 ELSE pending[g]]
    /\ UNCHANGED <<closed, stopped, joined, legal, isolated>>

Join(g) ==
    /\ g \in closed /\ pending[g] = 0 /\ g \notin joined
    /\ joined' = joined \cup {g}
    /\ UNCHANGED <<phase, closed, stopped, charged, pending, legal, isolated>>

Next == Cancel(Ids) \/ \E i \in Ids : Submit(i) \/ Grant(i) \/ Begin(i)
                                       \/ Seal(i) \/ Cancel(Below(i)) \/ Leave(i) \/ Join(i)
\* Progress assumes the executor polls a woken future and running work returns.
Spec == Init /\ [][Next]_v /\ (\A i \in Ids :
    WF_v(Grant(i)) /\ WF_v(Begin(i)) /\ WF_v(Leave(i)) /\ WF_v(Join(i)))
Capacity == charged = Held /\ Cardinality(Held) <= 1
Counting == \A g \in Ids : pending[g] = Cardinality(Below(g) \cap Live)
NoEarlyJoin == \A g \in joined : Below(g) \cap Live = {}
NoLateStart == legal
OnlySubtree == isolated
ClosedTree == stopped \subseteq closed /\ (\A g \in closed: Below(g) \subseteq closed)
Drains == \A g \in Ids : (g \in closed) ~> (g \in joined)
=============================================================================
