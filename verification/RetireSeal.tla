---------------------------- MODULE RetireSeal ----------------------------
EXTENDS Naturals
\* One export, two independent ways to acquire it. Key 1 is vacant.
\* Key 2 is Ready on a previous activation. Both requests may have passed
\* the local gate long before the directory processes their writes.
Keys == 1..2
VARIABLES gate, sealed, up, pending, held, rows, late, observed, reading, stopped
v == <<gate, sealed, up, pending, held, rows, late, observed, reading, stopped>>
Owned == {k \in Keys: rows[k] \in {"active", "draining", "ready"}}
Init ==
    /\ gate = TRUE /\ sealed = FALSE /\ up = TRUE
    /\ pending = {} /\ held = {} /\ rows = <<"vacant", "incoming">>
    /\ late = FALSE /\ observed = FALSE /\ reading = {} /\ stopped = FALSE
Submit(k) ==
    /\ gate /\ k \notin pending /\ rows[k] \in {"vacant", "incoming"}
    /\ pending' = pending \cup {k}
    /\ UNCHANGED <<gate, sealed, up, held, rows, late, observed, reading, stopped>>
Deliver(k) ==
    LET allowed == IF k = 1 THEN ~sealed /\ rows[k] = "vacant"
                   ELSE ~sealed /\ rows[k] = "incoming"
    IN
    /\ up /\ k \in pending
    /\ pending' = pending \ {k}
    /\ rows' = IF allowed THEN [rows EXCEPT ![k] = "active"] ELSE rows
    /\ late' = (late \/ (allowed /\ sealed))
    /\ UNCHANGED <<gate, sealed, up, held, observed, reading, stopped>>
Retire ==
    /\ gate /\ gate' = FALSE
    /\ UNCHANGED <<sealed, up, pending, held, rows, late, observed, reading, stopped>>
Seal ==
    /\ ~gate /\ up /\ sealed' = TRUE
    /\ UNCHANGED <<gate, up, pending, held, rows, late, observed, reading, stopped>>
Restart ==
    /\ up' = ~up
    /\ UNCHANGED <<gate, sealed, pending, held, rows, late, observed, reading, stopped>>
\* Reserve a local slot even if this is a stale retry. A successful
\* authority read occupies that slot until the invocation actually exits.
Pin(k) ==
    /\ ~stopped /\ k \notin (reading \cup held)
    /\ reading' = reading \cup {k}
    /\ UNCHANGED <<gate, sealed, up, pending, held, rows, late, observed, stopped>>
Call(k) ==
    /\ up /\ k \in reading
    /\ reading' = reading \ {k}
    /\ held' = IF rows[k] = "active" THEN held \cup {k} ELSE held
    /\ UNCHANGED <<gate, sealed, up, pending, rows, late, observed, stopped>>
Finish(k) ==
    /\ k \in held /\ held' = held \ {k}
    /\ UNCHANGED <<gate, sealed, up, pending, rows, late, observed, reading, stopped>>
Close(k) ==
    /\ up /\ rows[k] = "active" /\ rows' = [rows EXCEPT ![k] = "closed"]
    /\ UNCHANGED <<gate, sealed, up, pending, held, late, observed, reading, stopped>>
Move(k) ==
    /\ up /\ k \in Owned
    /\ (rows[k] = "draining" => k \notin held)
    /\ rows' = [rows EXCEPT ![k] = CASE @ = "active" -> "draining"
                       [] @ = "draining" -> "ready" [] OTHER -> "moved"]
    /\ UNCHANGED <<gate, sealed, up, pending, held, late, observed, reading, stopped>>
\* No distributed atomic snapshot. A successful empty inventory after
\* the seal closes the local read gate. An earlier pin can still be alive.
ConfirmEmpty ==
    /\ up /\ ~gate /\ sealed /\ Owned = {} /\ stopped' = TRUE
    /\ UNCHANGED <<gate, sealed, up, pending, held, rows, late, observed, reading>>
Observe ==
    /\ stopped /\ reading = {} /\ held = {} /\ observed' = TRUE
    /\ UNCHANGED <<gate, sealed, up, pending, held, rows, late, reading, stopped>>
Next ==
    \/ Retire \/ Seal \/ Restart \/ ConfirmEmpty \/ Observe
    \/ \E k \in Keys: Submit(k) \/ Deliver(k) \/ Pin(k) \/ Call(k) \/ Finish(k) \/ Close(k) \/ Move(k)
Spec ==
    /\ Init /\ [][Next]_v /\ WF_v(Seal) /\ WF_v(ConfirmEmpty) /\ WF_v(Observe)
    /\ (\A k \in Keys: WF_v(Move(k)) /\ WF_v(Call(k)) /\ WF_v(Finish(k)))
NoLateOwnership == ~late
StableInventory == observed => (~gate /\ sealed /\ Owned = {} /\ reading = {} /\ held = {})
\* Liveness requires a recovered authority, continuing operator requests
\* and an application which eventually closes or transfers every key.
Completes == (<>[]up) => (~gate ~> observed)
==========================================================================
