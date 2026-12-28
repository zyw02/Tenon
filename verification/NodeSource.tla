----------------------------- MODULE NodeSource ----------------------------
EXTENDS Naturals
\* Check the discovery part of an otherwise valid Profile. "peers" denotes
\* a business network. A directory-only host does not need a peer inventory.
\* External sources are assumed locally approved; trust is checked separately.
Admit(mode, external, workers, peers) ==
    /\ ~(mode # "off" /\ external)
    /\ (mode # "kubernetes" \/ workers)
    /\ ((mode # "off" \/ external) = peers)
ValidConfigurations ==
    \A m \in {"off","static","kubernetes"}, img \in BOOLEAN,
       pool \in BOOLEAN, net \in BOOLEAN:
        Admit(m,img,pool,net) =
            (IF net THEN (IF img THEN m = "off"
                          ELSE (m = "static" \/ (m = "kubernetes" /\ pool)))
             ELSE m = "off" /\ ~img)

\* Two authorized activations (1 and 4) with different local cursors.
\* Between them no plugin is present (2), then an untrusted one (3).
\* A delayed result and a retired table may outlive the old activation.
VARIABLES phase, pending, owner, seen, bad
v == <<phase,pending,owner,seen,bad>>
Allowed == {1,4}
EachProfileHasOneSource == phase \in Allowed => ValidConfigurations
Head(p) == IF p = 1 THEN 2 ELSE 1
Init == /\ phase = 1 /\ pending = <<0,0>> /\ owner = 0 /\ seen = 0 /\ bad = FALSE
Change ==
    /\ phase < 4 /\ phase' = phase + 1
    /\ UNCHANGED <<pending,owner,seen,bad>>
Read ==
    /\ phase # 2 /\ pending = <<0,0>>
    /\ \E r \in 1..Head(phase): pending' = <<phase,r>>
    /\ UNCHANGED <<phase,owner,seen,bad>>
Publish ==
    /\ pending[1] # 0
    /\ LET p == pending[1]
           r == pending[2]
           current == p = phase /\ p \in Allowed
           newer == owner # p \/ r > seen
           accept == current /\ newer
       IN /\ owner' = IF accept THEN p ELSE owner
          /\ seen' = IF accept THEN r ELSE seen
          /\ bad' = (bad \/ (accept /\ (p # phase \/ p \notin {1,4}
                    \/ (p = owner /\ r <= seen))))
    /\ pending' = <<0,0>>
    /\ UNCHANGED phase
\* The admission check remains in force even before asynchronous cleanup.
Attempt ==
    /\ LET open == owner # 0 /\ owner = phase
       IN bad' = (bad \/ (open /\ (owner # phase \/ phase \notin {1,4})))
    /\ UNCHANGED <<phase,pending,owner,seen>>
Withdraw ==
    /\ owner # 0 /\ phase # owner
    /\ owner' = 0 /\ seen' = 0
    /\ UNCHANGED <<phase,pending,bad>>
\* A healthy settled source eventually answers with its newest complete
\* view. Earlier pending work must first finish or be cancelled.
Latest ==
    /\ phase \in Allowed /\ pending = <<0,0>>
    /\ pending' = <<phase,Head(phase)>>
    /\ UNCHANGED <<phase,owner,seen,bad>>
Next == Change \/ Read \/ Publish \/ Attempt \/ Withdraw \/ Latest
Spec == Init /\ [][Next]_v /\ WF_v(Publish) /\ WF_v(Withdraw) /\ SF_v(Latest)
Authorized == ~bad
Converges == <>[](IF phase \in Allowed THEN owner = phase /\ seen = Head(phase)
                  ELSE owner = 0)
============================================================================
