--------------------------- MODULE RuntimeRestore --------------------------
EXTENDS Naturals
\* A supervised worker can crash once. Only validated selections become
\* persistent desired state. A handle is issued for one process generation.
VARIABLES generation, alive, desired, actual, saved, refused, delivered
v == <<generation,alive,desired,actual,saved,refused,delivered>>
Init ==
    /\ generation = 1 /\ alive = TRUE /\ desired = 1 /\ actual = 1
    /\ saved = 1 /\ refused = FALSE /\ delivered = 0
Update ==
    /\ alive /\ generation = 1 /\ desired = 1
    /\ desired' = 2 /\ actual' = 2
    /\ UNCHANGED <<generation,alive,saved,refused,delivered>>
Reject ==
    /\ alive /\ ~refused /\ refused' = TRUE
    /\ desired' = desired
    /\ UNCHANGED <<generation,alive,actual,saved,delivered>>
Crash ==
    /\ alive /\ generation = 1 /\ alive'=FALSE /\ actual'=0
    /\ UNCHANGED <<generation,desired,saved,refused,delivered>>
Restart ==
    /\ ~alive /\ generation' = generation+1 /\ alive'=TRUE
    /\ actual' = desired
    /\ UNCHANGED <<desired,saved,refused,delivered>>
InvokeSaved ==
    /\ alive /\ saved = generation
    /\ delivered' = generation
    /\ UNCHANGED <<generation,alive,desired,actual,saved,refused>>
Next == Update \/ Reject \/ Crash \/ Restart \/ InvokeSaved \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Crash) /\ WF_v(Restart)
Restored == <>[](generation=2 /\ alive /\ actual=desired)
Configured == (desired \in {1,2}) /\ actual = (IF alive THEN desired ELSE 0)
NoStale == delivered \in {0,saved}
=============================================================================
