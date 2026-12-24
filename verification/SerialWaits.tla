-------------------------- MODULE SerialWaits ---------------------------
EXTENDS Naturals, FiniteSets
\* Each entry holds exclusive permits for its upstream caller set. Tickets
\* 1 and 2 intentionally have the same edge and can be cancelled independently.
Ticket == 1..7
Nodes == 1..3
From == << {1}, {1}, {2}, {2}, {3}, {1,2}, {3} >>
To == << 2, 2, 1, 3, 1, 3, 2 >>
VARIABLE pending
v == <<pending>>
Edges(t) == UNION {{<<a,To[i]>>: a \in From[i]}: i \in t}
\* At most three distinct vertices. A simple path to another node uses
\* one or two edges. Same-entry attempts already take the nonwaiting path.
Blocked(i) == \E a \in From[i]:
                \/ <<To[i],a>> \in Edges(pending)
                \/ \E b \in Nodes: /\ <<To[i],b>> \in Edges(pending)
                                  /\ <<b,a>> \in Edges(pending)
Start(i) == /\ i \notin pending
            /\ ~Blocked(i)
            /\ pending' = pending \cup {i}
End(i) == /\ i \in pending
          /\ pending' = pending \ {i}
Init == pending = {}
Next == \E i \in Ticket: Start(i) \/ End(i)
Spec == Init /\ [][Next]_v /\ (\A i \in Ticket: WF_v(End(i)))
\* An acyclic finite graph has a sink in every nonempty induced subgraph.
Acyclic == \A subset \in (SUBSET Nodes) \ {{}}:
             \E a \in subset: \A b \in subset: <<a,b>> \notin Edges(pending)
Released == \A i \in Ticket: (i \in pending) ~> (i \notin pending)
=========================================================================
