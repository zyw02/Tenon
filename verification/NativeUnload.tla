------------------------- MODULE NativeUnload --------------------------------
EXTENDS Naturals, FiniteSets

\* Each number denotes a different mapping, including rollback to the bytes
\* of an older generation. One caller may still enter the old hook after a
\* switch. The SDK's last task and the worker's TLS destructor are independent
\* obligations. The operating system can retain a library after dlclose.
CONSTANT Versions
Ids == 1..Versions
VARIABLES head, last, phase, caller, tasks, tls, ack, joined, mapped, attempted, certified
v == <<head,last,phase,caller,tasks,tls,ack,joined,mapped,attempted,certified>>

Init ==
    /\ head = 1 /\ last = 1 /\ caller = 0
    /\ phase = [i \in Ids |-> IF i = 1 THEN "live" ELSE "unused"]
    /\ tasks = {1} /\ tls = {1} /\ mapped = {1}
    /\ ack = {} /\ joined = {} /\ attempted = {} /\ certified = {}

Blocked == {i \in Ids : phase[i] = "blocked"}
Stage ==
    /\ last < Versions /\ phase[last] # "draft" /\ Blocked = {}
    /\ last' = last + 1 /\ phase' = [phase EXCEPT ![last+1] = "draft"]
    /\ mapped' = mapped \cup {last+1}
    /\ tasks' = tasks \cup {last+1} /\ tls' = tls \cup {last+1}
    /\ UNCHANGED <<head,caller,ack,joined,attempted,certified>>
Publish ==
    \* An already reserved candidate can finish independently of an older
    \* retirement. Quarantine rules out any further reservation for this ID.
    /\ phase[last] = "draft"
    /\ head' = last
    /\ phase' = [phase EXCEPT ![head] = "retired", ![last] = "live"]
    /\ UNCHANGED <<last,caller,tasks,tls,ack,joined,mapped,attempted,certified>>
Reject ==
    /\ phase[last] = "draft"
    /\ phase' = [phase EXCEPT ![last] = "retired"]
    /\ UNCHANGED <<head,last,caller,tasks,tls,ack,joined,mapped,attempted,certified>>
Enter ==
    /\ caller = 0 /\ caller' = head
    /\ UNCHANGED <<head,last,phase,tasks,tls,ack,joined,mapped,attempted,certified>>
Return ==
    /\ caller # 0 /\ caller' = 0
    /\ UNCHANGED <<head,last,phase,tasks,tls,ack,joined,mapped,attempted,certified>>

Seal(i) ==
    /\ phase[i] = "retired" /\ caller # i
    /\ phase' = [phase EXCEPT ![i] = "drain"]
    /\ UNCHANGED <<head,last,caller,tasks,tls,ack,joined,mapped,attempted,certified>>
TaskEnd(i) ==
    /\ phase[i] = "drain" /\ i \in tasks
    /\ tasks' = tasks \ {i}
    /\ UNCHANGED <<head,last,phase,caller,tls,ack,joined,mapped,attempted,certified>>
Stopped(i) ==
    /\ phase[i] = "drain" /\ i \notin tasks
    /\ ack' = ack \cup {i} /\ phase' = [phase EXCEPT ![i] = "exit"]
    /\ UNCHANGED <<head,last,caller,tasks,tls,joined,mapped,attempted,certified>>
TlsDone(i) ==
    /\ phase[i] = "exit" /\ i \in tls
    /\ tls' = tls \ {i}
    /\ UNCHANGED <<head,last,phase,caller,tasks,ack,joined,mapped,attempted,certified>>
Join(i) ==
    /\ phase[i] = "exit" /\ i \notin tls
    /\ joined' = joined \cup {i} /\ phase' = [phase EXCEPT ![i] = "joined"]
    /\ UNCHANGED <<head,last,caller,tasks,tls,ack,mapped,attempted,certified>>
Abandon(i) ==
    /\ phase[i] \in {"drain","exit"}
    /\ phase' = [phase EXCEPT ![i] = "blocked"]
    /\ UNCHANGED <<head,last,caller,tasks,tls,ack,joined,mapped,attempted,certified>>
Close(i, ok, gone, known) ==
    /\ phase[i] = "joined" /\ i \in ack /\ i \in joined
    /\ attempted' = attempted \cup {i}
    /\ certified' = IF (ok /\ gone /\ known) THEN certified \cup {i} ELSE certified
    /\ mapped' = IF gone THEN mapped \ {i} ELSE mapped
    /\ phase' = [phase EXCEPT ![i] = IF ok /\ known /\ gone THEN "released" ELSE "blocked"]
    /\ UNCHANGED <<head,last,caller,tasks,tls,ack,joined>>

LateGone(i) ==
    \* A timed-out dlclose or a previously outstanding linker reference can
    \* complete later. Losing the mapping never turns uncertainty into success.
    /\ i \in Blocked /\ i \in attempted /\ i \in mapped
    /\ mapped' = mapped \ {i}
    /\ UNCHANGED <<head,last,phase,caller,tasks,tls,ack,joined,attempted,certified>>

Advance(i) ==
    \/ Seal(i) \/ TaskEnd(i) \/ Stopped(i) \/ TlsDone(i) \/ Join(i)
    \/ Abandon(i)
    \/ \E ok,gone,known \in BOOLEAN: Close(i,ok,gone,known)
Next ==
    \/ Stage \/ Publish \/ Reject \/ Enter \/ Return
    \/ \E i \in Ids: Advance(i) \/ LateGone(i)
    \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Return) /\ WF_v(Reject)
        /\ (\A i \in Ids: WF_v(Advance(i)))

ReachableCode ==
    /\ head \in mapped /\ phase[head] = "live"
    /\ caller # 0 => caller \in mapped /\ phase[caller] \in {"live","retired"}
SafeClose ==
    /\ attempted \subseteq (ack \cap joined)
    /\ attempted \cap (tasks \cup tls \cup {caller,head}) = {}
    /\ \A i \in Ids: phase[i] = "released" => i \notin mapped /\ i \in attempted
NoRetry == [][ Blocked # {} => last' = last /\ Blocked \subseteq Blocked' ]_v
EvidenceRequired ==
    \A i \in Ids: (phase[i] = "released") <=> (i \in certified)
CandidateSettled == (phase[last] = "draft") ~> (phase[last] # "draft")
RetirementEnds == \A i \in Ids:
    (phase[i] = "retired") ~> (phase[i] \in {"released","blocked"})
=============================================================================
