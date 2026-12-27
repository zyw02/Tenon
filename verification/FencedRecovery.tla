---------------------------- MODULE FencedRecovery ----------------------------
EXTENDS Naturals
\* A bounded abstraction of the authority transaction for one key. Both
\* proposed destinations are different exact activations from the old owner.
\* `watermark` belongs to storage which cannot roll back with `directory`.
VARIABLES directory, watermark, owner, generation, phase, live, sealed, checkpoint,
          fence, pending, recovery, leaked
v == <<directory, watermark, owner, generation, phase, live, sealed, checkpoint,
       fence, pending, recovery, leaked>>
Targets == {"new", "other"}
Init ==
    /\ directory = 1 /\ watermark = 1 /\ owner = "old" /\ generation = 1 /\ phase = "active"
    /\ live = Targets /\ sealed = {} /\ checkpoint = FALSE /\ fence = FALSE /\ pending = TRUE
    /\ recovery = "none" /\ leaked = FALSE
\* A newer transaction may leave this binding unchanged. Its watermark still
\* detects restoring an older copy that contains precisely the expected key.
AdvanceOther ==
    /\ directory = 1 /\ watermark = 1 /\ directory' = 2 /\ watermark' = 2
    /\ UNCHANGED <<owner, generation, phase, live, sealed, checkpoint, fence, pending, recovery, leaked>>
Rollback ==
    /\ directory = 2 /\ directory' = 1
    /\ UNCHANGED <<watermark, owner, generation, phase, live, sealed, checkpoint, fence, pending, recovery, leaked>>
LoseDirectory ==
    /\ directory # 0 /\ directory' = 0 /\ phase' = "vacant"
    /\ UNCHANGED <<watermark, owner, generation, live, sealed, checkpoint, fence, pending, recovery, leaked>>
SetPhase(p) ==
    /\ phase \in {"active", "draining"} /\ phase' = p
    /\ UNCHANGED <<directory, watermark, owner, generation, live, sealed, checkpoint, fence, pending, recovery, leaked>>
StopTarget(t) ==
    /\ live' = live \ {t}
    /\ UNCHANGED <<directory, watermark, owner, generation, phase, sealed, checkpoint, fence, pending, recovery, leaked>>
Seal(t) ==
    /\ sealed' = sealed \union {t}
    /\ UNCHANGED <<directory, watermark, owner, generation, phase, live, checkpoint, fence, pending, recovery, leaked>>
Checkpoint ==
    /\ checkpoint' = TRUE
    /\ UNCHANGED <<directory, watermark, owner, generation, phase, live, sealed, fence, pending, recovery, leaked>>
Fence ==
    /\ fence' = TRUE
    /\ UNCHANGED <<directory, watermark, owner, generation, phase, live, sealed, checkpoint, pending, recovery, leaked>>
Exact(expected) == expected = owner /\ generation = 1 /\ phase \in {"active", "draining"}
Recover(t, expected) ==
    /\ generation < 3
    /\ directory # 0 /\ directory = watermark
    /\ Exact(expected)
    /\ checkpoint
    /\ fence
    /\ t \in live
    /\ t \notin sealed
    /\ owner' = t /\ generation' = generation + 1
    /\ recovery' = IF directory = watermark /\ directory # 0
                       /\ Exact(expected)
                       /\ checkpoint /\ fence /\ t \in live /\ t \notin sealed
                   THEN "valid" ELSE "unsafe"
    /\ UNCHANGED <<directory, watermark, phase, live, sealed, checkpoint, fence, pending, leaked>>
LateOldWrite ==
    /\ recovery # "none" /\ pending /\ ~fence
    /\ pending' = FALSE /\ leaked' = TRUE
    /\ UNCHANGED <<directory, watermark, owner, generation, phase, live, sealed, checkpoint, fence, recovery>>
Next ==
    \/ LateOldWrite
    \/ \E t \in Targets: \E expected \in {"old", "stale"}: Recover(t, expected)
    \/ /\ recovery = "none"
       /\ (AdvanceOther \/ Rollback \/ LoseDirectory \/ Checkpoint \/ Fence
           \/ \E p \in {"draining", "ready", "closed"}: SetPhase(p)
           \/ \E t \in Targets: (StopTarget(t) \/ Seal(t)))
Spec == Init /\ [][Next]_v
RecoverySafe == recovery # "unsafe" /\ ~leaked
=============================================================================
