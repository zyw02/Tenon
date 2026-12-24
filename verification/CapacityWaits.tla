------------------------- MODULE CapacityWaits ---------------------------
EXTENDS Naturals, FiniteSets

\* One adaptive channel, a fixed pair and a serial channel. Two tickets can
\* originate at a single occupied permit (1 and 2); a join can be nested
\* under multiple parents (ticket 8). They can be released independently.
VARIABLES pending, width
v == <<pending,width>>
Providers == 1..3
Bounds == <<width,2,1>>
Checked == Bounds
Ticket == 1..8
Owners == <<{1}, {1}, {2}, {3}, {4}, {5}, {5}, {1,3}>>
Plugin == <<1,1,2,2,3>>
Dest == <<2,2,2,1,1,1,2,3>>

Blocked(t, set, p) ==
    UNION { {k \in Owners[i]: Plugin[k] = p} :
              i \in {j \in t : Dest[j] \in set} }
Full(t, set, p) == Cardinality(Blocked(t, set, p)) >= Bounds[p]
Peel(t, set) == {p \in set: Cardinality(Blocked(t, set, p)) >= Checked[p]}
\* Each strict reduction removes at least one of the three providers.
Core(t) == Peel(t, Peel(t, Peel(t, Providers)))
Closed(t) == \E s \in (SUBSET Providers) \ {{}}:
                  \A p \in s: Full(t, s, p)
Reject(i) == Core(pending \cup {i}) # {}

Init == pending = {} /\ width = 1
Start(i) == /\ i \notin pending
            /\ ~Reject(i)
            /\ pending' = pending \cup {i}
            /\ UNCHANGED width
\* A grant, cancellation, or deadline ends the wait. The owner of a
\* granted but not yet polled reservation is not a pending waiter.
End(i) == /\ i \in pending
          /\ pending' = pending \ {i}
          /\ UNCHANGED width
\* Growth reuses all issued tickets. Shrink never removes the last
\* independent credit of a caller already waiting for another service.
Resize == /\ width' \in 1..2
          /\ (width' >= width \/ Cardinality(Blocked(pending, Providers, 1)) < width')
          /\ UNCHANGED pending
Next == Resize \/ (\E i \in Ticket: Start(i) \/ End(i))
Spec == Init /\ [][Next]_v /\ (\A i \in Ticket: WF_v(End(i)))
NoClosedSet == ~Closed(pending)
NoFalseRejection == \A i \in Ticket \ pending: Reject(i) => Closed(pending \cup {i})
Released == \A i \in Ticket: (i \in pending) ~> (i \notin pending)
=========================================================================
