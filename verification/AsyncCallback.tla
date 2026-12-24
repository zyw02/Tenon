------------------------- MODULE AsyncCallback ----------------------------
EXTENDS Naturals, FiniteSets
\* A serial DSH connection carries one root. A catalog lookup and a wrapper
\* compete for the same tool provider. The wrapper may call the tool back.
\* Abort never certifies completion. A missing acknowledgement closes the
\* whole connection. Other transports have no transition in this model.
VARIABLES root, catalog, inner, closing, closed, credits, service, sent
v == <<root,catalog,inner,closing,closed,credits,service,sent>>
Active == {"running", "aborting"}
Clients == {"wrapper","lookup"}
Init ==
    /\ root = "queued" /\ catalog = "queued" /\ inner = "unused"
    /\ closing = FALSE /\ closed = FALSE
    /\ credits = {} /\ service = "none" /\ sent = FALSE

Wrapper ==
    /\ ~closing /\ root = "queued" /\ credits = {}
    /\ credits' = {"wrapper"} /\ root' = "running"
    /\ UNCHANGED <<catalog,inner,closing,closed,service,sent>>
Lookup ==
    /\ ~closing /\ catalog = "queued" /\ service = "none"
    /\ credits = {} /\ credits' = {"lookup"}
    /\ catalog' = "running" /\ service' = "lookup"
    /\ UNCHANGED <<root,inner,closing,closed,sent>>
Nested ==
    /\ root = "running" /\ inner = "unused"
    /\ service = "none" /\ ~sent
    /\ inner' = "running" /\ service' = "child"
    /\ UNCHANGED <<root,catalog,closing,closed,credits,sent>>
CancelRoot ==
    /\ root = "running" /\ root' = "aborting"
    /\ inner' = IF inner = "running" THEN "aborting" ELSE inner
    /\ credits' = credits
    /\ UNCHANGED <<catalog,closing,closed,service,sent>>
CancelChild ==
    /\ inner = "running" /\ inner' = "aborting"
    /\ UNCHANGED <<root,catalog,closing,closed,credits,service,sent>>
CancelLookup ==
    /\ catalog = "running" /\ catalog' = "aborting"
    /\ UNCHANGED <<root,inner,closing,closed,credits,service,sent>>
Stop ==
    /\ ~closing /\ closing' = TRUE
    /\ UNCHANGED <<root,catalog,inner,closed,credits,service,sent>>
Withdraw ==
    /\ closing /\ (root = "queued" \/ catalog = "queued")
    /\ root' = IF root = "queued" THEN "done" ELSE root
    /\ catalog' = IF catalog = "queued" THEN "done" ELSE catalog
    /\ UNCHANGED <<inner,closing,closed,credits,service,sent>>
AckChild ==
    /\ inner \in Active /\ inner' = "done"
    /\ service' = "none"
    /\ UNCHANGED <<root,catalog,closing,closed,credits,sent>>
Answer ==
    /\ root \in Active /\ inner = "done" /\ ~sent
    /\ sent' = TRUE
    /\ UNCHANGED <<root,catalog,inner,closing,closed,credits,service>>
AckRoot ==
    /\ root \in Active /\ (inner = "unused" \/ sent)
    /\ root' = "done" /\ credits' = credits \ {"wrapper"}
    /\ UNCHANGED <<catalog,inner,closing,closed,service,sent>>
AckLookup ==
    /\ catalog \in Active /\ catalog' = "done"
    /\ service' = "none" /\ credits' = credits \ {"lookup"}
    /\ UNCHANGED <<root,inner,closing,closed,sent>>
Break ==
    /\ ~closed /\ (root = "aborting" \/ inner = "aborting" \/ catalog = "aborting")
    /\ closed' = TRUE /\ closing' = TRUE
    /\ service' = "none" /\ root' = "done" /\ inner' = "done"
    /\ catalog' = "done" /\ credits' = {}
    /\ UNCHANGED sent
Unmount ==
    /\ closing /\ ~closed /\ credits = {}
    /\ closed' = TRUE
    /\ UNCHANGED <<root,catalog,inner,closing,credits,service,sent>>

Progress == Wrapper \/ Lookup \/ Withdraw \/ AckChild \/ Answer \/ AckRoot \/ AckLookup \/ Unmount \/ Break
Next == Progress \/ Nested \/ CancelRoot \/ CancelChild \/ CancelLookup \/ Stop
          \/ (root = "done" /\ catalog = "done" /\ closed /\ UNCHANGED v)
Spec == Init /\ [][Next]_v /\ WF_v(Progress)
NoInversion == /\ credits \subseteq Clients /\ Cardinality(credits) <= 1
               /\ (service = "lookup" => "lookup" \in credits)
RemoteHeld == /\ (root \in Active => "wrapper" \in credits)
              /\ (catalog \in Active => "lookup" \in credits)
              /\ (inner \in Active => root \in Active /\ service = "child")
ChildFirst == sent => inner = "done"
DrainBeforeUnload == closed => credits = {}
Drains == /\ <>(root = "done" /\ catalog = "done")
          /\ (closing ~> closed)
=============================================================================
