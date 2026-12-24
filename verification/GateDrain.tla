---------------------------- MODULE GateDrain ----------------------------
EXTENDS Naturals
\* One generation, at most two admitted calls, one watched provider.
\* Lookup linearizes at a negative flag read or at the locked set check.
\* Publishing and then writing the set hold the same lock as admission,
\* retirement and return. A positive flag read may only take the slow path.
VARIABLES calls, closed, slow, revoking, withdrawn, late, waiter
v == <<calls, closed, slow, revoking, withdrawn, late, waiter>>
Init == /\ calls = 0 /\ closed = FALSE /\ slow = FALSE /\ revoking = FALSE
        /\ withdrawn = FALSE /\ late = FALSE /\ waiter = "initial"
Admit ==
    /\ ~revoking /\ ~closed /\ ~withdrawn /\ calls < 2
    /\ calls' = calls + 1
    /\ UNCHANGED <<closed, slow, revoking, withdrawn, late, waiter>>
Publish ==
    /\ ~revoking /\ ~withdrawn
    /\ slow' = TRUE /\ revoking' = TRUE
    /\ UNCHANGED <<calls, closed, withdrawn, late, waiter>>
Withdraw ==
    /\ revoking /\ withdrawn' = TRUE /\ revoking' = FALSE
    /\ UNCHANGED <<calls, closed, slow, late, waiter>>
Lookup ==
    /\ calls > 0
    /\ (~slow \/ (~revoking /\ ~withdrawn))
    /\ late' = (late \/ withdrawn)
    /\ UNCHANGED <<calls, closed, slow, revoking, withdrawn, waiter>>
Close ==
    /\ ~closed /\ ~revoking /\ closed' = TRUE
    /\ UNCHANGED <<calls, slow, revoking, withdrawn, late, waiter>>
Observe ==
    /\ closed /\ ~revoking /\ waiter \in {"initial","awake"}
    /\ waiter' = IF calls = 0 THEN "done" ELSE "asleep"
    /\ UNCHANGED <<calls, closed, slow, revoking, withdrawn, late>>
Return ==
    /\ ~revoking /\ calls > 0 /\ calls' = calls - 1
    /\ waiter' = IF closed /\ calls = 1 /\ waiter = "asleep" THEN "awake" ELSE waiter
    /\ UNCHANGED <<closed, slow, revoking, withdrawn, late>>
Quiescent == /\ waiter = "done" /\ UNCHANGED v
Next == Admit \/ Publish \/ Withdraw \/ Lookup \/ Close \/ Observe \/ Return \/ Quiescent
Spec == Init /\ [][Next]_v /\ WF_v(Withdraw) /\ WF_v(Close) /\ WF_v(Observe) /\ WF_v(Return)
NoLateDispatch == ~late
NoMissedWake == waiter = "asleep" => calls > 0
Ready == waiter = "done" => (closed /\ calls = 0)
Drains == <>(waiter = "done")
=============================================================================
