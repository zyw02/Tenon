------------------------------- MODULE MixedPool -------------------------------
EXTENDS Naturals

CONSTANT Fault
VARIABLES generation, mounted, retiring, owns, sealed, flights, seen, otherReady,
          lastDelivery

vars == <<generation, mounted, retiring, owns, sealed, flights, seen, otherReady,
          lastDelivery>>
Lanes == {"local", "remote"}
Locals == 1..2
None == 0
Other == 5
Revision == 2 * generation - (IF mounted THEN 1 ELSE 0)
Provider == IF mounted THEN generation ELSE None

View(rev, id) == [revision |-> rev, instance |-> id]
Delivery(requested, executed) == [requested |-> requested, executed |-> executed]

Init ==
    /\ generation = 0 /\ mounted = FALSE /\ retiring = FALSE /\ owns = FALSE /\ sealed = FALSE
    /\ flights = [lane \in Lanes |-> None]
    /\ seen = [lane \in Lanes |-> View(0, None)]
    /\ otherReady = TRUE
    /\ lastDelivery = Delivery(None, None)

Mount ==
    /\ ~mounted /\ generation < 2
    /\ generation' = generation + 1
    /\ mounted' = TRUE /\ retiring' = FALSE /\ owns' = FALSE /\ sealed' = FALSE
    /\ UNCHANGED <<flights, seen, otherReady, lastDelivery>>

Observe(lane) ==
    /\ seen' = [seen EXCEPT ![lane] =
        View(Revision, IF lane = "local" /\ Fault = "split identity" /\ mounted
                       THEN Provider + 2 ELSE Provider)]
    /\ UNCHANGED <<generation, mounted, retiring, owns, sealed, flights,
                   otherReady, lastDelivery>>

Claim ==
    /\ mounted /\ ~retiring /\ ~owns /\ owns' = TRUE
    /\ UNCHANGED <<generation, mounted, retiring, sealed, flights, seen,
                   otherReady, lastDelivery>>

Release ==
    /\ owns /\ owns' = FALSE
    /\ UNCHANGED <<generation, mounted, retiring, sealed, flights, seen,
                   otherReady, lastDelivery>>

Begin(lane) ==
    \* Both entry points use the exact ID and the same local retirement state.
    \* The drain ledger counts bound calls, including those admitted during
    \* retirement while the old binding is still valid.
    /\ mounted /\ owns /\ ~sealed
    /\ seen[lane].instance = Provider /\ flights[lane] = None
    /\ flights' = [flights EXCEPT ![lane] = Provider]
    /\ lastDelivery' = Delivery(seen[lane].instance, Provider)
    /\ UNCHANGED <<generation, mounted, retiring, owns, sealed, seen, otherReady>>

Finish(lane) ==
    /\ flights[lane] # None /\ flights' = [flights EXCEPT ![lane] = None]
    /\ UNCHANGED <<generation, mounted, retiring, owns, sealed, seen,
                   otherReady, lastDelivery>>

Retire ==
    /\ mounted /\ ~retiring /\ retiring' = TRUE
    /\ UNCHANGED <<generation, mounted, owns, sealed, flights, seen,
                   otherReady, lastDelivery>>

Seal ==
    /\ mounted /\ retiring /\ ~owns /\ ~sealed /\ sealed' = TRUE
    /\ UNCHANGED <<generation, mounted, retiring, owns, flights, seen,
                   otherReady, lastDelivery>>

Withdraw ==
    /\ mounted /\ retiring /\ sealed
    /\ flights["remote"] = None
    /\ (Fault = "ignore local flight" \/ flights["local"] = None)
    /\ mounted' = FALSE /\ retiring' = FALSE /\ sealed' = FALSE
    /\ UNCHANGED <<generation, owns, flights, seen, otherReady, lastDelivery>>

PeerChanges ==
    /\ otherReady' = ~otherReady
    /\ UNCHANGED <<generation, mounted, retiring, owns, sealed, flights, seen,
                   lastDelivery>>

CallOther ==
    /\ otherReady
    /\ lastDelivery' = Delivery(Other, Other)
    /\ UNCHANGED <<generation, mounted, retiring, owns, sealed, flights,
                   seen, otherReady>>

Next ==
    \/ Mount \/ Claim \/ Release \/ Retire \/ Seal \/ Withdraw \/ PeerChanges \/ CallOther
    \/ \E lane \in Lanes : Observe(lane) \/ Begin(lane) \/ Finish(lane)

Spec == Init /\ [][Next]_vars

CommonIdentity ==
    \A lane \in Lanes :
        seen[lane].revision = Revision => seen[lane].instance = Provider

SharedDrain ==
    \A lane \in Lanes : flights[lane] = None \/ flights[lane] = Provider

ExactTarget == lastDelivery.requested = lastDelivery.executed

RemoteIndependent == (~mounted /\ otherReady) => ENABLED CallOther

===============================================================================
