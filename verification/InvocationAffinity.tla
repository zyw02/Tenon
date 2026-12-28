------------------------- MODULE InvocationAffinity ------------------------
EXTENDS Naturals
\* Two independently authorized namespaces, each with the same business key.
\* A binding provider is modeled as a linearizable authority. Active entries
\* remain fixed even across observed failures. Closed keys cannot be reused.
VARIABLES owner, first, live, directory, stop, violation, released, badRelease, permits
v == <<owner, first, live, directory, stop, violation, released, badRelease, permits>>
Keys == 1..2
Instances == 1..3
Vacant == 0
Closed == 4
Init ==
    /\ owner = [k \in Keys |-> Vacant]
    /\ first = owner
    /\ live = {1,2}
    /\ stop = {}
    /\ directory = TRUE
    /\ violation = FALSE
    /\ released = {}
    /\ badRelease = FALSE
    /\ permits = {}
Membership ==
    /\ live' \in SUBSET Instances
    /\ stop' \in SUBSET Instances
    /\ UNCHANGED <<owner,first,directory,violation,released,badRelease,permits>>
Directory ==
    /\ directory' = ~directory
    /\ UNCHANGED <<owner,first,live,stop,violation,released,badRelease,permits>>
Claim(k, id) ==
    /\ directory /\ id \in live \ stop
    /\ owner[k] = Vacant
    /\ owner' = [owner EXCEPT ![k] = id]
    /\ first' = IF first[k] = Vacant THEN [first EXCEPT ![k] = id] ELSE first
    /\ UNCHANGED <<live,stop,directory,violation,released,badRelease,permits>>
Release(k, id, g) ==
    /\ directory /\ owner[k] = id /\ g = 1
    /\ owner' = [owner EXCEPT ![k] = Closed]
    /\ released' = released \cup {k}
    /\ badRelease' = (badRelease \/ g # 1)
    /\ UNCHANGED <<first,live,stop,directory,violation,permits>>
\* A confirmed read authorizes this invocation. Its reply, local queueing
\* and delivery may overlap release. No other invocation inherits it.
Attempt(k, offeredKey, target, expected, g, certified) ==
    LET admitted == certified /\ directory /\ k = offeredKey
               /\ expected = target /\ target \in live
               /\ owner[k] = expected /\ g = 1
    IN
    /\ violation' = (violation \/ (admitted /\
        (~certified \/ ~directory \/ offeredKey # k \/ target # owner[k] \/ g # 1)))
    /\ permits' = IF admitted THEN permits \cup {<<k,target>>} ELSE permits
    /\ UNCHANGED <<owner,first,live,stop,directory,released,badRelease>>
Dispatch(k,id) ==
    /\ id \in live /\ <<k,id>> \in permits
    /\ permits' = permits \ {<<k,id>>}
    /\ violation' = (violation \/ <<k,id>> \notin permits)
    /\ UNCHANGED <<owner,first,live,stop,directory,released,badRelease>>
Next ==
    \/ Membership \/ Directory
    \/ \E k \in Keys, id \in Instances: Dispatch(k,id)
    \/ \E k \in Keys, id \in Instances: Claim(k,id)
    \/ \E k \in Keys, id \in Instances, g \in 1..2: Release(k,id,g)
    \/ \E k,j \in Keys, id,expected \in Instances, g \in 1..2, c \in BOOLEAN:
         Attempt(k,j,id,expected,g,c)
Spec == Init /\ [][Next]_v
OneOwner == \A k \in Keys: owner[k] \in Instances => owner[k] = first[k]
SafeDispatch == ~violation
ClosedStaysClosed == \A k \in released: owner[k] = Closed
NoStaleRelease == ~badRelease
==========================================================================
