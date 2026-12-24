--------------------------- MODULE GrantDrain ---------------------------
EXTENDS Naturals
\* One pinned unrelated operation, one peer grant and its required consumer.
\* A health report can race closure or arrive between revocation and removal.
VARIABLES phase, live, dependent, sibling, held, pinned, seen
v == <<phase, live, dependent, sibling, held, pinned, seen>>
Init ==
  /\ phase = "linked" /\ live = TRUE /\ dependent = TRUE /\ sibling = TRUE
  /\ held = FALSE /\ pinned = TRUE /\ seen = FALSE
Disconnect ==
  /\ phase = "linked"
  /\ phase' = "closing" /\ held' = TRUE
  /\ live' = FALSE /\ dependent' = FALSE
  /\ UNCHANGED <<sibling, pinned, seen>>
Healthy ==
  /\ ~seen /\ seen' = TRUE
  /\ live' = (phase # "removed" /\ ~held)
  /\ dependent' = live'
  /\ UNCHANGED <<phase, sibling, pinned, held>>
FinishCall ==
  /\ pinned /\ pinned' = FALSE
  /\ UNCHANGED <<phase, live, dependent, sibling, held, seen>>
Remove ==
  /\ phase = "closing" /\ ~pinned
  /\ phase' = "removed" /\ held' = FALSE
  /\ UNCHANGED <<live, dependent, sibling, pinned, seen>>
Regrant ==
  /\ phase = "removed" /\ ~held
  /\ phase' = "new" /\ live' = TRUE /\ dependent' = TRUE
  /\ UNCHANGED <<held, sibling, pinned, seen>>
Next == Disconnect \/ Healthy \/ FinishCall \/ Remove \/ Regrant \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Disconnect) /\ WF_v(FinishCall) /\ WF_v(Remove) /\ WF_v(Regrant)
NoRevival == phase \in {"closing","removed"} => (~live /\ ~dependent)
Isolated == sibling
PinnedCall == phase \in {"removed","new"} => ~pinned
NewGrant == <>[](phase = "new" /\ live /\ dependent)
=============================================================================
