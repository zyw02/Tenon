------------------------ MODULE ScopedFibers -----------------------
EXTENDS Naturals
\* One persistent plugin, two implementations, zero means missing.
\* A bounded number of commits may keep the previous view in flight.
CONSTANT Max
VARIABLES provider, live, closed, parent, made, released, held, revision
vars == <<provider,live,closed,parent,made,released,held,revision>>
Init ==
    /\ provider = 0 /\ live = 0 /\ closed = FALSE /\ parent = 1
    /\ made = 0 /\ released = 0 /\ held = 0 /\ revision = 0

Publish(p) ==
    /\ revision < Max
    /\ LET desired == IF closed THEN 0 ELSE p
           changed == desired # live
       IN /\ provider' = p /\ live' = desired
          /\ made' = IF changed /\ desired # 0 THEN made+1 ELSE made
          /\ held' = IF changed /\ live # 0 THEN held+1 ELSE held
    /\ revision' = revision+1
    /\ UNCHANGED <<closed,parent,released>>

Dispose ==
    /\ ~closed /\ closed' = TRUE /\ live' = 0
    /\ held' = IF live # 0 THEN held+1 ELSE held
    /\ UNCHANGED <<provider,parent,made,released,revision>>

Drain ==
    /\ held > 0 /\ held' = held-1 /\ released' = released+1
    /\ UNCHANGED <<provider,live,closed,parent,made,revision>>
Next == (\E p \in 0..2: Publish(p)) \/ Dispose \/ Drain \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Drain)
ExactBinding == live = (IF closed THEN 0 ELSE provider)
OneOwner == parent = 1 /\ made = released + held + (IF live # 0 THEN 1 ELSE 0)
NoDuplicate == [][(provider' = provider) => (made' = made)]_vars
Drained == (held > 0) ~> (held = 0)
==================================================================
