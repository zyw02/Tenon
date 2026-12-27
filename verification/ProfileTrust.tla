----------------------------- MODULE ProfileTrust -----------------------------
EXTENDS Naturals
\* One name, two possible workload incarnations, two source activations.
\* An absent or mismatched credential never produces a usable TLS session.
\* A filesystem change first becomes authoritative at local reconciliation.
\* Weak fairness models successful periodic reads and finite policy work,
\* including while a discovery call waits indefinitely for a new view.
VARIABLES active, uid, pin, pending, sample, route, churn
input == <<active, uid, pin>>
output == <<sample, route, churn>>
v == <<input, pending, output>>
Empty == <<0,0,0>>
Init == /\ active = 1 /\ uid = 0 /\ pin = 0
        /\ pending = Empty /\ sample = Empty /\ route = 0 /\ churn = FALSE

Advertise == /\ uid' \in 0..2
             /\ UNCHANGED <<active, pin, pending, output>>
ChangePin == /\ pin' \in 0..2
             /\ UNCHANGED <<active, uid, pending, output>>
\* The source handle closes admission synchronously on withdrawal.
Replace == /\ active \in {1,0}
           /\ active' = IF active = 1 THEN 0 ELSE 2
           /\ route' = 0 /\ sample' = Empty
           /\ UNCHANGED <<uid, pin, pending, churn>>
Read == /\ active # 0 /\ pending = Empty
        /\ pending' = input
        /\ UNCHANGED <<input, output>>
Commit ==
    /\ pending # Empty
    /\ pending' = Empty
    /\ LET fresh == pending[1] = active
           accepted == fresh /\ pending[2] = pending[3]
           target == IF accepted THEN pending[2] ELSE 0
           changed == target # route
       IN /\ sample' = IF fresh THEN pending ELSE Empty
          /\ route' = target
          /\ churn' = (churn \/ (changed /\ pending = sample))
    /\ UNCHANGED input

Next == Advertise \/ ChangePin \/ Replace \/ Read \/ Commit
Spec == Init /\ [][Next]_v /\ WF_v(Read) /\ WF_v(Commit)
Authorized == route = 0 \/ (active # 0 /\ active = sample[1]
                            /\ route = sample[2] /\ route = sample[3])
NoChurn == ~churn
\* Convergence is relative to stable inputs, never instantaneous revocation
\* from an external filesystem. The model has no clock or network delay.
Wanted == IF active # 0 /\ uid = pin THEN uid ELSE 0
Converges == \A n \in 0..2 : (<>[](Wanted = n)) => (<>[](route = n))
=============================================================================
