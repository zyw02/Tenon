--------------------------- MODULE InboxOrder ----------------------------
EXTENDS Naturals
\* A finite ingress stream of 2 notifications and one subsequent event RPC.
\* The first notification needs one nested callback on this same connection.
\* Fairness assumes the running listener and remote peer eventually progress.
VARIABLES accepted, delivered, callback, issued, before, outcome, lost, early
v == <<accepted, delivered, callback, issued, before, outcome, lost, early>>
Init ==
    /\ accepted = 0 /\ delivered = 0 /\ callback = FALSE
    /\ issued = FALSE /\ before = 0 /\ outcome = "none"
    /\ lost = FALSE /\ early = FALSE
Read ==
    /\ ~lost /\ accepted < 2 /\ accepted' = accepted + 1
    /\ UNCHANGED <<delivered,callback,issued,before,outcome,lost,early>>
Reverse ==
    /\ ~lost /\ accepted > 0 /\ ~callback
    /\ callback' = TRUE
    /\ UNCHANGED <<accepted,delivered,issued,before,outcome,lost,early>>
Publish ==
    /\ ~lost /\ callback /\ delivered < accepted
    /\ delivered' = delivered + 1
    /\ UNCHANGED <<accepted,callback,issued,before,outcome,lost,early>>
Request ==
    /\ ~lost /\ ~issued /\ accepted > 0
    /\ issued' = TRUE /\ before' = accepted /\ outcome' = "pending"
    /\ UNCHANGED <<accepted,delivered,callback,lost,early>>
Dispatch ==
    /\ ~lost /\ outcome = "pending" /\ delivered >= before
    /\ early' = (delivered < before) /\ outcome' = "done"
    /\ UNCHANGED <<accepted,delivered,callback,issued,before,lost>>
Cancel ==
    /\ ~lost /\ outcome = "pending" /\ outcome' = "cancelled"
    /\ UNCHANGED <<accepted,delivered,callback,issued,before,lost,early>>
Break ==
    /\ ~lost /\ lost' = TRUE
    /\ outcome' = IF outcome = "pending" THEN "cancelled" ELSE outcome
    /\ UNCHANGED <<accepted,delivered,callback,issued,before,early>>
Next == Read \/ Reverse \/ Publish \/ Request \/ Dispatch \/ Cancel \/ Break \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Reverse) /\ WF_v(Publish) /\ WF_v(Dispatch)
Ordered == ~early /\ delivered <= accepted
Revoked == lost => outcome # "pending"
Live == (outcome = "pending") ~> (outcome \in {"done","cancelled"})
========================================================================
