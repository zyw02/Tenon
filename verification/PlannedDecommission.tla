------------------------- MODULE PlannedDecommission -------------------------
EXTENDS Naturals
\* One managed export. A planned change can remove it directly or by
\* replacing a dependency. Fault recovery bypasses this operator constraint.
\* The directory seal forbids new ownership. Local closure after an empty
\* authoritative receipt forbids new pins but preserves earlier pins.
VARIABLES activation, revision, sealed, owned, pins, closed, snapshot, kind, safe
v == <<activation, revision, sealed, owned, pins, closed, snapshot, kind, safe>>
Modes == {"direct", "dependency"}
Init ==
    /\ activation = 1 /\ revision = 1 /\ kind = "live" /\ safe = TRUE
    /\ sealed = FALSE /\ owned = 1 /\ pins = 1 /\ closed = FALSE
    /\ snapshot = [id |-> 0, rev |-> 0, retain |-> TRUE]
Seal ==
    /\ sealed' = TRUE
    /\ UNCHANGED <<activation, revision, owned, pins, closed, snapshot, kind, safe>>
HandOff ==
    /\ sealed /\ owned' = 0
    /\ UNCHANGED <<activation, revision, sealed, pins, closed, snapshot, kind, safe>>
Pin ==
    /\ ~closed /\ pins' = 1
    /\ UNCHANGED <<activation, revision, sealed, owned, closed, snapshot, kind, safe>>
Finish ==
    /\ pins' = 0
    /\ UNCHANGED <<activation, revision, sealed, owned, closed, snapshot, kind, safe>>
ConfirmEmpty ==
    /\ sealed /\ owned = 0 /\ closed' = TRUE
    /\ UNCHANGED <<activation, revision, sealed, owned, pins, snapshot, kind, safe>>
Observe ==
    /\ snapshot' = [id |-> activation, rev |-> revision,
                     retain |-> ~(closed /\ owned = 0 /\ pins = 0)]
    /\ UNCHANGED <<activation, revision, sealed, owned, pins, closed, kind, safe>>
OtherPlan ==
    /\ revision < 4 /\ revision' = revision + 1
    /\ UNCHANGED <<activation, sealed, owned, pins, closed, snapshot, kind, safe>>
FaultReplace ==
    /\ activation < 2 /\ revision < 4
    /\ activation' = activation + 1 /\ revision' = revision + 1
    /\ sealed' = FALSE /\ owned' = 1 /\ pins' = 1 /\ closed' = FALSE
    /\ UNCHANGED <<snapshot, kind, safe>>
Decommission(mode) ==
    /\ snapshot.id = activation /\ snapshot.rev = revision
    /\ ~snapshot.retain
    /\ kind' = mode
    /\ safe' = (snapshot.id = activation /\ snapshot.rev = revision
                /\ sealed /\ closed /\ owned = 0 /\ pins = 0)
    /\ UNCHANGED <<activation, revision, sealed, owned, pins, closed, snapshot>>
Next ==
    /\ kind = "live"
    /\ (Seal \/ HandOff \/ Pin \/ Finish \/ ConfirmEmpty \/ Observe \/ OtherPlan
        \/ FaultReplace \/ \E mode \in Modes: Decommission(mode))
Spec == Init /\ [][Next]_v
ExactDecommission == kind \in Modes => safe
=============================================================================
