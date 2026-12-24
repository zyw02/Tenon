------------------------- MODULE ManagedAssembly -----------------------------
EXTENDS Naturals, FiniteSets

\* One managed root with a preferred provider 1 and a standby 2. Its consumer
\* inherits, isolates, or overrides that address. Availability observations may
\* arrive out of order during evaluation. Epochs stand for non-reusable identities.
CONSTANT MaxChanges
VARIABLES request, available, mode, parent, candidate, child, call

v == <<request, available, mode, parent, candidate, child, call>>
Providers == {1, 2}
Modes == {"inherit", "isolate", "local"}
Select(a) == IF 1 \in a THEN 1 ELSE IF 2 \in a THEN 2 ELSE 0
Resolve(p, m) == IF m = "local" THEN 3 ELSE IF m = "isolate" THEN 0 ELSE p
Empty == [epoch |-> 0, key |-> 0, dependency |-> 0]
Root == [epoch |-> request, key |-> Select(available), dependency |-> 0]
Wanted == [epoch |-> parent.epoch, key |-> Resolve(parent.key,mode),
           dependency |-> parent.key]
Current == parent.epoch = request /\ child.epoch = parent.epoch
Ready == Current /\ child.key # 0 /\ child.dependency # 0

Init ==
    /\ request = 1 /\ available \in SUBSET Providers /\ mode \in Modes
    /\ parent = Empty /\ candidate = Empty /\ child = Empty /\ call = Empty

Observe(id, health, m) ==
    /\ id \in 1..MaxChanges
    /\ IF id > request
       THEN /\ request' = id /\ available' = health /\ mode' = m
       ELSE UNCHANGED <<request, available, mode>>
    /\ UNCHANGED <<parent, candidate, child, call>>

PublishRoot ==
    /\ parent.epoch # request /\ parent' = Root
    /\ UNCHANGED <<request, available, mode, candidate, child, call>>

Prepare ==
    /\ parent.epoch = request /\ child.epoch # request /\ candidate = Empty
    /\ candidate' = Wanted
    /\ UNCHANGED <<request, available, mode, parent, child, call>>

Finish ==
    /\ candidate # Empty
    /\ child' = IF candidate.epoch = parent.epoch /\ parent.epoch = request
                  THEN candidate ELSE child
    /\ candidate' = Empty
    /\ UNCHANGED <<request, available, mode, parent, call>>

Admit ==
    /\ call = Empty /\ Ready
    /\ call' = child
    /\ UNCHANGED <<request, available, mode, parent, candidate, child>>

Complete ==
    /\ call # Empty /\ call' = Empty
    /\ UNCHANGED <<request, available, mode, parent, candidate, child>>

Next ==
    \/ \E id \in 1..MaxChanges, a \in SUBSET Providers, m \in Modes : Observe(id,a,m)
    \/ PublishRoot \/ Prepare \/ Finish \/ Admit \/ Complete

\* The host polls enabled work and a prepared factory eventually returns.
Spec == Init /\ [][Next]_v
        /\ WF_v(PublishRoot) /\ WF_v(Prepare) /\ WF_v(Finish) /\ WF_v(Complete)

Record == [epoch : 0..MaxChanges, key : 0..3, dependency : 0..2]
TypeOK ==
    /\ request \in 1..MaxChanges /\ available \in SUBSET Providers /\ mode \in Modes
    /\ parent \in Record /\ child \in Record /\ call \in Record /\ candidate \in Record
    /\ child.epoch <= parent.epoch /\ parent.epoch <= request

NoWrongProvider ==
    /\ (parent.epoch = request => parent = Root)
    /\ (Current => child = Wanted)
    /\ (Current /\ mode = "isolate" => child.key = 0)
    /\ (Ready => child.dependency = Select(available) /\ child.dependency \in available)
    /\ (Ready /\ mode = "local" => child.key = 3 /\ child.dependency # 3)

NoStaleCommit ==
    [][child' # child => candidate.epoch = request /\ child' = Wanted]_v

CallConsistency ==
    [][ /\ (call = Empty /\ call' # Empty => Ready /\ call' = child)
        /\ (call # Empty /\ call' # Empty => call' = call) ]_v

MonotonicReports == [][request' >= request]_v
Convergence == <>[](Current /\ child = Wanted /\ candidate = Empty)
Recovery == (<>[](mode # "isolate" /\ available # {})) => <>[]Ready
=============================================================================
