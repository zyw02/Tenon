---------------------------- MODULE InstanceWatch ----------------------------
EXTENDS Naturals, Sequences
\* One authorized pool and one waiting invocation. Subscribe before the
\* read. A publication may arrive during sampling. Silence may change
\* reachability without any publication. A new load alone is not a change.
VARIABLES phase, now, announced, taken, pending, sample, reply, armed, held, authorized,
          cursor, first, resynced
v == <<phase, now, announced, taken, pending, sample, reply, armed, held, authorized,
       cursor, first, resynced>>
Views == <<"ready", "connecting", "draining", "unconfirmed", "deferred", "absent", "ready">>
CursorMiss == cursor # "legacy" /\ (cursor # "current" \/ sample # 1)
Waiting == phase = "wait"
Terminal == phase \in {"done", "cancelled"}
Init ==
    /\ phase = "begin" /\ now = 1 /\ announced = 0 /\ taken = 0
    /\ pending = FALSE /\ sample = 1 /\ reply = "none"
    /\ armed = FALSE /\ held = FALSE /\ authorized = TRUE
    /\ cursor \in {"current", "legacy", "foreign", "stale"}
    /\ first = TRUE /\ resynced = FALSE
\* A changed advertisement is only a hint; it does not edit the result.
Advance ==
    /\ ~Terminal /\ now < Len(Views) /\ now' \in (now+1)..Len(Views)
    /\ LET notify == Views[now'] # "unconfirmed" IN
       /\ announced' = IF notify THEN now' ELSE announced
       /\ pending' = (pending \/ notify)
    /\ UNCHANGED <<phase, taken, sample, reply, armed, held, authorized,
                   cursor, first, resynced>>
Begin ==
    /\ (phase = "begin" \/ (Waiting /\ (pending \/ ~armed))) /\ authorized
    /\ phase' = "read" /\ taken' = announced /\ pending' = FALSE
    /\ sample' = now /\ held' = TRUE /\ armed' = FALSE
    /\ UNCHANGED <<now, announced, reply, authorized, cursor, first, resynced>>
\* Intermediate probes may have used the 50ms cache. Model the next
\* fresh comparison. Never consume a hint newer than the read.
Compare ==
    /\ phase = "read" /\ authorized
    /\ LET changed == Views[sample] # "ready" \/ CursorMiss IN
       /\ phase' = IF changed THEN "done" ELSE "wait"
       /\ reply' = IF changed THEN Views[sample] ELSE "none"
       /\ armed' = ~changed /\ held' = ~changed
    /\ pending' = pending
    /\ resynced' = (first /\ CursorMiss)
    /\ first' = FALSE
    /\ UNCHANGED <<now, announced, taken, sample, authorized, cursor>>
Timer ==
    /\ Waiting /\ ~pending /\ armed /\ armed' = FALSE
    /\ UNCHANGED <<phase, now, announced, taken, pending, sample, reply, held, authorized,
                   cursor, first, resynced>>
Revoke ==
    /\ ~Terminal /\ authorized /\ authorized' = FALSE
    /\ UNCHANGED <<phase, now, announced, taken, pending, sample, reply, armed, held,
                   cursor, first, resynced>>
Cancel ==
    /\ ~Terminal /\ phase' = "cancelled" /\ held' = FALSE /\ armed' = FALSE
    /\ UNCHANGED <<now, announced, taken, pending, sample, reply, authorized,
                   cursor, first, resynced>>
Next == Advance \/ Begin \/ Compare \/ Timer \/ Revoke \/ Cancel
Spec == Init /\ [][Next]_v /\ WF_v(Begin) /\ WF_v(Compare) /\ WF_v(Timer)
        /\ WF_v((~authorized) /\ Cancel)
NoLostWake == (Waiting /\ announced > taken) => pending
Authorized == phase = "done" => authorized
Exact == reply = IF phase = "done" THEN Views[sample] ELSE "none"
Different == phase = "done" => reply # "ready" \/ CursorMiss
ScopedWait == Waiting => ~CursorMiss
ForeignResynced == phase = "done" /\ cursor \in {"foreign", "stale"} => resynced
Demand == held = (phase \in {"read", "wait"})
Progress == (<>[](Views[now] # "ready" \/ ~authorized
                    \/ (cursor # "legacy" /\ (cursor # "current" \/ now > 1))))
               => <>Terminal
=============================================================================
