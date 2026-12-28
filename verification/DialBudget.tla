------------------------------- MODULE DialBudget ---------------------------
EXTENDS Naturals, FiniteSets
\* Model permits for outbound handshakes. An established connection
\* retains its independent session resources and releases its dial permit.
\* A revoked queued dial can remain pending until its watcher is polled.
CONSTANT Limit
Required == {"anchor", "replica"}
Peers == Required \cup {"retire"}
VARIABLES pending, dialing, live, revoked
State == <<pending, dialing, live, revoked>>
Init == /\ pending = Peers
        /\ dialing = {} /\ live = {} /\ revoked = {}
Start(peer) ==
    /\ peer \in pending
    /\ peer \notin revoked
    /\ Cardinality(dialing) < Limit
    /\ pending' = pending \ {peer}
    /\ dialing' = dialing \cup {peer}
    /\ UNCHANGED <<live, revoked>>
Finish(peer) ==
    /\ peer \in dialing
    /\ dialing' = dialing \ {peer}
    /\ live' = live \cup {peer}
    /\ UNCHANGED <<pending, revoked>>
Withdraw ==
    /\ "retire" \notin revoked
    /\ revoked' = {"retire"}
    /\ dialing' = dialing \ {"retire"}
    /\ live' = live \ {"retire"}
    /\ UNCHANGED pending
Next == Withdraw \/ (\E p \in Peers: Start(p) \/ Finish(p)) \/ UNCHANGED State
Spec == Init /\ [][Next]_State
             /\ (\A p \in Peers: WF_State(Start(p)) /\ WF_State(Finish(p)))
Bounded == Cardinality(dialing) <= Limit
NoWithdrawnDial == (dialing \cup live) \cap revoked = {}
Independent == <>[](Required \subseteq live)
=============================================================================
