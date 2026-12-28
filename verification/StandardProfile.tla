--------------------------- MODULE StandardProfile ---------------------------
EXTENDS Naturals
\* A cold entry can learn the old binding or receive an untrusted selection.
\* Node 1 may restart at the same address as incarnation 2. Authorization and
\* the last directory read are independent of any cached route. A request
\* admitted before withdrawal is allowed to finish on its original handler.
VARIABLES phase, location, live, visible, source, directory, active,
          caller, identity, contract, asked, ran, valid, missed
state == <<phase, location, live, visible, source, directory, active>>
request == <<caller, identity, contract, asked>>
result == <<ran, valid, missed>>
v == <<state, request, result>>

Init ==
    /\ phase = "idle" /\ location = 0 /\ live = 1 /\ visible = 0
    /\ source = TRUE /\ directory = TRUE /\ active = TRUE
    /\ caller = FALSE /\ identity = FALSE /\ contract = FALSE /\ asked = 0
    /\ ran = 0 /\ valid = TRUE /\ missed = FALSE

\* The cache is allowed to lag. In particular a caller cannot trust an old
\* positive observation during a source failure or while an image is replaced.
Refresh ==
    /\ visible # (IF source THEN live ELSE 0)
    /\ visible' = IF source THEN live ELSE 0
    /\ UNCHANGED <<phase, location, live, source, directory, active, request, result>>
Environment ==
    /\ \/ live' = live
       \/ live = 1 /\ live' = 2
    /\ source' \in BOOLEAN /\ directory' \in BOOLEAN
    /\ active' \in BOOLEAN /\ (active' => active)
    /\ UNCHANGED <<phase, location, visible, request, result>>

Begin ==
    /\ phase = "idle" /\ phase' = "queued"
    /\ caller' \in BOOLEAN /\ identity' \in BOOLEAN /\ contract' \in BOOLEAN
    /\ asked' \in {1,2} /\ location' = visible
    /\ UNCHANGED <<live, visible, source, directory, active, result>>

\* The independent reference below records whether an execution at the
\* admission point was safe and whether a valid, routable request was lost.
Safe == caller /\ identity /\ contract /\ source /\ directory /\ active
        /\ location = 1 /\ asked = 1 /\ live = 1
Dispatch ==
    /\ phase = "queued" /\ phase' = "decided"
    /\ LET permit == caller /\ identity /\ contract
                     /\ source /\ directory /\ active /\ asked = 1
                     /\ location = asked /\ live = location
       IN /\ ran' = IF permit THEN live ELSE 0
          /\ valid' = (permit => Safe)
          /\ missed' = (Safe /\ ~permit)
    /\ UNCHANGED <<location, live, visible, source, directory, active, request>>
Complete ==
    /\ phase = "decided" /\ phase' = "done"
    /\ UNCHANGED <<location, live, visible, source, directory, active, request, result>>

Next == Begin \/ Refresh \/ Environment \/ Dispatch \/ Complete
Spec == Init /\ [][Next]_v /\ WF_v(Refresh) /\ WF_v(Dispatch) /\ WF_v(Complete)
Authorized == valid /\ ran # 2
NoLostReady == ~missed
Terminates == (phase = "queued") ~> (phase = "done")
\* Only assume weak fairness, eventual membership stability and a responsive
\* handler. Do not assume updates or directory recovery during a partition.
Converges == (<>[]source => <>[](visible = live)) /\ (<>[](~source) => <>[](visible = 0))
===============================================================================
