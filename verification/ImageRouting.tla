------------------------------ MODULE ImageRouting ------------------------------
EXTENDS Naturals
\* One admitted invocation through a resident plugin or image. Distinct values model the host
\* principal and guest-supplied metadata. Local contract approval is independent.
VARIABLES phase, issuer, received, guest, approved, selected, admitted, forwarded, permit
v == <<phase, issuer, received, guest, approved, selected, admitted, forwarded, permit>>
Subjects == 0..2
Init ==
    /\ phase = "idle"
    /\ issuer = FALSE
    /\ received = 0
    /\ guest = 0
    /\ approved = FALSE
    /\ selected = FALSE
    /\ admitted = FALSE
    /\ forwarded = 0
    /\ permit = FALSE
Enter(grant, actual, claimed, import, routed, previouslyAdmitted) ==
    /\ phase = "idle"
    /\ phase' \in {"resident", "image"}
    /\ issuer' = grant
    /\ received' = IF grant THEN actual ELSE 0
    /\ guest' = claimed
    /\ approved' = import
    /\ selected' = routed
    /\ admitted' = previouslyAdmitted
    /\ UNCHANGED <<forwarded, permit>>
Leave ==
    /\ phase \in {"resident", "image"}
    /\ phase' = "returned"
    /\ forwarded' = IF approved /\ selected /\ issuer THEN received ELSE 0
    /\ permit' = FALSE
    /\ UNCHANGED <<issuer, received, guest, approved, selected, admitted>>
Next ==
    \/ \E actual, claimed \in Subjects,
           grant, import, routed, previouslyAdmitted \in BOOLEAN:
           Enter(grant, actual, claimed, import, routed, previouslyAdmitted)
    \/ Leave
Spec == Init /\ [][Next]_v
Trusted == forwarded # 0 => issuer /\ forwarded = received
Declared == forwarded # 0 => approved /\ selected
SingleDispatch == ~permit
\* Safety alone accepts an adapter that silently discards every assertion.
Preserved == (phase = "returned" /\ issuer /\ selected /\ approved) => forwarded = received
===============================================================================
