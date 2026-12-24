------------------------- MODULE FiniteDispatch --------------------------
EXTENDS Naturals, FiniteSets
\* One blocking worker, one active IO slot, one bounded queue. A pending
\* future frees its executor thread but still owns the task slot.
Ids == 1..4
IO == {1,2}
Bytes(set) == Cardinality(set) + Cardinality(set \cap {1,3})
VARIABLES phase, charged, notified, stopped
v == <<phase,charged,notified,stopped>>
Waiting == {i \in Ids: phase[i] = "queued"}
Live == {i \in Ids: phase[i] \in {"granted","running","pending","dropping"}}
Free(i) == IF i \in IO THEN charged \cap IO = {} ELSE charged \ IO = {}
Init == /\ phase = [i \in Ids |-> "new"] /\ charged = {}
        /\ notified = {} /\ stopped = {}
Submit(i) ==
    /\ phase[i] = "new" /\ Cardinality(Waiting) < 2 /\ Bytes(Waiting \cup {i}) <= 3
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ UNCHANGED <<charged,notified,stopped>>
Grant(i) ==
    /\ i \in Waiting /\ i \notin stopped /\ Free(i)
    /\ phase' = [phase EXCEPT ![i] = "granted"]
    /\ charged' = charged \cup {i} /\ UNCHANGED <<notified,stopped>>
Start(i) ==
    /\ phase[i] = "granted" /\ i \notin stopped
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<charged,notified,stopped>>
Park(i) ==
    /\ i \in IO /\ phase[i] = "running"
    /\ phase' = [phase EXCEPT ![i] = "pending"]
    /\ charged' = charged /\ UNCHANGED <<notified,stopped>>
Stop(i) ==
    /\ i \in Waiting \cup Live /\ i \notin stopped
    /\ stopped' = stopped \cup {i} /\ UNCHANGED <<phase,charged,notified>>
Dispose(i) ==
    /\ phase[i] \in {"running","pending"} \/ (phase[i] = "granted" /\ i \in stopped)
    /\ phase' = [phase EXCEPT ![i] = "dropping"]
    /\ UNCHANGED <<charged,notified,stopped>>
Release(i) ==
    /\ phase[i] = "dropping" \/ (i \in Waiting /\ i \in stopped)
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ charged' = charged \ {i} /\ notified' = notified \cup {i}
    /\ UNCHANGED stopped
Progress(i) == Grant(i) \/ Start(i) \/ Dispose(i) \/ Release(i)
Next == (notified = Ids /\ UNCHANGED v)
    \/ (\E i \in Ids: Progress(i) \/ Submit(i) \/ Stop(i) \/ Park(i))
Spec == Init /\ [][Next]_v /\ (\A i \in Ids: WF_v(Progress(i)))
Bound == Cardinality(Waiting) <= 2 /\ Bytes(Waiting) <= 3 /\
         Cardinality(charged \cap IO) <= 1 /\ Cardinality(charged \ IO) <= 1
Held == charged = Live
AfterDisposal == notified = {i \in Ids: phase[i] = "done"}
NoLateStart == [][\A i \in stopped: phase[i] = "granted" => phase'[i] # "running"]_v
Drains == \A i \in Ids: i \in Waiting \cup Live ~> i \in notified
=============================================================================
