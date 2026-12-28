-------------------------- MODULE DirectoryRecovery -------------------------
EXTENDS Naturals
\* One key on one provisioned, exclusively locked volume. Two possible
\* claimants. Preparation includes a complete file sync before atomic rename.
\* Before the directory sync, recovery may see the old or the new file.
\* After it, only the new version is admissible. A missing/corrupt volume
\* cannot be repaired by initializing a fresh, empty one.
VARIABLES phase, disk, pending, visible, valid, first, retired, bad
v == <<phase,disk,pending,visible,valid,first,retired,bad>>
Vacant == 0
Owners == {1,2}
Closed == 3
Init ==
    /\ phase = "ready" /\ valid = TRUE
    /\ disk = Vacant /\ pending = Vacant /\ visible = Vacant
    /\ first = Vacant /\ retired = FALSE /\ bad = FALSE
\* Claim existing, lookup and reject do not change state. The sole writer
\* holds the mutex from preparation until the new value becomes visible.
Write ==
    /\ phase \in {"ready","reply"}
    /\ disk # Closed
    /\ pending' \in IF disk \in Owners THEN {Closed} ELSE Owners
    /\ phase' = "writing"
    /\ UNCHANGED <<disk,visible,valid,first,retired,bad>>
Rename ==
    /\ phase = "writing" /\ phase' = "renamed"
    /\ UNCHANGED <<disk,pending,visible,valid,first,retired,bad>>
Record(value) ==
    /\ disk' = value
    /\ first' = IF first = Vacant /\ value \in Owners THEN value ELSE first
    /\ retired' = (retired \/ value = Closed)
Sync ==
    /\ phase = "renamed" /\ phase' = "synced"
    /\ Record(pending)
    /\ UNCHANGED <<pending,visible,valid,bad>>
Publish ==
    /\ phase = "synced" /\ phase' = "reply"
    /\ visible' = pending
    /\ UNCHANGED <<pending,disk,valid,first,retired,bad>>
\* May lose the reply, or kill the writer before this step. The next
\* claimant can already observe the committed value in either case.
Reply ==
    /\ phase = "reply" /\ phase' = "ready"
    /\ UNCHANGED <<disk,pending,visible,valid,first,retired,bad>>
Crash ==
    /\ phase # "offline" /\ phase' = "offline"
    /\ \E d \in (IF phase = "renamed" THEN {disk,pending} ELSE {disk}): Record(d)
    /\ visible' = Vacant
    /\ pending' = IF phase = "writing" THEN pending ELSE Vacant
    /\ valid' \in BOOLEAN
    /\ UNCHANGED bad
\* Repair represents remounting the same intact volume, never rollback.
Repair ==
    /\ phase = "offline" /\ ~valid /\ valid' = TRUE
    /\ UNCHANGED <<phase,disk,pending,visible,first,retired,bad>>
Recover ==
    /\ phase = "offline" /\ valid
    /\ phase' = "ready" /\ visible' = disk
    /\ UNCHANGED <<disk,pending,valid,first,retired,bad>>
Read ==
    /\ phase \in {"ready","reply"}
    /\ bad' = (bad \/ ~valid \/ visible # disk)
    /\ UNCHANGED <<phase,disk,pending,visible,valid,first,retired>>
Next == Write \/ Rename \/ Sync \/ Publish \/ Reply \/ Crash \/ Repair \/ Recover \/ Read
Spec == Init /\ [][Next]_v /\ WF_v(Recover) /\ WF_v(Rename) /\ WF_v(Sync) /\ WF_v(Publish)
CommittedReads == ~bad
OriginalOwner == first # Vacant => disk \in {first,Closed}
PermanentClose == retired => disk = Closed
\* With an eventually intact volume and fair boot and storage steps,
\* reads become possible again. No liveness of a particular network call.
Readiness == (<>[]valid) => []<>(phase \in {"ready","reply"})
============================================================================
