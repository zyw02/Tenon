------------------------- MODULE ReferenceGrants -------------------------
EXTENDS Naturals

\* One publishing service slot, two possible publisher activations and two
\* link epochs. Three allocations suffice for two independent grants to an
\* object and a grant to another object. Fresh tokens abstract allocation;
\* activation and epoch are registry provenance, not serialized fields.
CONSTANT Fault
VARIABLES activation, mounted, epoch, connected, issued, authorized, grants,
          copies, holderLive, relayLegs, revoked, copyExact, retainIndependent,
          releaseExact, wireExact, relayAuthorized

vars == <<activation, mounted, epoch, connected, issued, authorized, grants,
          copies, holderLive, relayLegs, revoked, copyExact, retainIndependent,
          releaseExact, wireExact, relayAuthorized>>

Ids == 1..3
Places == {"original", "alias", "retained"}
Legs == {"toward-owner", "toward-reader"}
Grant(token, object, publisher, wire) ==
    [token |-> token, object |-> object, publisher |-> publisher, wire |-> wire]
AllGrants == [token : Ids, object : Ids, publisher : 1..2, wire : 1..2]
None == Grant(0, 0, 0, 0)
Fresh == IF issued < 3 THEN issued + 1 ELSE 0

Init ==
    /\ activation = 1 /\ mounted = TRUE
    /\ epoch = 1 /\ connected = TRUE
    /\ issued = 0 /\ authorized = {} /\ grants = {}
    /\ copies = [p \in Places |-> None]
    /\ holderLive = TRUE /\ relayLegs \in SUBSET Legs /\ revoked = {}
    /\ copyExact = TRUE /\ retainIndependent = TRUE /\ releaseExact = TRUE
    /\ wireExact = TRUE /\ relayAuthorized = TRUE

Available == mounted /\ connected
CanUse(ref) == Available /\ ref \in grants /\ ref.publisher = activation

Publish(publisher) ==
    /\ Available /\ Fresh # 0
    /\ (publisher = activation \/ Fault = "accept old publisher")
    /\ LET ref == Grant(Fresh, Fresh, publisher, epoch)
       IN /\ grants' = grants \cup {ref}
          /\ authorized' = authorized \cup {ref.token}
          /\ copies' = [copies EXCEPT !["original"] = ref]
    /\ issued' = Fresh
    /\ UNCHANGED <<activation, mounted, epoch, connected, holderLive, relayLegs,
                   revoked, copyExact, retainIndependent, releaseExact, wireExact,
                   relayAuthorized>>

Copy ==
    /\ copies["original"] # None
    /\ LET source == copies["original"]
           copy == IF Fault = "copy mints" /\ Fresh # 0 /\ CanUse(source)
                   THEN [source EXCEPT !.token = Fresh] ELSE source
       IN /\ copies' = [copies EXCEPT !["alias"] = copy]
          /\ copyExact' = (copy = source)
          /\ grants' = IF copy = source THEN grants ELSE grants \cup {copy}
          /\ issued' = IF copy = source THEN issued ELSE Fresh
    /\ UNCHANGED <<activation, mounted, epoch, connected, authorized, holderLive,
                   relayLegs, revoked, retainIndependent, releaseExact, wireExact,
                   relayAuthorized>>

Retain(place) ==
    /\ holderLive /\ CanUse(copies[place]) /\ Fresh # 0
    /\ LET source == copies[place]
           retained == IF Fault = "retain aliases" THEN source
                       ELSE [source EXCEPT !.token = Fresh]
       IN /\ grants' = grants \cup {retained}
          /\ authorized' = authorized \cup {retained.token}
          /\ copies' = [copies EXCEPT !["retained"] = retained]
          /\ retainIndependent' = (source.token # retained.token
                                    /\ source.object = retained.object)
    /\ issued' = Fresh
    /\ UNCHANGED <<activation, mounted, epoch, connected, holderLive, relayLegs,
                   revoked, copyExact, releaseExact, wireExact, relayAuthorized>>

Release(place) ==
    /\ CanUse(copies[place])
    /\ LET ref == copies[place]
           remaining == IF Fault = "release object"
                        THEN {g \in grants : g.object # ref.object}
                        ELSE grants \ {ref}
       IN /\ grants' = remaining
          /\ releaseExact' = (remaining = grants \ {ref})
    /\ UNCHANGED <<activation, mounted, epoch, connected, issued, authorized,
                   copies, holderLive, relayLegs, revoked, copyExact,
                   retainIndependent, wireExact, relayAuthorized>>

Revoke(place) ==
    \* The publisher may revoke its object using an already released grant.
    /\ Available /\ copies[place].publisher = activation
    /\ LET ref == copies[place]
           same == {g \in grants : g.object = ref.object
                                    /\ g.publisher = activation}
       IN /\ same # {}
          /\ grants' = IF Fault = "revoke one grant"
                       THEN grants \ {ref} ELSE grants \ same
          /\ revoked' = revoked \cup {ref.object}
    /\ UNCHANGED <<activation, mounted, epoch, connected, issued, authorized,
                   copies, holderLive, relayLegs, copyExact, retainIndependent,
                   releaseExact, wireExact, relayAuthorized>>

Unmount ==
    /\ mounted /\ mounted' = FALSE
    /\ grants' = IF Fault = "skip publisher cleanup" THEN grants
                 ELSE {g \in grants : g.publisher # activation}
    /\ UNCHANGED <<activation, epoch, connected, issued, authorized, copies,
                   holderLive, relayLegs, revoked, copyExact, retainIndependent,
                   releaseExact, wireExact, relayAuthorized>>

Remount ==
    /\ ~mounted /\ activation = 1
    /\ activation' = 2 /\ mounted' = TRUE
    /\ UNCHANGED <<epoch, connected, issued, authorized, grants, copies,
                   holderLive, relayLegs, revoked, copyExact, retainIndependent,
                   releaseExact, wireExact, relayAuthorized>>

HolderUnmount ==
    \* The holder loses its local handle. The service tracks publisher and
    \* link lifetime, so no implicit release is sent by consumer unload.
    /\ holderLive /\ holderLive' = FALSE
    /\ copies' = [copies EXCEPT !["retained"] = None]
    /\ UNCHANGED <<activation, mounted, epoch, connected, issued, authorized,
                   grants, relayLegs, revoked, copyExact, retainIndependent,
                   releaseExact, wireExact, relayAuthorized>>

Disconnect ==
    /\ connected /\ connected' = FALSE
    /\ grants' = IF Fault = "preserve old scope" THEN grants ELSE {}
    /\ UNCHANGED <<activation, mounted, epoch, issued, authorized, copies,
                   holderLive, relayLegs, revoked, copyExact, retainIndependent,
                   releaseExact, wireExact, relayAuthorized>>

Reconnect ==
    /\ ~connected /\ epoch = 1
    /\ epoch' = 2 /\ connected' = TRUE
    /\ grants' = IF Fault = "preserve old scope" THEN grants ELSE {}
    /\ UNCHANGED <<activation, mounted, issued, authorized, copies, holderLive,
                   relayLegs, revoked, copyExact, retainIndependent, releaseExact,
                   wireExact, relayAuthorized>>

Invoke(place) ==
    /\ CanUse(copies[place])
    /\ wireExact' = (copies[place].wire = epoch)
    /\ UNCHANGED <<activation, mounted, epoch, connected, issued, authorized,
                   grants, copies, holderLive, relayLegs, revoked, copyExact,
                   retainIndependent, releaseExact, relayAuthorized>>

Forward ==
    \* Forward a granted operation through a relay. Allocation by a
    \* successfully forwarded Retain happens at the origin via Retain.
    /\ CanUse(copies["original"])
    /\ (relayLegs = Legs \/ Fault = "open ordinary relay")
    /\ relayAuthorized' = (relayLegs = Legs)
    /\ UNCHANGED <<activation, mounted, epoch, connected, issued, authorized,
                   grants, copies, holderLive, relayLegs, revoked, copyExact,
                   retainIndependent, releaseExact, wireExact>>

WrongRelayAllocation ==
    /\ Fault = "relay allocates" /\ relayLegs # Legs /\ Available /\ Fresh # 0
    /\ grants' = grants \cup {Grant(Fresh, Fresh, activation, epoch)}
    /\ issued' = Fresh
    /\ UNCHANGED <<activation, mounted, epoch, connected, authorized, copies,
                   holderLive, relayLegs, revoked, copyExact, retainIndependent,
                   releaseExact, wireExact, relayAuthorized>>

Next ==
    \/ \E p \in 1..activation : Publish(p)
    \/ Copy \/ Unmount \/ Remount \/ HolderUnmount
    \/ Disconnect \/ Reconnect \/ Forward \/ WrongRelayAllocation
    \/ \E p \in Places : Retain(p) \/ Release(p) \/ Revoke(p) \/ Invoke(p)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ activation \in 1..2 /\ mounted \in BOOLEAN
    /\ epoch \in 1..2 /\ connected \in BOOLEAN /\ issued \in 0..3
    /\ authorized \subseteq 1..issued /\ grants \subseteq AllGrants
    /\ copies \in [Places -> (AllGrants \cup {None})]
    /\ holderLive \in BOOLEAN /\ relayLegs \subseteq Legs /\ revoked \subseteq Ids
    /\ <<copyExact, retainIndependent, releaseExact, wireExact, relayAuthorized>>
       \in BOOLEAN \X BOOLEAN \X BOOLEAN \X BOOLEAN \X BOOLEAN

CopyAliases == copyExact
IndependentRetain == retainIndependent
IndependentRelease == releaseExact
WholeObjectRevocation == \A g \in grants : g.object \notin revoked
PublisherRevocation == \A g \in grants : mounted /\ g.publisher = activation
HolderDrop == ~holderLive => copies["retained"] = None
LinkEpochAdmission == wireExact
RelayPermission == relayAuthorized
GrantProvenance == \A g \in grants : g.token \in authorized
=============================================================================
