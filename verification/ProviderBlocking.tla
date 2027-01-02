------------------------- MODULE ProviderBlocking -------------------------
EXTENDS Naturals, FiniteSets, Sequences

\* Two blocking workers, one async slot, a shared queue, and one
\* blocking slot per (provider scope, component). Jobs 1 and 2 belong
\* to overlapping revisions of the same provider. Jobs 2 and 4 use
\* the same inherited caller flow but are owned by different providers.
Jobs == 1..5
Blocking == 1..4
Scopes == [i \in Jobs |-> IF i = 4 THEN "peer" ELSE "provider"]
Revision == <<1, 2, 2, 1, 2>>
CallerFlow == <<1, 2, 3, 2, 2>>
Owner(i) == <<Scopes[i], "component">>
CapKey(i) == Owner(i)

VARIABLES phase, queue, held, cancelled, allCapped, quota
v == <<phase, queue, held, cancelled, allCapped, quota>>
Waiting == {queue[j] : j \in 1..Len(queue)}
Active == {i \in Jobs : phase[i] \in {"ready", "running", "dropping"}}
Heads == {queue[j] : j \in {k \in 1..Len(queue) :
    \A l \in 1..(k-1) : CallerFlow[queue[l]] # CallerFlow[queue[k]]}}
ClassFree(i) == IF i \in Blocking THEN Cardinality(held \cap Blocking) < 2
                ELSE held \ Blocking = {}
ProviderFree(i) == i \notin Blocking \/
    {j \in held \cap Blocking : CapKey(j) = CapKey(i)} = {}
CanTake(i) == ClassFree(i) /\ ProviderFree(i)
Remove(i) == SelectSeq(queue, LAMBDA j : j # i)

Init == /\ phase = [i \in Jobs |-> "new"] /\ queue = <<>> /\ held = {}
        /\ cancelled = {} /\ allCapped = FALSE /\ quota = FALSE

\* Submission and promotion abstract each check/grant under the pool lock.
\* A waiting flow keeps its own head. Promotion may skip a capped flow.
Grant(i) == /\ phase' = [phase EXCEPT ![i] = "ready"]
            /\ held' = held \cup {i} /\ UNCHANGED <<cancelled, quota>>
Direct(i) ==
    /\ phase[i] = "new" /\ quota /\ CanTake(i)
    /\ \A j \in Heads : CallerFlow[j] # CallerFlow[i] /\ ~CanTake(j)
    /\ Grant(i)
    /\ UNCHANGED <<queue, allCapped>>
Enqueue(i) ==
    /\ phase[i] = "new" /\ Len(queue) < 4
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ queue' = Append(queue, i)
    /\ allCapped' = (allCapped /\ ~ProviderFree(i))
    /\ UNCHANGED <<held, cancelled, quota>>
Promote(i) ==
    /\ i \in Heads /\ quota /\ ~allCapped
    /\ ClassFree(i) /\ ProviderFree(i)
    /\ Grant(i)
    /\ queue' = Remove(i) /\ allCapped' = FALSE
Cache ==
    /\ ~allCapped /\ quota /\ Heads # {} /\ Waiting \subseteq Blocking
    /\ Cardinality(held \cap Blocking) < 2
    /\ \A i \in Heads : ~ProviderFree(i)
    /\ allCapped' = TRUE /\ UNCHANGED <<phase, queue, held, cancelled, quota>>
Withdraw(i) ==
    /\ i \in Waiting
    /\ phase' = [phase EXCEPT ![i] = "done"] /\ queue' = Remove(i)
    /\ allCapped' = FALSE /\ UNCHANGED <<held, cancelled, quota>>
CancelActive(i) ==
    /\ i \in Active /\ i \notin cancelled
    /\ cancelled' = cancelled \cup {i} /\ held' = held
    /\ UNCHANGED <<phase, queue, allCapped, quota>>
Start(i) ==
    /\ phase[i] = "ready" /\ i \notin cancelled
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<queue, held, cancelled, allCapped, quota>>
Drop(i) ==
    /\ phase[i] = "running" \/ (phase[i] = "ready" /\ i \in cancelled)
    /\ phase' = [phase EXCEPT ![i] = "dropping"]
    /\ UNCHANGED <<queue, held, cancelled, allCapped, quota>>
Exit(i) ==
    /\ phase[i] = "dropping"
    /\ phase' = [phase EXCEPT ![i] = "done"] /\ held' = held \ {i}
    /\ allCapped' = IF i \in Blocking THEN FALSE ELSE allCapped
    /\ UNCHANGED <<queue, cancelled, quota>>
OpenQuota == ~quota /\ quota' = TRUE /\ UNCHANGED <<phase, queue, held, cancelled, allCapped>>

Progress(i) == Promote(i) \/ Start(i) \/ Drop(i) \/ Exit(i)
Next == OpenQuota \/ Cache
    \/ (\E i \in Jobs : Direct(i) \/ Enqueue(i) \/ Withdraw(i) \/ CancelActive(i) \/ Progress(i))
    \/ ((\A i \in Jobs : phase[i] = "done") /\ UNCHANGED v)
\* Quota becomes available and stays available. Runnable jobs, disposal,
\* and continuously eligible promotions eventually advance.
Spec == Init /\ [][Next]_v /\ WF_v(OpenQuota) /\ (\A i \in Jobs : WF_v(Progress(i)))

Ownership == held = Active
WorkerBound == Cardinality(held \cap Blocking) <= 2 /\ Cardinality(held \ Blocking) <= 1
ProviderBound == \A i \in Blocking : Cardinality(
    {j \in held \cap Blocking : Owner(j) = Owner(i)}) <= 1
QueueBound == Len(queue) = Cardinality(Waiting) /\ Len(queue) <= 4 /\
              Waiting = {i \in Jobs : phase[i] = "queued"}
CacheSound == allCapped => \A i \in Heads : ~ProviderFree(i)
NoLateStart == [][\A i \in cancelled : phase[i] = "ready" => phase'[i] # "running"]_v
Drains == \A i \in Jobs : i \in Waiting \cup Active ~> phase[i] = "done"
=============================================================================
