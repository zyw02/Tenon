------------------------- MODULE AffinityHandoff -------------------------
EXTENDS Naturals, Sequences
\* A fixed authenticated deployment and key. Two independently cancellable
\* calls can be suspended after a linearized read. Names are immaterial:
\* 1 and 2 are different activations, even if they run on the same pod.
\* Retry and lost receipts are arbitrary gaps between durable steps.
Nodes == 1..2
Slots == 1..2
MaxGen == 3
VARIABLES owners, gen, phase, work, saved, online, up, sealed, invalid
v == <<owners, gen, phase, work, saved, online, up, sealed, invalid>>
owner == owners[Len(owners)]
Init ==
    /\ owners = <<1>> /\ gen = 1 /\ phase = "active"
    /\ work = [i \in Slots |-> "idle"] /\ saved = [i \in Slots |-> 0]
    /\ online = Nodes /\ up = TRUE /\ sealed = {} /\ invalid = FALSE

\* A pin is already present at this successful read. The gateway may
\* receive a delayed lookup reply, queue the method, or lose the waiter.
Read(i) ==
    /\ work[i] = "idle" /\ up /\ owner \in online /\ phase = "active"
    /\ work' = [work EXCEPT ![i] = "read"] /\ saved' = [saved EXCEPT ![i] = gen]
    /\ UNCHANGED <<owners, gen, phase, online, up, sealed, invalid>>
Poll(i) ==
    /\ work[i] = "read" /\ owner \in online
    /\ work' = [work EXCEPT ![i] = "poll"]
    /\ UNCHANGED <<owners, gen, phase, saved, online, up, sealed, invalid>>
Cancel(i) ==
    /\ work[i] = "poll" /\ work' = [work EXCEPT ![i] = "detached"]
    /\ UNCHANGED <<owners, gen, phase, saved, online, up, sealed, invalid>>
Finish(i) ==
    /\ work[i] # "idle"
    /\ work' = [work EXCEPT ![i] = "idle"] /\ saved' = [saved EXCEPT ![i] = 0]
    /\ UNCHANGED <<owners, gen, phase, online, up, sealed, invalid>>

Freeze ==
    /\ up /\ owner \in online /\ phase = "active" /\ gen < MaxGen
    /\ phase' = "draining"
    /\ UNCHANGED <<owners, gen, work, saved, online, up, sealed, invalid>>
\* The old gateway alone can confirm this. An unavailable owner is never
\* inferred idle. Waiting again after interruption is safe.
Quiesce ==
    /\ phase = "draining" /\ up /\ owner \in online
    /\ \A i \in Slots: work[i] = "idle"
    /\ phase' = "ready" /\ invalid' = (invalid \/ owner \notin online)
    /\ UNCHANGED <<owners, gen, work, saved, online, up, sealed>>
\* Requests may be delayed from previous generations. Competing targets
\* must compare the same durable Ready record and the destination seal.
Activate(from, expected, to) ==
    /\ up /\ phase = "ready" /\ to \in online \ sealed
    /\ from = owner /\ expected = gen
    /\ gen' = gen + 1 /\ owners' = Append(owners, to) /\ phase' = "active"
    /\ invalid' = (invalid \/ from # owner \/ expected # gen \/ to \in sealed \/ phase # "ready")
    /\ UNCHANGED <<work, saved, online, up, sealed>>
Progress == \E to \in Nodes: Activate(owner, gen, to)
Close ==
    /\ up /\ phase = "active" /\ phase' = "closed"
    /\ invalid' = (invalid \/ phase # "active")
    /\ UNCHANGED <<owners, gen, work, saved, online, up, sealed>>
Environment ==
    /\ up' \in BOOLEAN /\ online' \in SUBSET online
    /\ sealed' \in SUBSET Nodes /\ sealed \subseteq sealed'
    /\ UNCHANGED <<owners, gen, phase, work, saved, invalid>>
Next ==
    \/ Environment \/ Freeze \/ Quiesce \/ Close
    \/ \E i \in Slots: Read(i) \/ Poll(i) \/ Cancel(i) \/ Finish(i)
    \/ \E from, to \in Nodes, g \in 1..MaxGen: Activate(from, g, to)
Spec ==
    /\ Init /\ [][Next]_v
    /\ (\A i \in Slots: WF_v(Finish(i)))
    /\ WF_v(Quiesce) /\ WF_v(Progress)
Exact == ~invalid
Generation == gen = Len(owners) /\ gen \in 1..MaxGen
Quiescent == phase = "ready" => (\A i \in Slots: saved[i] = 0)
NoOverlap == \A i \in Slots: saved[i] = 0 \/ saved[i] = gen
\* No fairness assumption forces a failed owner to return or the operator
\* to choose a specific target. Conditional progress assumes ongoing retries
\* and eventual completion of every previously admitted image poll.
DrainProgress == phase = "draining" ~> (phase # "draining" \/ ~up \/ owner \notin online)
ActivationProgress == phase = "ready" ~> (phase # "ready" \/ ~up \/ online \ sealed = {})
=========================================================================
