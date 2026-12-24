--------------------------- MODULE NativeAdmission ---------------------------
EXTENDS Naturals, FiniteSets

\* Two independent callers reach A. A third reaches B. Each provider owns one
\* slot. A closed link is not evidence that a native execution has stopped.
Ids == 1..3
Provider(i) == IF i = 3 THEN "B" ELSE "A"
VARIABLES phase, held, online
v == <<phase, held, online>>
Done == {i \in Ids : phase[i] = "done"}
Init ==
    /\ phase = [i \in Ids |-> "queued"]
    /\ held = {} /\ online = TRUE

Grant(i) ==
    /\ online /\ phase[i] = "queued"
    /\ \A j \in held : Provider(j) # Provider(i)
    /\ held' = held \cup {i}
    /\ phase' = [phase EXCEPT ![i] = "granted"]
    /\ UNCHANGED online

Start(i) ==
    /\ online /\ phase[i] = "granted"
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<held,online>>

Cancel(i) ==
    /\ online /\ phase[i] \in {"queued","granted","running"}
    /\ phase' = [phase EXCEPT ![i] =
       CASE @ = "queued" -> "done"
         [] @ = "granted" -> "returning"
         [] OTHER -> "stopping"]
    /\ held' = held
    /\ UNCHANGED online

Finish(i) ==
    /\ online /\ phase[i] \in {"running","stopping"}
    /\ phase' = [phase EXCEPT ![i] = "returning"]
    /\ UNCHANGED <<held,online>>

Release(i) ==
    /\ online /\ phase[i] = "returning"
    /\ held' = held \ {i}
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED online

Disconnect ==
    /\ online /\ online' = FALSE
    /\ UNCHANGED <<phase,held>>

WorkerExited ==
    /\ ~online /\ Done # Ids
    /\ phase' = [i \in Ids |-> "done"]
    /\ held' = {} /\ UNCHANGED online

Next == Disconnect \/ WorkerExited
    \/ (\E i \in Ids : Grant(i) \/ Start(i) \/ Cancel(i) \/ Finish(i) \/ Release(i))
Spec == Init /\ [][Next]_v /\ WF_v(WorkerExited)
        /\ \A i \in Ids : WF_v(Grant(i)) /\ WF_v(Start(i)) /\ WF_v(Finish(i)) /\ WF_v(Release(i))
ChargedUntilReturn == held = {i \in Ids : phase[i] \notin {"queued","done"}}
OneSlotPerProvider == \A i,j \in held : Provider(i) = Provider(j) => i = j
Progress == <>(Done = Ids)
=============================================================================
