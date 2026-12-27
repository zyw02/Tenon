---------------------------- MODULE OfferLifecycle ----------------------------
EXTENDS Naturals
\* One authenticated connection, unchanged membership. A named offer can
\* disappear and reappear across plugin changes without any node event.
VARIABLES dynamic, protected, rev, observed, view, target, attempt, delivered
v == <<dynamic, protected, rev, observed, view, target, attempt, delivered>>
Catalog == <<"absent", "secure", "absent", "wrong", "plain", "secure">>
Empty == 7
Unsupported == 8
\* Positive integers identify distinct activations. No activation reuses
\* another's ID. An entry in the cache is only an observation, never a grant.
Resolve(r) ==
    CASE Catalog[r] = "absent" -> IF dynamic THEN Empty ELSE Unsupported
      [] Catalog[r] = "wrong" -> Unsupported
      [] Catalog[r] = "plain" /\ protected -> Unsupported
      [] OTHER -> r
Init ==
    /\ dynamic \in BOOLEAN /\ protected \in BOOLEAN
    /\ rev = 1 /\ observed = 0 /\ view = 0
    /\ target \in {2,5,6} /\ attempt = <<0,0>> /\ delivered = 0
Update ==
    /\ rev' \in (rev+1)..6
    /\ UNCHANGED <<dynamic, protected, observed, view, target, attempt, delivered>>
Refresh ==
    /\ observed # rev
    /\ observed' = rev /\ view' = Resolve(rev)
    /\ UNCHANGED <<dynamic, protected, rev, target, attempt, delivered>>
Invoke ==
    /\ observed > 0 /\ attempt = <<0,0>>
    /\ attempt' = <<observed,rev>>
    /\ delivered' = IF view = target /\ Resolve(rev) = target THEN rev ELSE 0
    /\ UNCHANGED <<dynamic, protected, rev, observed, view, target>>
Next == Update \/ Refresh \/ Invoke
Spec == Init /\ [][Next]_v /\ WF_v(Refresh)
Absent ==
    observed \in {1,3} => view = (IF dynamic THEN Empty ELSE Unsupported)
Incompatible ==
    (observed = 4 \/ (observed = 5 /\ protected)) => view = Unsupported
Live ==
    (observed \in {2,6} \/ (observed = 5 /\ ~protected)) => view = observed
Exact ==
    delivered = (IF attempt = <<target,target>> /\ (~protected \/ target # 5) THEN target ELSE 0)
Converges == <>[](observed = rev)
=============================================================================
