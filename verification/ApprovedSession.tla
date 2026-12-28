---------------------------- MODULE ApprovedSession -------------------------
EXTENDS Naturals
\* A dedicated locally approved target and a requester that can reconnect.
\* Closing the transport and clearing the previous desired rows are separate.
VARIABLES owner, lease, binding, state, enabled, desired, invalid
v == <<owner, lease, binding, state, enabled, desired, invalid>>
Init ==
    /\ owner = 1 /\ lease = 0 /\ binding = 0 /\ state = "closed"
    /\ enabled = TRUE /\ desired = FALSE /\ invalid = FALSE
Open ==
    /\ state = "closed" /\ enabled /\ lease < 3
    /\ lease' = lease + 1 /\ binding' = owner /\ state' = "open"
    /\ invalid' = (invalid \/ desired \/ ~enabled)
    /\ UNCHANGED <<owner, enabled, desired>>
Run(handle) ==
    /\ state = "open" /\ handle = lease /\ owner = binding
    /\ desired' = TRUE
    /\ invalid' = (invalid \/ handle # lease \/ owner # binding)
    /\ UNCHANGED <<owner, lease, binding, state, enabled>>
Closing ==
    /\ state = "open" /\ state' = "closing"
    /\ UNCHANGED <<owner, lease, binding, enabled, desired, invalid>>
OwnerChanges ==
    /\ owner = 1 /\ owner' = 2
    /\ state' = IF state = "open" THEN "closing" ELSE state
    /\ UNCHANGED <<lease, binding, enabled, desired, invalid>>
Disable ==
    /\ enabled /\ enabled' = FALSE
    /\ state' = IF state = "open" THEN "closing" ELSE state
    /\ UNCHANGED <<owner, lease, binding, desired, invalid>>
Enable ==
    /\ ~enabled /\ enabled' = TRUE
    /\ UNCHANGED <<owner, lease, binding, state, desired, invalid>>
Retire ==
    /\ state = "closing" /\ state' = "retired"
    /\ UNCHANGED <<owner, lease, binding, enabled, desired, invalid>>
Reset ==
    /\ state = "retired" /\ state' = "closed" /\ desired' = FALSE
    /\ UNCHANGED <<owner, lease, binding, enabled, invalid>>
Next == Open \/ (\E handle \in 1..3: Run(handle)) \/ Closing \/ OwnerChanges \/ Disable
        \/ Enable \/ Retire \/ Reset \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Retire) /\ WF_v(Reset)
Exact == ~invalid
Reclaimed == state = "closing" ~> (state = "closed" /\ ~desired)
=============================================================================
