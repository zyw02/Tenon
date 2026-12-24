---------------------------- MODULE LinkSuspend -----------------------------
EXTENDS Naturals
\* Two peer identities share one listener. One identity is disabled and
\* re-enabled once. A hello may already be in flight during either change.
\* Each admitted or withdrawn session is observed after local retirement.
VARIABLES phase, hello, active, sibling, stale
v == <<phase,hello,active,sibling,stale>>
Absent == 3
Init == /\ phase = 0 /\ hello = Absent /\ active \in {0,Absent}
        /\ sibling = TRUE /\ stale = FALSE
Begin ==
    /\ phase # 1 /\ hello = Absent /\ active = Absent
    /\ hello' = phase
    /\ UNCHANGED <<phase,active,sibling,stale>>
Finish ==
    /\ hello # Absent
    /\ LET admitted == phase # 1 /\ hello = phase
       IN /\ active' = IF admitted THEN hello ELSE active
          /\ stale' = (stale \/ (admitted /\ hello # phase))
    /\ hello' = Absent
    /\ UNCHANGED <<phase,sibling>>
Pause ==
    /\ phase = 0 /\ phase' = 1
    /\ active' = Absent
    /\ UNCHANGED <<hello,sibling,stale>>
Resume ==
    /\ phase = 1 /\ phase'=2
    /\ UNCHANGED <<hello,active,sibling,stale>>
Next == Begin \/ Finish \/ Pause \/ Resume \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Pause) /\ WF_v(Resume) /\ WF_v(Begin) /\ WF_v(Finish)
NoStale == ~stale
Withdrawn == phase = 1 => active = Absent
Sibling == sibling
Restored == <>[](phase = 2 /\ active = 2)
=============================================================================
