-------------------------- MODULE SlotReplacement --------------------------
EXTENDS Naturals
\* One implementation change. Optional imports can change during preparation.
\* A re-created slot can reuse a revision number but never its old identity.
VARIABLES phase, owner, slot, revision, ready, pinned, next, attempts
v == <<phase, owner, slot, revision, ready, pinned, next, attempts>>
Init ==
    /\ phase = "idle" /\ owner \in {1,2} /\ slot = 1 /\ revision = 1
    /\ ready = TRUE /\ pinned = FALSE /\ next = 0 /\ attempts = 0
Enter ==
    /\ phase = "idle" /\ owner = slot
    /\ phase' = "reading" /\ pinned' = TRUE /\ attempts' = attempts + 1
    /\ UNCHANGED <<owner, slot, revision, ready, next>>
Invalidation ==
    /\ phase \in {"reading","prepared"} /\ slot = 1 /\ revision = 1 /\ ready
    /\ \/ /\ revision' = 2 /\ UNCHANGED <<slot, ready>>
       \/ /\ slot' = 2 /\ UNCHANGED <<revision, ready>>
       \/ /\ ready' = FALSE /\ UNCHANGED <<slot, revision>>
    /\ UNCHANGED <<phase, owner, next, pinned, attempts>>
Finish ==
    /\ phase = "reading" /\ phase' = "prepared" /\ pinned' = FALSE
    /\ UNCHANGED <<owner, slot, revision, ready, next, attempts>>
Publish ==
    /\ phase = "prepared" /\ slot = 1 /\ revision = 1 /\ ready
    /\ phase' = "published" /\ next' \in {1, 2}
    /\ UNCHANGED <<owner, slot, revision, ready, pinned, attempts>>
Reject ==
    /\ phase \in {"reading","prepared"} \/ (phase = "idle" /\ owner # slot)
    /\ phase' = "aborted" /\ pinned' = FALSE
    /\ UNCHANGED <<owner, slot, revision, ready, next, attempts>>
Next == Enter \/ Invalidation \/ Finish \/ Publish \/ Reject \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Enter) /\ WF_v(Finish) /\ WF_v(Publish \/ Reject)
Authorized == attempts > 0 => owner = 1
Pinned == pinned = (phase = "reading")
Current == phase = "published" => slot = 1 /\ revision = 1 /\ ready
SingleApply == attempts <= 1 /\ (phase = "published" => attempts = 1)
NoExposure == (next > 0) = (phase = "published")
Settles == <>(phase \in {"published","aborted"})
=============================================================================
