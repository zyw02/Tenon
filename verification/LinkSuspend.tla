---------------------------- MODULE LinkSuspend -----------------------------
EXTENDS Naturals
\* Two peer identities share one listener. One identity is disabled and
\* re-enabled once. A dial or native hello may already be in flight.
\* Each admitted or withdrawn session is observed after local retirement.
VARIABLES phase, dial, hello, active, sibling, stale
v == <<phase,dial,hello,active,sibling,stale>>
Absent == 3
Init == /\ phase = 0 /\ dial = Absent /\ hello = Absent /\ active \in {0,Absent}
        /\ sibling = TRUE /\ stale = FALSE
Begin ==
    /\ dial = Absent
    /\ phase # 1 /\ hello = Absent /\ active = Absent
    /\ dial' = phase
    /\ UNCHANGED <<phase,hello,active,sibling,stale>>
CarrierReady ==
    /\ dial # Absent
    /\ LET current == phase # 1 /\ dial = phase
       IN /\ hello' = IF current THEN phase ELSE Absent
          /\ stale' = (stale \/ (current /\ dial # phase))
    /\ dial' = Absent
    /\ UNCHANGED <<phase,active,sibling>>
Finish ==
    /\ hello # Absent
    /\ LET admitted == phase # 1 /\ hello = phase
       IN /\ active' = IF admitted THEN hello ELSE active
          /\ stale' = (stale \/ (admitted /\ hello # phase))
    /\ hello' = Absent
    /\ UNCHANGED <<phase,dial,sibling>>
Pause ==
    /\ phase = 0 /\ phase' = 1
    /\ active' = Absent
    /\ UNCHANGED <<dial,hello,sibling,stale>>
Resume ==
    /\ phase = 1 /\ phase'=2
    /\ UNCHANGED <<dial,hello,active,sibling,stale>>
Next == Begin \/ CarrierReady \/ Finish \/ Pause \/ Resume \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Pause) /\ WF_v(Resume) /\ WF_v(Begin)
             /\ WF_v(CarrierReady) /\ WF_v(Finish)
NoStale == ~stale
Withdrawn == phase = 1 => active = Absent
Sibling == sibling
Restored == <>[](phase = 2 /\ active = 2)
=============================================================================
