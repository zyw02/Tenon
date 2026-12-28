-------------------------- MODULE RemoteBindings --------------------------
EXTENDS Naturals
\* Two Bridges each propose a distinct instance for one initially empty key.
\* Linearizable storage, no rollback, no external writers. Between the read
\* and the CAS, the key, an inventory or the deployment guard may change.
\* No deletes: vacancy and unsealed inventory are their initial versions.
VARIABLES pending, owner, first, sealed, count, marker, reply, unsafe
vars == <<pending, owner, first, sealed, count, marker, reply, unsafe>>
W == {1,2}
Init ==
    /\ pending = {} /\ owner = 0 /\ first = 0 /\ sealed = {}
    /\ count = [w \in W |-> 0] /\ marker = TRUE /\ reply = 0 /\ unsafe = {}
Read(w) ==
    /\ marker /\ owner = 0 /\ w \notin sealed
    /\ pending' = pending \cup {w}
    /\ UNCHANGED <<owner, first, sealed, count, marker, reply, unsafe>>
Seal(w) ==
    /\ marker /\ sealed' = sealed \cup {w}
    /\ UNCHANGED <<pending, owner, first, count, marker, reply, unsafe>>
DropMarker ==
    /\ marker' = FALSE
    /\ UNCHANGED <<pending, owner, first, sealed, count, reply, unsafe>>
Commit(w, lost) ==
    /\ w \in pending
    /\ owner = 0 \* key CAS
    /\ w \notin sealed \* inventory CAS
    /\ marker = TRUE \* server-side guard
    /\ pending' = pending \ {w}
    /\ owner' = w /\ first' = IF first = 0 THEN w ELSE first
    /\ count' = [count EXCEPT ![w] = @ + 1]
    /\ reply' = IF lost THEN 0 ELSE w
    /\ unsafe' = (IF marker THEN {} ELSE {"guard"})
                \cup (IF w \in sealed THEN {"seal"} ELSE {})
                \cup (IF lost /\ reply' # 0 THEN {"reply"} ELSE {})
    /\ UNCHANGED <<sealed, marker>>
\* A failed comparison may only observe the committed binding. An uncertain
\* response is not acknowledged. A subsequent lookup can observe the winner.
ReadBack(w) ==
    /\ marker /\ owner # 0 /\ w \in pending
    /\ reply' = owner
    /\ pending' = pending \ {w}
    /\ UNCHANGED <<owner, first, sealed, count, marker, unsafe>>
Next == DropMarker \/ \E w \in W: Read(w) \/ Seal(w) \/ ReadBack(w)
                         \/ (\E lost \in BOOLEAN: Commit(w,lost))
Spec == Init /\ [][Next]_vars
Unique == owner = first
Guarded == "guard" \notin unsafe
RespectsSeal == "seal" \notin unsafe
Confirmed == (reply = 0 \/ reply = owner) /\ "reply" \notin unsafe
Accurate == \A w \in W: count[w] = IF owner = w THEN 1 ELSE 0
===========================================================================
