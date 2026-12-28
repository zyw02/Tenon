---------------------- MODULE ReferenceReservations ----------------------
EXTENDS Naturals, FiniteSets

\* One publisher and a bounded registry shared by active grants and pending
\* tokens. Time advances independently of requests. Expired entries may remain
\* stored until the next allocation under pressure; they have no rights.
\* Capacity can be reused, while issued identifiers abstract fresh tokens.
CONSTANT Fault
VARIABLES now, wire, online, issued, rows, active, pending, cancelled, checks

vars == <<now, wire, online, issued, rows, active, pending, cancelled, checks>>

Tokens == 1..4
Wires == 1..2
Ticks == 0..2
Capacity == 3
Checks == {"use", "claim", "retry", "release", "capacity"}

Row(source, object, epoch, expires) ==
    [source |-> source, object |-> object, epoch |-> epoch, expires |-> expires]

NextToken == issued + 1
CanUse(token) == online /\ token \in active /\ rows[token].epoch = wire
Unexpired(token) == now < rows[token].expires
Eligible(token) ==
    /\ token \in pending /\ rows[token].epoch = wire /\ Unexpired(token)
    /\ CanUse(rows[token].source)

Init ==
    /\ now = 0 /\ wire = 1 /\ online = TRUE /\ issued = 0
    /\ rows = [t \in Tokens |-> Row(0, 0, 0, 0)]
    /\ active = {} /\ pending = {} /\ cancelled = {}
    /\ checks = [c \in Checks |-> TRUE]

Allocate(source) ==
    \* 0 is a new publisher-owned object. A nonzero source is a reserve
    \* request and must already be usable, including when itself retained.
    /\ online /\ NextToken \in Tokens
    /\ source = 0 \/ CanUse(source)
    /\ LET eligible == {t \in pending : Eligible(t)}
           stored == IF Cardinality(active) + Cardinality(pending) >= Capacity
                         /\ Fault # "keep expired at capacity"
                     THEN eligible ELSE pending
           room == Cardinality(active) + Cardinality(stored) < Capacity
           row == IF source = 0 THEN Row(0, NextToken, wire, 0)
                  ELSE Row(source, rows[source].object, wire, now + 1)
       IN /\ issued' = IF room THEN NextToken ELSE issued
          /\ rows' = IF room THEN [rows EXCEPT ![NextToken] = row] ELSE rows
          /\ active' = IF room /\ source = 0 THEN active \cup {NextToken} ELSE active
          /\ pending' = IF room /\ source # 0 THEN stored \cup {NextToken} ELSE stored
          /\ checks' = [checks EXCEPT
                !["capacity"] = (room = (Cardinality(active) + Cardinality(eligible) < Capacity))]
    /\ UNCHANGED <<now, wire, online, cancelled>>

Claim(token) ==
    /\ online /\ token \in pending /\ rows[token].epoch = wire
    /\ Unexpired(token) \/ Fault = "claim expired token"
    /\ CanUse(rows[token].source) \/ Fault = "claim after source release"
    /\ active' = active \cup {token}
    /\ pending' = pending \ {token}
    /\ checks' = [checks EXCEPT !["claim"] = Eligible(token)]
    /\ UNCHANGED <<now, wire, online, issued, rows, cancelled>>

RetryClaim(token) ==
    \* A successful claim may be retried at any time while that exact grant
    \* remains active, even if its source was released or its deadline passed.
    /\ CanUse(token) /\ rows[token].source # 0
    /\ LET repeatOK == Fault # "retry needs source" \/ CanUse(rows[token].source)
           duplicate == Fault = "retry allocates grant" /\ NextToken \in Tokens
                        /\ Cardinality(active) + Cardinality(pending) < Capacity
       IN /\ issued' = IF duplicate THEN NextToken ELSE issued
          /\ rows' = IF duplicate THEN [rows EXCEPT ![NextToken] = rows[token]] ELSE rows
          /\ active' = IF duplicate THEN active \cup {NextToken} ELSE active
          /\ checks' = [checks EXCEPT !["retry"] = (repeatOK /\ active' = active)]
    /\ UNCHANGED <<now, wire, online, pending, cancelled>>

Cancel(token) ==
    \* Release may also cancel a still-stored expired token, as long as its
    \* exact source remains available at the publishing endpoint.
    /\ token \in pending /\ CanUse(rows[token].source)
    /\ pending' = IF Fault = "cancel leaves reservation" THEN pending ELSE pending \ {token}
    /\ cancelled' = cancelled \cup {token}
    /\ UNCHANGED <<now, wire, online, issued, rows, active, checks>>

Withdraw(token, wholeObject) ==
    /\ CanUse(token)
    /\ LET exact == IF wholeObject
                   THEN {t \in active : rows[t].object # rows[token].object}
                   ELSE active \ {token}
       IN /\ active' = IF ~wholeObject /\ Fault = "release also drops claimed grants"
                       THEN {t \in exact : rows[t].source # token} ELSE exact
          /\ pending' = {t \in pending : Unexpired(t) /\ (rows[t].source \in active'
               \/ (~wholeObject /\ Fault = "claim after source release" /\ rows[t].source = token))}
          /\ checks' = [checks EXCEPT !["release"] = (active' = exact)]
    /\ UNCHANGED <<now, wire, online, issued, rows, cancelled>>

Use(token) ==
    /\ CanUse(token) \/ (Fault = "use pending token" /\ Eligible(token))
    /\ checks' = [checks EXCEPT !["use"] = CanUse(token)]
    /\ UNCHANGED <<now, wire, online, issued, rows, active, pending, cancelled>>

Disconnect ==
    /\ online /\ online' = FALSE
    /\ active' = IF Fault = "keep old active grants" THEN active ELSE {}
    /\ pending' = IF Fault = "keep old reservations" THEN pending ELSE {}
    /\ UNCHANGED <<now, wire, issued, rows, cancelled, checks>>

Reconnect ==
    /\ ~online /\ wire = 1 /\ wire' = 2 /\ online' = TRUE
    /\ active' = {} /\ pending' = {}
    /\ UNCHANGED <<now, issued, rows, cancelled, checks>>

Tick ==
    /\ now < 2 /\ now' = now + 1
    /\ UNCHANGED <<wire, online, issued, rows, active, pending, cancelled, checks>>

Next ==
    \/ Tick \/ Disconnect \/ Reconnect
    \/ \E s \in Tokens \cup {0} : Allocate(s)
    \/ \E t \in Tokens : Claim(t) \/ RetryClaim(t) \/ Cancel(t)
                         \/ Withdraw(t, FALSE) \/ Withdraw(t, TRUE) \/ Use(t)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ now \in Ticks /\ wire \in Wires /\ online \in BOOLEAN
    /\ issued \in 0..4 /\ active \cup pending \cup cancelled \subseteq 1..issued
    /\ rows \in [Tokens -> [source : Tokens \cup {0}, object : Tokens \cup {0},
                            epoch : Wires \cup {0}, expires : 0..3]]
    /\ checks \in [Checks -> BOOLEAN]

OnlyActiveCanInvoke == checks["use"]
ClaimRequiresLiveSource == checks["claim"]
ClaimIsIdempotent == checks["retry"]
CancellationIsFinal == cancelled \intersect (active \cup pending) = {}
IndependentClaimedGrant == checks["release"]
ReclaimsExpiredCapacity == checks["capacity"]
WithinCapacity == active \intersect pending = {} /\ Cardinality(active \cup pending) <= Capacity
WireBound ==
    /\ ~online => active \cup pending = {}
    /\ \A t \in active \cup pending : rows[t].epoch = wire
=============================================================================
