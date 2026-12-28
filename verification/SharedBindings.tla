--------------------------- MODULE SharedBindings --------------------------
EXTENDS Naturals
\* Two Bridges propose different instances for one scoped key. The operator
\* supplies a single coherent volume. A killed process releases its directory
\* lock. Atomic rename exposes either the old snapshot or the complete new one.
\* This model makes no fairness, rollback resistance or fsync guarantees.
VARIABLES phase, disk, first, closed, up, bad
vars == <<phase,disk,first,closed,up,bad>>
Writers == {1,2}
Idle == 0
Locked == 1
Staged == 2
Published == 3
Vacant == 0
Closed == 3
Free == \A w \in Writers: phase[w] = Idle
Init == /\ phase = [w \in Writers |-> Idle] /\ disk = Vacant
        /\ first = Vacant /\ closed = FALSE /\ up = TRUE /\ bad = FALSE
Acquire(w) ==
    /\ up /\ Free
    /\ phase' = [phase EXCEPT ![w] = Locked]
    /\ UNCHANGED <<disk,first,closed,up,bad>>
Stage(w) ==
    /\ up /\ phase[w] = Locked /\ disk = Vacant
    /\ phase' = [phase EXCEPT ![w] = Staged]
    /\ UNCHANGED <<disk,first,closed,up,bad>>
Publish(w) ==
    /\ up /\ phase[w] = Staged
    /\ phase' = [phase EXCEPT ![w] = Published]
    /\ disk' = w /\ first' = IF first = Vacant THEN w ELSE first
    /\ UNCHANGED <<closed,up,bad>>
\* A contender observing a prior result must use it. A closed key is final.
Reply(w) ==
    /\ up /\ (phase[w] = Published \/ (phase[w] = Locked /\ disk # Vacant))
    /\ LET answer == disk IN
       bad' = (bad \/ ~up \/ answer # disk \/ answer = Vacant)
    /\ phase' = [phase EXCEPT ![w] = Idle]
    /\ UNCHANGED <<disk,first,closed,up>>
Crash(w) ==
    /\ phase[w] # Idle
    /\ phase' = [phase EXCEPT ![w] = Idle]
    /\ UNCHANGED <<disk,first,closed,up,bad>>
Close(w) ==
    /\ up /\ Free /\ disk = w
    /\ disk' = Closed /\ closed' = TRUE
    /\ UNCHANGED <<phase,first,up,bad>>
Outage ==
    /\ up' = ~up
    /\ UNCHANGED <<phase,disk,first,closed,bad>>
Next == Outage \/ \E w \in Writers:
    Acquire(w) \/ Stage(w) \/ Publish(w) \/ Reply(w) \/ Crash(w) \/ Close(w)
Spec == Init /\ [][Next]_vars
Exclusive == phase[1] = Idle \/ phase[2] = Idle
OneWinner == disk \in Writers => disk = first
Terminal == closed => disk = Closed
Confirmed == ~bad
============================================================================
