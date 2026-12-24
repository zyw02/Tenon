-------------------- MODULE SenderBackpressure ---------------------------
EXTENDS Naturals, FiniteSets, Sequences

\* One fair line after ordering by the service scheduler. A provider credit
\* may be blocked by an independent scope. No request is copied into a
\* second dispatcher. A cancelled reservation relinquishes its turn.
Ids == 1..3
VARIABLES width, capacity, phase, line, busy, active, buffered, entries
v == <<width,capacity,phase,line,busy,active,buffered,entries>>
Waiting == {i \in Ids: phase[i] \in {"sender","queued"}}
Held == {i \in Ids: phase[i] \in {"reserved","running"}}
Finished == {i \in Ids: phase[i] \in {"done","cancelled"}}
Members == {line[j] : j \in 1..Len(line)}
Room == Cardinality(buffered) < capacity
Init == /\ width \in 1..2 /\ capacity \in 0..1
        /\ busy \in BOOLEAN
        /\ active = {} /\ buffered = {} /\ line = <<>>
        /\ phase = [i \in Ids |-> "new"]
        /\ entries = [i \in Ids |-> 0]
Send(i) ==
    /\ phase[i] = "new"
    /\ phase' = [phase EXCEPT ![i] = IF Room THEN "queued" ELSE "sender"]
    /\ buffered' = IF Room THEN buffered \cup {i} ELSE buffered
    /\ line' = Append(line,i)
    /\ UNCHANGED <<width,capacity,busy,entries,active>>
Reserve ==
    /\ line # <<>> /\ Cardinality(active) < width
    /\ LET i == Head(line) IN
       /\ active' = active \cup {i}
       /\ buffered' = buffered \ {i}
       /\ phase' = [phase EXCEPT ![i] = "reserved"]
    /\ line' = Tail(line)
    /\ UNCHANGED <<width,capacity,busy,entries>>
Enter(i) ==
    /\ phase[i] = "reserved"
    /\ phase' = [phase EXCEPT ![i] = IF busy THEN "quota" ELSE "running"]
    /\ entries' = [entries EXCEPT ![i] = IF busy THEN @ ELSE @+1]
    /\ active' = IF busy THEN active \ {i} ELSE active
    /\ UNCHANGED <<width,capacity,line,busy,buffered>>
Release == /\ busy /\ busy' = FALSE
           /\ UNCHANGED <<width,capacity,line,entries,active,buffered,phase>>
Retry(i) ==
    /\ phase[i] = "quota" /\ ~busy
    /\ phase' = [phase EXCEPT ![i] = "new"]
    /\ UNCHANGED <<width,capacity,line,busy,entries,active,buffered>>
Finish(i) ==
    /\ phase[i] = "running"
    /\ active' = active \ {i}
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<width,capacity,line,busy,entries,buffered>>
Cancel(i) ==
    /\ phase[i] \in {"queued","sender","reserved","quota"}
    /\ active' = active \ {i}
    /\ buffered' = buffered \ {i}
    /\ line' = SelectSeq(line,LAMBDA j: j # i)
    /\ phase' = [phase EXCEPT ![i] = "cancelled"]
    /\ UNCHANGED <<width,capacity,busy,entries>>
Next == Release \/ Reserve \/ \E i \in Ids: Send(i) \/ Enter(i) \/ Retry(i) \/ Finish(i) \/ Cancel(i)
Spec == Init /\ [][Next]_v /\ WF_v(Reserve) /\ WF_v(Release)
        /\ \A i \in Ids: WF_v(Send(i)) /\ WF_v(Enter(i)) /\ WF_v(Retry(i)) /\ WF_v(Finish(i))
Bound == Cardinality(active) <= width /\ Cardinality(buffered) <= capacity
Conservation ==
    /\ active = Held /\ buffered = {i \in Ids: phase[i] = "queued"}
    /\ Members = Waiting /\ Len(line) = Cardinality(Members)
ExactlyOnce == \A i \in Ids: entries[i] = (IF phase[i] \in {"running","done"} THEN 1 ELSE 0)
Drained == <>(Finished = Ids)
==========================================================================
