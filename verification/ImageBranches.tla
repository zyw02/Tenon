--------------------------- MODULE ImageBranches ---------------------------
EXTENDS Naturals

\* One live image, one candidate and one admitted call. An image that owns
\* registrations must be replaced with a complete target. Callbacks and the
\* inverse of an effect are code leases even after traffic has switched.
VARIABLES head, held, local, candidate, reserved, dead, undone, fast, stale
v == <<head, held, local, candidate, reserved, dead, undone, fast, stale>>
Init ==
    /\ head = 1 /\ held = 0 /\ local = FALSE /\ candidate = "absent"
    /\ reserved = FALSE /\ dead = FALSE /\ undone = FALSE
    /\ fast = FALSE /\ stale = FALSE

Call ==
    /\ head = 1 /\ held = 0 /\ held' = 1
    /\ UNCHANGED <<head, local, candidate, reserved, dead, undone, fast, stale>>
Return ==
    /\ held = 1 /\ held' = 0
    /\ UNCHANGED <<head, local, candidate, reserved, dead, undone, fast, stale>>
Register ==
    /\ held = 1 /\ head = 1 /\ ~reserved
    /\ local' = TRUE /\ stale' = (head # 1)
    /\ UNCHANGED <<head, held, candidate, reserved, dead, undone, fast>>
Stage ==
    /\ head = 1 /\ candidate = "absent"
    /\ candidate' \in {"simple","scoped"}
    /\ reserved' = ~local
    /\ UNCHANGED <<head, held, local, dead, undone, fast, stale>>
Abort ==
    /\ head = 1 /\ candidate # "absent"
    /\ candidate' = "absent" /\ reserved' = FALSE
    /\ UNCHANGED <<head, held, local, dead, undone, fast, stale>>
Commit ==
    /\ head = 1 /\ candidate # "absent"
    /\ head' = 2 /\ fast' = (reserved /\ candidate = "simple")
    /\ reserved' = FALSE
    /\ UNCHANGED <<held, local, candidate, dead, undone, stale>>
Dispose ==
    /\ head = 2 /\ local /\ held = 0 /\ ~undone
    /\ undone' = TRUE
    /\ UNCHANGED <<head, held, local, candidate, reserved, dead, fast, stale>>
Unmap ==
    /\ head = 2 /\ held = 0 /\ (~local \/ undone)
    /\ dead' = TRUE
    /\ UNCHANGED <<head, held, local, candidate, reserved, undone, fast, stale>>

Next == Call \/ Return \/ Register \/ Stage \/ Abort \/ Commit \/ Dispose \/ Unmap \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Return) /\ WF_v(Dispose) /\ WF_v(Unmap)
Exclusive == ~(reserved /\ local)
Complete == fast => ~local /\ candidate = "simple"
NoStale == ~stale
Pinned == dead => held = 0 /\ (~local \/ undone)
NoEarlyUndo == undone => held = 0 /\ head = 2
Drained == (head = 2) ~> dead
=============================================================================
