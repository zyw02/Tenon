---------------------------- MODULE MemberLink ----------------------------
EXTENDS Naturals
\* One dynamic id, two successive ports. A diagnostic is taken in two steps:
\* select authorized members under the table lock, then read captured ports.
\* A result does not certify the remote workload or authorize a later call.
VARIABLES live, retiring, draining, ready, stage, atRead, captured, expected, result
v == <<live, retiring, draining, ready, stage, atRead, captured, expected, result>>
NoRow == <<0, FALSE>>
Init ==
    /\ live = 1 /\ retiring = FALSE /\ draining = FALSE /\ ready = FALSE
    /\ stage = "start" /\ atRead = NoRow /\ captured = NoRow /\ expected = FALSE
    /\ result = <<0,FALSE,FALSE>>
Change ==
    /\ ~retiring
    /\ \/ /\ ready' = ~ready /\ UNCHANGED <<draining, retiring>>
       \/ /\ draining' = ~draining /\ UNCHANGED <<ready, retiring>>
       \/ /\ retiring' = TRUE /\ UNCHANGED <<ready, draining>>
    /\ UNCHANGED <<live, stage, atRead, captured, expected, result>>
Replace ==
    /\ retiring /\ live = 1
    /\ live' = 2 /\ retiring' = FALSE /\ draining' = FALSE /\ ready' = FALSE
    /\ UNCHANGED <<stage, atRead, captured, expected, result>>
Capture ==
    /\ stage = "start" /\ stage' = "held"
    /\ atRead' = IF retiring THEN NoRow ELSE <<live,draining>>
    /\ captured' = IF ~retiring THEN <<live,draining>> ELSE NoRow
    /\ UNCHANGED <<live, retiring, draining, ready, expected, result>>
Report ==
    /\ stage = "held" /\ stage' = "done"
    /\ expected' = (atRead[1] = live /\ ready)
    /\ LET port == captured[1]
       IN result' = <<port, captured[2], port = live /\ ready>>
    /\ UNCHANGED <<live, retiring, draining, ready, atRead, captured>>
Next == Change \/ Replace \/ Capture \/ Report
Spec == Init /\ [][Next]_v /\ WF_v(Capture) /\ WF_v(Report)
Eligible == stage # "start" => captured = atRead
SameGrant == stage = "done" => <<result[1], result[2]>> = atRead
NoPhantom == stage = "done" /\ atRead = NoRow => ~result[3]
SameStatus == stage = "done" => result[3] = expected
Progress == <>(stage = "done")
============================================================================
