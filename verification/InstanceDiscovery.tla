----------------------- MODULE InstanceDiscovery -------------------------
EXTENDS Naturals
\* One authorized service address and an untrusted retained locator.
\* A controller may present either instance ID before or after any change.
\* Membership, export lease, activation and admission can change separately.
VARIABLES rev, seen, wanted, bad
v == <<rev, seen, wanted, bad>>
\* Columns are connection epoch, export lease, activation, permission, drain.
World == << <<1,1,1,TRUE,FALSE>>, <<2,1,1,TRUE,FALSE>>,
            <<2,2,1,TRUE,FALSE>>, <<2,2,2,TRUE,FALSE>>,
            <<2,2,2,TRUE,TRUE>>,  <<2,2,2,FALSE,FALSE>>,
            <<3,3,2,TRUE,FALSE>> >>
Last == 7
Live == World[rev]
Sample == World[seen]
Init == /\ rev = 1 /\ seen = 1 /\ wanted = 0 /\ bad = FALSE
Update ==
    /\ \E next \in 1..Last: next > rev /\ rev' = next
    /\ UNCHANGED <<seen,wanted,bad>>
Observe ==
    /\ seen # rev /\ seen' = rev
    /\ UNCHANGED <<rev,wanted,bad>>
Choose ==
    /\ wanted = 0 /\ wanted' \in {1,2}
    /\ UNCHANGED <<rev,seen,bad>>
\* A missing locator can trigger a new observation. It never changes wanted.
\* The locator cache is only a hint. The receiving endpoint checks its ID.
Attempt ==
    /\ wanted # 0
    /\ LET routed == Sample[4] /\ Sample[3] = wanted
                    /\ Sample[1] = Live[1] /\ Sample[2] = Live[2]
           admitted == routed /\ Live[4] /\ ~Live[5] /\ wanted = Live[3]
       IN bad' = (bad \/ (admitted /\ (Live[3] # wanted \/ ~Live[4] \/ Live[5]
                               \/ <<Live[1],Live[2]>> # <<Sample[1],Sample[2]>>)))
    /\ wanted' = 0
    /\ UNCHANGED <<rev,seen>>
Next == Update \/ Observe \/ Choose \/ Attempt
Spec == Init /\ [][Next]_v /\ WF_v(Observe)
ExactTarget == ~bad
\* Bounded revisions make the last change finite. A fair observation of the
\* current membership stands for a completed probe in a healthy deployment.
Converges == <>[](seen = rev)
==========================================================================
