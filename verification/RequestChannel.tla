------------------------- MODULE RequestChannel ----------------------------
EXTENDS Naturals, FiniteSets

\* One transport, two serial plugin destinations, three independent root calls.
\* A reply can overtake any other reply. A cancel can race with a reply.
Ids == 1..3
Target(i) == IF i = 3 THEN "B" ELSE "A"
Capacity == 2
Destination(i) == i
VARIABLES phase, wanted, signals, result, delivered
v == <<phase, wanted, signals, result, delivered>>
Active == {i \in Ids : phase[i] \in {"running", "stopping"}}
Charged == Active
Free == {i \in Ids : phase[i] = "waiting"}
Done == {i \in Ids : phase[i] = "done"}

Init ==
    /\ phase = [i \in Ids |-> "waiting"]
    /\ wanted = {} /\ signals = {}
    /\ result = [i \in Ids |-> 0]
    /\ delivered = {}

Start(i) ==
    /\ i \in Free /\ Cardinality(Charged) < Capacity
    /\ \A j \in Charged : Target(j) # Target(i)
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<wanted,signals,result,delivered>>

Cancel(i) ==
    /\ phase[i] \in {"waiting", "running"}
    /\ wanted' = wanted \cup {i}
    /\ IF phase[i] = "running"
          THEN /\ signals' = signals \cup {i}
               /\ phase' = [phase EXCEPT ![i] = "stopping"]
          ELSE /\ phase' = [phase EXCEPT ![i] = "done"]
               /\ UNCHANGED signals
    /\ UNCHANGED <<result,delivered>>

Reply(i) ==
    /\ i \in Active
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ IF i \notin wanted
          THEN /\ result' = [result EXCEPT ![Destination(i)] = i]
               /\ delivered' = delivered \cup {i}
          ELSE UNCHANGED <<result,delivered>>
    /\ UNCHANGED <<wanted,signals>>

\* A channel failure can stop the group. It cannot invent a successful reply.
Disconnect ==
    /\ Done # Ids
    /\ phase' = [i \in Ids |-> "done"]
    /\ UNCHANGED <<wanted,signals,result,delivered>>

Next == (\E i \in Ids : Start(i) \/ Cancel(i) \/ Reply(i)) \/ Disconnect
Spec == Init /\ [][Next]_v /\ \A i \in Ids : WF_v(Start(i)) /\ WF_v(Reply(i))
Bounded == Cardinality(Active) <= Capacity
Independent ==
    \A i,j \in Active : (Target(i) = Target(j)) => i = j
NoForeignCancel == signals \subseteq wanted
Correlated ==
    /\ \A i \in Ids : result[i] = (IF i \in delivered THEN i ELSE 0)
    /\ delivered \subseteq (Done \ wanted)
Progress == <>(Done = Ids)
=============================================================================
