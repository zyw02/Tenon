-------------------- MODULE SenderBackpressure ---------------------------
EXTENDS Naturals, FiniteSets, Sequences

\* One fair line after ordering by the service scheduler. A provider credit
\* may be blocked by an independent scope. No request is copied into a
\* second dispatcher. A cancelled reservation relinquishes its turn.
Ids == 1..3
Cost(i) == i - 1
Bytes(S) == Cardinality(UNION {{<<i,b>>: b \in 1..Cost(i)}: i \in S})
VARIABLES width, capacity, phase, line, busy, active, buffered, entries,
          limits, senderBytes, quotaBytes
v == <<width,capacity,phase,line,busy,active,buffered,entries,
       limits,senderBytes,quotaBytes>>
Waiting == {i \in Ids: phase[i] \in {"sender","queued"}}
Senders == {i \in Ids: phase[i] = "sender"}
Parked == {i \in Ids: phase[i] = "quota"}
Held == {i \in Ids: phase[i] \in {"reserved","running"}}
Finished == {i \in Ids: phase[i] \in {"done","cancelled","rejected"}}
Members == {line[j] : j \in 1..Len(line)}
Immediate == line = <<>> /\ Cardinality(active) < width
Room(i) == Cardinality(buffered) < capacity /\ Cost(i) <= 1
Fits(i) == /\ Cardinality(Senders \cup Parked) < limits[1]
           /\ senderBytes + quotaBytes + Cost(i) <= limits[2]
Init == /\ width \in 1..2 /\ capacity \in 0..1
        /\ limits \in {<<0,3>>,<<1,3>>,<<3,0>>,<<3,2>>,<<3,3>>}
        /\ busy \in BOOLEAN
        /\ active = {} /\ buffered = {} /\ line = <<>>
        /\ senderBytes = 0 /\ quotaBytes = 0
        /\ phase = [i \in Ids |-> "new"]
        /\ entries = [i \in Ids |-> 0]
Send(i) ==
    /\ phase[i] = "new"
    /\ IF Immediate
       THEN /\ active' = active \cup {i}
            /\ phase' = [phase EXCEPT ![i] = "reserved"]
            /\ UNCHANGED <<buffered,senderBytes,line>>
       ELSE /\ phase' = [phase EXCEPT ![i] = IF Room(i) THEN "queued"
                          ELSE IF Fits(i) THEN "sender" ELSE "rejected"]
            /\ buffered' = IF Room(i) THEN buffered \cup {i} ELSE buffered
            /\ senderBytes' = IF ~Room(i) /\ Fits(i) THEN senderBytes + Cost(i) ELSE senderBytes
            /\ line' = IF Room(i) \/ Fits(i) THEN Append(line,i) ELSE line
            /\ UNCHANGED active
    /\ UNCHANGED <<width,capacity,busy,entries,limits,quotaBytes>>
Reserve ==
    /\ line # <<>> /\ Cardinality(active) < width
    /\ LET i == Head(line) IN
       /\ active' = active \cup {i}
       /\ buffered' = buffered \ {i}
       /\ senderBytes' = IF i \in Senders THEN senderBytes - Cost(i) ELSE senderBytes
       /\ phase' = [phase EXCEPT ![i] = "reserved"]
    /\ line' = Tail(line)
    /\ UNCHANGED <<width,capacity,busy,entries,limits,quotaBytes>>
Enter(i) ==
    /\ phase[i] = "reserved"
    /\ phase' = [phase EXCEPT ![i] = IF ~busy THEN "running"
                      ELSE IF Fits(i) THEN "quota" ELSE "rejected"]
    /\ entries' = [entries EXCEPT ![i] = IF busy THEN @ ELSE @+1]
    /\ active' = IF busy THEN active \ {i} ELSE active
    /\ quotaBytes' = IF busy /\ Fits(i) THEN quotaBytes + Cost(i) ELSE quotaBytes
    /\ UNCHANGED <<width,capacity,line,busy,buffered,limits,senderBytes>>
Release == /\ busy /\ busy' = FALSE
           /\ UNCHANGED <<width,capacity,line,entries,active,buffered,phase,
                          limits,senderBytes,quotaBytes>>
Retry(i) ==
    /\ phase[i] = "quota" /\ ~busy
    /\ phase' = [phase EXCEPT ![i] = "new"]
    /\ quotaBytes' = quotaBytes - Cost(i)
    /\ UNCHANGED <<width,capacity,line,busy,entries,active,buffered,limits,senderBytes>>
Finish(i) ==
    /\ phase[i] = "running"
    /\ active' = active \ {i}
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<width,capacity,line,busy,entries,buffered,limits,senderBytes,quotaBytes>>
Cancel(i) ==
    /\ phase[i] \in {"queued","sender","reserved","quota"}
    /\ active' = active \ {i}
    /\ buffered' = buffered \ {i}
    /\ line' = SelectSeq(line,LAMBDA j: j # i)
    /\ senderBytes' = IF i \in Senders THEN senderBytes - Cost(i) ELSE senderBytes
    /\ quotaBytes' = IF i \in Parked THEN quotaBytes - Cost(i) ELSE quotaBytes
    /\ phase' = [phase EXCEPT ![i] = "cancelled"]
    /\ UNCHANGED <<width,capacity,busy,entries,limits>>
Next == Release \/ Reserve \/ \E i \in Ids: Send(i) \/ Enter(i) \/ Retry(i) \/ Finish(i) \/ Cancel(i)
Spec == Init /\ [][Next]_v /\ WF_v(Reserve) /\ WF_v(Release)
        /\ \A i \in Ids: WF_v(Send(i)) /\ WF_v(Enter(i)) /\ WF_v(Retry(i)) /\ WF_v(Finish(i))
Bound == /\ Cardinality(active) <= width /\ Cardinality(buffered) <= capacity
         /\ Cardinality(Senders \cup Parked) <= limits[1]
         /\ senderBytes + quotaBytes <= limits[2]
Conservation ==
    /\ active = Held /\ buffered = {i \in Ids: phase[i] = "queued"}
    /\ Members = Waiting /\ Len(line) = Cardinality(Members)
    /\ senderBytes = Bytes(Senders) /\ quotaBytes = Bytes(Parked)
ExactlyOnce == \A i \in Ids: entries[i] = (IF phase[i] \in {"running","done"} THEN 1 ELSE 0)
Drained == <>(Finished = Ids)
==========================================================================
