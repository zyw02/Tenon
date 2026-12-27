--------------------------- MODULE CallOutcome -------------------------------
EXTENDS Naturals, FiniteSets
\* Two concurrent invocations of the same client. One is a read, one a
\* possible write. Only host-owned typed errors count as evidence.
Ids == {1, 2}
Write == 2
VARIABLES stage, writes, original, returned
v == <<stage, writes, original, returned>>
Init ==
    /\ stage = [i \in Ids |-> "new"] /\ writes = 0
    /\ original = [i \in Ids |-> "none"] /\ returned = original
Submit(i) ==
    /\ stage[i] = "new" /\ stage' = [stage EXCEPT ![i] = "sent"]
    /\ UNCHANGED <<writes, original, returned>>
Enter(i) ==
    /\ stage[i] = "sent" /\ stage' = [stage EXCEPT ![i] = "started"]
    /\ writes' = IF i = Write THEN writes + 1 ELSE writes
    /\ UNCHANGED <<original, returned>>
Finish(i, cause, tag) ==
    /\ stage' = [stage EXCEPT ![i] = "done"]
    /\ original' = [original EXCEPT ![i] = cause]
    /\ returned' = [returned EXCEPT ![i] = tag]
    /\ UNCHANGED writes
Decide(i) ==
    \/ /\ stage[i] = "new" /\ Finish(i, "unsent", "cancelled")
    \/ /\ stage[i] = "sent" /\ Finish(i, "denied", "denied")
    \/ /\ stage[i] \in {"sent", "started"}
       /\ Finish(i, "lost", IF i = Write THEN "unknown" ELSE "cancelled")
    \/ /\ stage[i] = "started"
       /\ \/ Finish(i, "message", "other")
          \/ Finish(i, "ok", "ok")
          \/ Finish(i, "typed", "unknown")
Next == \E i \in Ids : Submit(i) \/ Enter(i) \/ Decide(i)
Spec == Init /\ [][Next]_v /\ (\A i \in Ids : WF_v(Decide(i)))
NoReplay == writes <= 1
Sound == original[Write] = "lost" => returned[Write] = "unknown"
NotRejectedAfterWrite == writes > 0 => returned[Write] \notin {"cancelled", "denied"}
Independent == \A i \in Ids :
    CASE original[i] = "lost" -> returned[i] = (IF i = Write THEN "unknown" ELSE "cancelled")
      [] original[i] = "message" -> returned[i] = "other"
      [] original[i] = "typed" -> returned[i] = "unknown"
      [] original[i] = "unsent" -> returned[i] = "cancelled"
      [] OTHER -> returned[i] = original[i]
Terminates == <>(\A i \in Ids : stage[i] = "done")
=============================================================================
