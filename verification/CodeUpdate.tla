------------------------- MODULE CodeUpdate ----------------------------------
EXTENDS Naturals, FiniteSets

\* A tool and a hook read the same transitive dependency. A third service is
\* independent. An image denotes verified bytes, not the mutable source path.
CONSTANT MaxRevision
Codes == 1..3
Pair == {"tool", "hook"}
VARIABLES head, previous, rev, images, call, draft, base, prepared, undo
v == <<head, previous, rev, images, call, draft, base, prepared, undo>>

Init ==
    /\ head = [tool |-> 1, hook |-> 1, other |-> 1]
    /\ previous = 0 /\ rev = 0 /\ images = {1} /\ call = 0
    /\ draft = 0 /\ base = 0 /\ prepared = {} /\ undo = FALSE

Begin(code, rollback) ==
    /\ draft = 0 /\ rev < MaxRevision /\ code \in Codes \ {head.tool}
    /\ rollback => code = previous
    /\ draft' = code /\ base' = rev /\ undo' = rollback
    /\ images' = images \cup {code}
    /\ UNCHANGED <<head, previous, rev, call, prepared>>

Start(slot) ==
    /\ draft # 0 /\ slot \notin prepared
    /\ prepared' = prepared \cup {slot}
    /\ UNCHANGED <<head, previous, rev, images, call, draft, base, undo>>

Clear == draft' = 0 /\ base' = 0 /\ prepared' = {} /\ undo' = FALSE
Reject ==
    /\ draft # 0 /\ Clear
    /\ UNCHANGED <<head, previous, rev, images, call>>
Publish ==
    /\ draft # 0 /\ prepared = Pair /\ base = rev /\ rev < MaxRevision
    /\ head' = [head EXCEPT !.tool = draft, !.hook = draft]
    /\ previous' = IF undo THEN 0 ELSE head.tool
    /\ rev' = rev + 1 /\ Clear
    /\ UNCHANGED <<images, call>>

\* The registry may advance while a candidate is private.
OtherRevision ==
    /\ rev < MaxRevision /\ rev' = rev + 1
    /\ UNCHANGED <<head, previous, images, call, draft, base, prepared, undo>>

Admit ==
    /\ call = 0 /\ call' = head.tool
    /\ UNCHANGED <<head, previous, rev, images, draft, base, prepared, undo>>
Complete ==
    /\ call # 0 /\ call' = 0
    /\ UNCHANGED <<head, previous, rev, images, draft, base, prepared, undo>>
Pins == {head.tool, previous, call, draft} \ {0}
Collect(i) ==
    /\ i \in images /\ i \notin {head.tool, previous, call, draft}
    /\ images' = images \ {i}
    /\ UNCHANGED <<head, previous, rev, call, draft, base, prepared, undo>>

Finish == Publish \/ Reject
Next ==
    \/ \E code \in Codes, rollback \in BOOLEAN: Begin(code, rollback)
    \/ \E slot \in Pair: Start(slot)
    \/ OtherRevision \/ Finish \/ Admit \/ Complete
    \/ \E i \in Codes: Collect(i)
    \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Finish) /\ WF_v(Complete)
        /\ \A i \in Codes: WF_v(Collect(i))

WholeRelease == head.tool = head.hook /\ head.other = 1
ImagesHeld == Pins \subseteq images /\ images \subseteq Codes
RollbackSource == undo => previous # 0 /\ draft = previous
ApprovedOnly == [][head' # head => prepared = Pair /\ base = rev /\ rev' = rev + 1
               /\ head'.tool = draft /\ previous' = (IF undo THEN 0 ELSE head.tool)]_v
NoAdvanceOnFailure == [][draft # 0 /\ draft' = 0 /\ rev' = rev =>
                         UNCHANGED <<head, previous>>]_v
CallStays == [][call # 0 /\ call' # 0 => call' = call]_v
AttemptEnds == (draft # 0) ~> (draft = 0)
DiscardedImagesDrain == \A i \in Codes: (i \in images \ Pins) ~> (i \notin images \/ i \in Pins)
=============================================================================
