---------------------------- MODULE RustUnload -------------------------------
EXTENDS Naturals, FiniteSets
CONSTANT Clients, AllowEscape, Shared
Ids == 1..Clients
\* A single old generation. Publish redirects subsequent admissions to an
\* independent new generation. Up to Clients old calls can finish or cancel.
VARIABLES published, sealed, calls, job, hooks, instance, tls, joined,
          status, attempts, gone, certified, escaped
life == <<job,hooks,instance,tls,joined>>
verdict == <<status,attempts,gone,certified>>
v == <<published,sealed,calls,life,verdict,escaped>>

Init ==
    /\ published = FALSE /\ sealed = FALSE /\ calls = [i \in Ids |-> "new"]
    /\ job = (IF Shared THEN "done" ELSE "running") /\ hooks = TRUE /\ instance = TRUE /\ tls = ~Shared /\ joined = FALSE
    /\ status = "wait" /\ attempts = 0 /\ gone = FALSE /\ certified = FALSE /\ escaped = FALSE

Using == {"admitted","poll","after"}
Drained == \A i \in Ids : calls[i] \in {"new","returned"}
Detached == \A i \in Ids : calls[i] \notin Using
Empty == Drained /\ job = "done" /\ ~hooks /\ ~instance
Finished == status \in {"released","blocked"}

Admit(i) ==
    /\ ~published /\ calls[i] = "new"
    /\ calls' = [calls EXCEPT ![i] = "admitted"]
    /\ UNCHANGED <<published,sealed,life,verdict,escaped>>
Publish ==
    /\ ~published /\ published' = TRUE
    /\ UNCHANGED <<sealed,calls,life,verdict,escaped>>
Service(i) ==
    /\ calls[i] \in {"admitted","poll","cancel","after"}
    /\ calls' = [calls EXCEPT ![i] =
        CASE @ = "admitted" -> "poll"
          [] @ = "poll" -> "after"
          [] OTHER -> "returned"]
    /\ UNCHANGED <<published,sealed,life,verdict,escaped>>
Cancel(i) ==
    \* The caller lets go immediately, but the abandoned Future may still
    \* execute in the owner. Service(i) must actually drop the future.
    /\ calls[i] = "poll" /\ calls' = [calls EXCEPT ![i] = "cancel"]
    /\ UNCHANGED <<published,sealed,life,verdict,escaped>>
Escape ==
    \* The real public reply type contains no callback or borrowed value.
    /\ AllowEscape /\ ~escaped /\ instance /\ escaped' = TRUE
    /\ \E i \in Ids : calls[i] = "poll"
    /\ UNCHANGED <<published,sealed,calls,life,verdict>>
Seal ==
    /\ published /\ Detached /\ ~sealed /\ sealed' = TRUE
    /\ UNCHANGED <<published,calls,life,verdict,escaped>>

Cleanup ==
    /\ sealed /\ Drained
    /\ \/ /\ job = "running" /\ job' = "exited"
          /\ UNCHANGED <<hooks,instance,tls,joined>>
       \/ /\ job = "exited" /\ job' = "done"
          /\ UNCHANGED <<hooks,instance,tls,joined>>
       \/ /\ job = "done" /\ hooks /\ hooks' = FALSE
          /\ UNCHANGED <<job,instance,tls,joined>>
       \/ /\ ~hooks /\ instance /\ instance' = FALSE
          /\ UNCHANGED <<job,hooks,tls,joined>>
       \/ /\ ~instance /\ tls /\ tls' = FALSE
          /\ UNCHANGED <<job,hooks,instance,joined>>
       \/ /\ ~instance /\ ~tls /\ ~joined /\ joined' = TRUE
          /\ UNCHANGED <<job,hooks,instance,tls>>
    /\ UNCHANGED <<published,sealed,calls,verdict,escaped>>

Permit ==
    /\ status = "wait" /\ sealed /\ joined /\ Empty
    /\ status' = "closing" /\ attempts' = attempts+1
    /\ UNCHANGED <<published,sealed,calls,life,gone,certified,escaped>>
Observe(ok,absent,known) ==
    /\ status = "closing"
    /\ gone' = absent
    /\ certified' = (ok /\ absent /\ known)
    /\ status' = IF certified' THEN "released" ELSE "blocked"
    /\ UNCHANGED <<published,sealed,calls,life,attempts,escaped>>
Deadline ==
    /\ sealed /\ ~Finished /\ status' = "blocked"
    /\ UNCHANGED <<published,sealed,calls,life,attempts,gone,certified,escaped>>
LateClose ==
    /\ status = "blocked" /\ attempts = 1 /\ ~gone /\ gone' = TRUE
    /\ UNCHANGED <<published,sealed,calls,life,status,attempts,certified,escaped>>

Advance == Publish \/ Seal \/ Cleanup \/ Permit
    \/ (\E i \in Ids : Service(i))
    \/ (\E ok,absent,known \in BOOLEAN : Observe(ok,absent,known))
Next == UNCHANGED v \/ Advance \/ Deadline \/ LateClose \/ Escape
    \/ (\E i \in Ids : Admit(i) \/ Cancel(i))
Spec == Init /\ [][Next]_v /\ WF_v(Advance)

NoReadmission == [][published => (\A i \in Ids : calls[i] = "new" => calls'[i] = "new")]_v
NoLostCall == sealed => published /\ Detached
NoEarlyDrop == (~hooks \/ ~instance) => sealed /\ Drained /\ job = "done"
JoinedAfterDrop == joined => ~instance /\ ~tls /\ job = "done"
NoDangling == attempts > 0 => sealed /\ Empty /\ joined /\ ~tls /\ ~escaped
OneClose == attempts <= 1
Evidence == (status = "released" <=> certified) /\ (certified => gone /\ attempts=1)
Sticky == [][Finished => status'=status /\ attempts'=attempts]_v
Settled == <>Finished
=============================================================================
