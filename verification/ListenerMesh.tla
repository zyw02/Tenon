--------------------------- MODULE ListenerMesh ---------------------------
EXTENDS Naturals, FiniteSets
\* Two paths, one origin. The decision is made on a stable table. A send
\* is never replayed after a route disappears. A subsequent send uses the
\* remaining path, if any. No claim about global ordering while converging.
VARIABLES ingress, egress, up, exposed, consumed, sent, bad
v == <<ingress, egress, up, exposed, consumed, sent, bad>>
Routes == {1,2}
Allowed == ingress \cap egress \cap up
Selected == IF 1 \in Allowed THEN {1} ELSE Allowed
Init ==
    /\ ingress \in SUBSET Routes /\ egress \in SUBSET Routes
    /\ up = Routes /\ exposed = {} /\ consumed = FALSE /\ sent = {} /\ bad = FALSE
Reconcile ==
    /\ exposed # Selected
    /\ exposed' = Selected
    /\ UNCHANGED <<ingress,egress,up,consumed,sent,bad>>
Break ==
    /\ up = Routes /\ up' = {2}
    /\ UNCHANGED <<ingress,egress,exposed,consumed,sent,bad>>
Dispatch ==
    /\ exposed = Selected /\ exposed # {} /\ ~consumed
    /\ sent' = sent \cup exposed /\ consumed' = TRUE
    /\ bad' = (bad \/ ~(exposed \subseteq (ingress \cap egress \cap up)) \/ consumed)
    /\ UNCHANGED <<ingress,egress,up,exposed>>
Next == Reconcile \/ Break \/ Dispatch \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Reconcile) /\ WF_v(Break) /\ WF_v(Dispatch)
Authorized == ~bad
Unique == Cardinality(sent) <= 1
Restored == <>[](exposed = Selected /\ up = {2})
Liveness == (2 \in ingress /\ 2 \in egress) => <>consumed
=============================================================================
