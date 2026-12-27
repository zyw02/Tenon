-------------------------- MODULE DirectedInspect --------------------------
EXTENDS Naturals
\* One cold call to activation 1. An arbitrary hint may identify its peer,
\* another peer, neither, or both. Legacy IDs have no hint. An Inspect is
\* read-only. No user data is sent until the complete activation is known.
VARIABLES hint, rev, sampled, probes, reply, sent, ran, phase
v == <<hint,rev,sampled,probes,reply,sent,ran,phase>>
\* Owner A: connection epoch, export lease, activation ID, import allowed.
\* B is an unrelated but authorized exporter with activation ID 2.
World == << <<1,1,1,TRUE>>, <<2,1,1,TRUE>>, <<2,2,1,TRUE>>,
            <<2,2,1,FALSE>>, <<3,3,3,TRUE>> >>
Live == World[rev]
Sample == World[sampled]
Imports == IF Live[4] THEN {"A","B"} ELSE {"B"}
Matches == hint \cap Imports
Search == IF hint = {"legacy"} THEN Imports
          ELSE IF Matches \in {{"A"},{"B"}} THEN Matches ELSE {}
Init ==
    /\ hint \in (SUBSET {"A","B"}) \cup {{"legacy"}}
    /\ rev = 1 /\ sampled = 1 /\ probes = {} /\ reply = 0
    /\ sent = 0 /\ ran = 0 /\ phase = "cold"
Change ==
    /\ rev' \in (rev+1)..5
    /\ UNCHANGED <<hint,sampled,probes,reply,sent,ran,phase>>
Inspect ==
    /\ phase = "cold"
    /\ probes' = Search /\ sampled' = rev
    /\ reply' = IF "A" \in Search THEN Live[3] ELSE IF "B" \in Search THEN 2 ELSE 0
    /\ phase' = "inspected"
    /\ UNCHANGED <<hint,rev,sent,ran>>
Send ==
    /\ phase = "inspected"
    /\ LET ok == reply = 1 /\ Sample[1] = Live[1] /\ Sample[2] = Live[2] /\ Live[4]
       IN /\ sent' = IF ok THEN rev ELSE 0
          /\ phase' = IF ok THEN "wire" ELSE "refused"
    /\ UNCHANGED <<hint,rev,sampled,probes,reply,ran>>
Receive ==
    /\ phase = "wire"
    \* A sender-side withdrawal does not recall an already admitted message.
    \* Replacement after sending still cannot retarget the message.
    /\ ran' = IF Live[3] = 1 THEN Live[3] ELSE 0
    /\ phase' = "finished"
    /\ UNCHANGED <<hint,rev,sampled,probes,reply,sent>>
Step == Inspect \/ Send \/ Receive
Spec == Init /\ [][Change \/ Step]_v /\ WF_v(Step)
OnlyNamedPeer ==
    \/ phase = "cold"
    \/ LET allowed == IF Sample[4] THEN {"A","B"} ELSE {"B"}
           choices == allowed \cap hint
       IN probes = (IF hint = {"legacy"} THEN allowed
                    ELSE IF choices = {"A","B"} THEN {} ELSE choices)
Confirmed ==
    \/ sent = 0
    \/ /\ reply = 1 /\ "A" \in probes /\ World[sent][4]
       /\ <<World[sent][1],World[sent][2]>> = <<Sample[1],Sample[2]>>
NoRetarget == ran \in {0,1}
StableSuccess ==
    (rev = 1 /\ hint \in {{"legacy"},{"A"}} /\ phase \in {"refused","finished"}) => ran = 1
\* Fair read, send and receive stand for a live authenticated path. The
\* separate deadline model covers in-flight requests with missing receipts.
Terminates == <>(phase \in {"refused","finished"})
=============================================================================
