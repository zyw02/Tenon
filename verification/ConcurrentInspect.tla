------------------------- MODULE ConcurrentInspect -------------------------
EXTENDS Naturals, FiniteSets
\* Two shared permits stand for the bounded probe window. One is already
\* occupied by a silent directed read. Another caller wants that same
\* peer. A healthy directed read and one probe from a concurrent list
\* contend for capacity. The list may predate admission or reconnection.
VARIABLES phase, permits, sampled, current, locator
v == <<phase, permits, sampled, current, locator>>
Requests == {"slow","same","healthy","list"}
Init ==
    /\ phase = [r \in Requests |-> IF r = "slow" THEN "wire" ELSE "queued"]
    /\ permits = {"slow"}
    /\ sampled \in {0,1} /\ current \in {1,2} /\ locator = 0

Start(r) ==
    /\ phase[r] = "queued" /\ Cardinality(permits) < 2
    /\ (r # "same" \/ phase["slow"] = "cancelled")
    /\ phase' = [phase EXCEPT ![r] = "wire"]
    /\ permits' = permits \cup {r}
    /\ UNCHANGED <<sampled,current,locator>>

\* If the first owner was cancelled, it could not publish a result. Its
\* waiter may take the lock and inspect. Only an overlapping completed
\* miss under the same grant may be joined without another probe.
Join ==
    /\ phase["same"] = "queued" /\ phase["slow"] = "timeout"
    /\ phase' = [phase EXCEPT !["same"] = "joined"]
    /\ UNCHANGED <<permits,sampled,current,locator>>

Publish(r) ==
    CASE r = "healthy" -> current
      [] r = "list" -> IF sampled = current THEN sampled ELSE locator
      [] OTHER -> locator
Finish(r) ==
    /\ phase[r] = "wire"
    /\ phase' = [phase EXCEPT ![r] = IF r \in {"slow","same"} THEN "timeout" ELSE "done"]
    /\ permits' = permits \ {r}
    /\ locator' = Publish(r)
    /\ UNCHANGED <<sampled,current>>
Cancel ==
    /\ phase["slow"] = "wire"
    /\ phase' = [phase EXCEPT !["slow"] = "cancelled"]
    /\ permits' = permits \ {"slow"}
    /\ UNCHANGED <<sampled,current,locator>>

Advance(r) == Start(r) \/ Finish(r)
Next == (\E r \in Requests: Advance(r)) \/ Join \/ Cancel
\* There is deliberately no progress assumption for the first probe.
\* The other inspections eventually run and return or time out.
Spec == Init /\ [][Next]_v /\ WF_v(Join)
             /\ WF_v(Advance("healthy")) /\ WF_v(Advance("same")) /\ WF_v(Advance("list"))
Bounded == Cardinality(permits) <= 2
Balanced == permits = {r \in Requests : phase[r] = "wire"}
Coalesced == (phase["same"] \in {"wire","timeout"} => phase["slow"] = "cancelled")
             /\ (phase["same"] = "joined" => phase["slow"] = "timeout")
CurrentOnly == locator \in {0,current}
Kept == phase["healthy"] = "done" => locator = current
Independent == <>(phase["healthy"] = "done" /\ phase["list"] = "done")
Resumes == (phase["slow"] # "wire") ~> (phase["same"] \in {"timeout","joined"})
=============================================================================
