---------------------------- MODULE MeshLinks -----------------------------
EXTENDS Naturals, FiniteSets
CONSTANT Fault

\* Numbers stand for stable bytewise IDs. The pure caller (2) must be
\* able to call the mixed node (1), over a link initiated in reverse.
Nodes == 1..3
Callers == {1, 2}
Providers == {1, 3}
Directions == {d \in Nodes \X Nodes : d[1] # d[2]}
Pairs == {d \in Directions : d[1] < d[2]}
Reverse(d) == <<d[2],d[1]>>
Pair(d) == IF d[1] < d[2] THEN d ELSE Reverse(d)
Sides(p) == {p, Reverse(p)}

VARIABLES seen, link
vars == <<seen,link>>

Empty == [phase |-> "down", dialer |-> 0]
Init ==
    /\ seen = [d \in Directions |-> "missing"]
    /\ link = [p \in Pairs |-> Empty]

\* Each node independently receives its complete view and approves the
\* other node's current credential. One publish and withdrawal per side
\* suffice to exercise arrival order and withdrawal races in this model.
Approved(d) == seen[d] = "approved"
Both(p) == \A d \in Sides(p) : Approved(d)
CanDial(d) == Approved(d) /\ (d = Pair(d) \/ Fault = "double_dial")

Discover(d) ==
    /\ seen[d] = "missing"
    /\ seen' = [seen EXCEPT ![d] = "seen"]
    /\ UNCHANGED link

Approve(d) ==
    /\ seen[d] = "seen"
    /\ seen' = [seen EXCEPT ![d] = "approved"]
    /\ UNCHANGED link

Open(d) ==
    /\ CanDial(d)
    /\ (Fault = "unilateral_open" \/ Approved(Reverse(d)))
    /\ link[Pair(d)] = Empty
    /\ link' = [link EXCEPT ![Pair(d)] = [phase |-> "live", dialer |-> d[1]]]
    /\ UNCHANGED seen

OpenPair(p) == \E d \in Sides(p) : Open(d)

Withdraw(d) ==
    /\ seen[d] \in {"seen","approved"}
    /\ seen' = [seen EXCEPT ![d] = "revoked"]
    /\ link' = IF link[Pair(d)].phase = "live"
               THEN [link EXCEPT ![Pair(d)].phase = "retiring"]
               ELSE link

Close(p) ==
    /\ link[p].phase = "retiring"
    /\ link' = [link EXCEPT ![p] = Empty]
    /\ UNCHANGED seen

Next == (\E d \in Directions : Discover(d) \/ Approve(d) \/ Withdraw(d))
        \/ (\E p \in Pairs : OpenPair(p) \/ Close(p))

\* Transport eventually makes progress only for a pair whose admission
\* requirements remain satisfied. There is no fairness of the environment
\* delivering an inventory or provisioning a pin.
Spec == Init /\ [][Next]_vars
             /\ \A p \in Pairs : WF_vars(OpenPair(p)) /\ WF_vars(Close(p))

ProfileAllows(d) == d[1] \in Callers /\ d[2] \in Providers
Live(p) == link[p].phase = "live"

\* This represents new end-to-end dispatch, not already admitted work or
\* attempted sends. A physical socket may linger after its local gate dies.
AcceptCall(d) ==
    LET p == Pair(d) IN
    /\ (IF Fault = "stale_grant" THEN link[p] # Empty ELSE Live(p) /\ Both(p))
    /\ (IF Fault = "dial_grants" THEN link[p].dialer = d[1] ELSE ProfileAllows(d))

UniqueDial == \A p \in Pairs : Cardinality({d \in Sides(p) : CanDial(d)}) <= 1
StableDirection == \A p \in Pairs : link[p] # Empty => link[p].dialer = p[1]
MutualAdmission == \A p \in Pairs : Live(p) => Both(p)
NoStaleExecution == \A d \in Directions : AcceptCall(d) => Live(Pair(d)) /\ Both(Pair(d))
NoTransportPermission == \A d \in Directions : AcceptCall(d) => ProfileAllows(d)
ReverseServiceAllowed ==
    \A d \in Directions : Live(Pair(d)) /\ Both(Pair(d)) /\ ProfileAllows(d) => AcceptCall(d)

StableAvailability ==
    \A d \in Directions : ProfileAllows(d) /\ <>[]Both(Pair(d)) => <>[]AcceptCall(d)
WithdrawalFinishes == \A p \in Pairs : <>[](~Both(p)) => <>[](link[p] = Empty)
============================================================================
