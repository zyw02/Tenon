--------------------------- MODULE SourceDeadline ---------------------------
EXTENDS Naturals
\* One pending source.next(after) call and one per-subscription permit.
\* Time advances in abstract ticks. Expiry takes effect when serviced, not
\* at a guaranteed wall-clock time. A detached file read may never return.
VARIABLES phase, now, due, work, jobs, admitted, late
v == <<phase, now, due, work, jobs, admitted, late>>
Limit == 3
Init == /\ phase = "poll" /\ now = 0 /\ due = Limit
        /\ work = "none" /\ jobs = 0 /\ admitted = TRUE /\ late = FALSE
Tick == /\ phase = "poll" /\ now <= Limit
        /\ now' = now + 1
        /\ UNCHANGED <<phase, due, work, jobs, admitted, late>>
Refresh == /\ phase = "poll" /\ work = "none" /\ now > 0 /\ now < due
           /\ due' = due
           /\ work' = "pin" /\ jobs' = jobs + 1
           /\ UNCHANGED <<phase, now, admitted, late>>
\* Polling a ready future may win over the timer in the same turn.
\* Recheck time explicitly before accepting either completion.
FinishPin == /\ work = "pin" /\ now < due
             /\ work' = "none" /\ jobs' = jobs - 1
             /\ admitted' \in BOOLEAN
             /\ late' = (late \/ now >= Limit)
             /\ UNCHANGED <<now, due, phase>>
Answer == /\ phase = "poll" /\ work = "none" /\ now < due
          /\ phase' = "done"
          /\ late' = (late \/ now >= Limit)
          /\ UNCHANGED <<now, due, work, jobs, admitted>>
Expire == /\ phase = "poll" /\ now >= due
          /\ phase' = "relist" /\ admitted' = FALSE
          /\ work' = IF work = "pin" THEN "orphan" ELSE "none"
          /\ UNCHANGED <<now, due, jobs, late>>
\* A blocking task can finish after its future was dropped. It only
\* releases the permit. No late result can be published.
Return == /\ work = "orphan" /\ work' = "none" /\ jobs' = jobs - 1
          /\ admitted' = admitted
          /\ UNCHANGED <<phase, now, due, late>>
Retry == /\ phase = "relist" /\ work = "none"
         /\ work' = "fresh" /\ jobs' = jobs + 1
         /\ UNCHANGED <<phase, now, due, admitted, late>>
\* Assume a healthy new listing and a successful fresh authorization.
Recover == /\ work = "fresh"
           /\ work' = "none" /\ jobs' = jobs - 1
           /\ phase' = "done" /\ admitted' = TRUE
           /\ UNCHANGED <<now, due, late>>
Next == Tick \/ Refresh \/ FinishPin \/ Answer \/ Expire \/ Return
        \/ Retry \/ Recover \/ (phase = "done" /\ UNCHANGED v)
Spec == Init /\ [][Next]_v /\ WF_v(Tick) /\ WF_v(Expire)
        /\ WF_v(Retry) /\ WF_v(Recover)
FixedBudget == due = Limit
NoLateApproval == ~late
Closed == phase # "relist" \/ ~admitted
Bounded == jobs \in 0..1
Terminates == <>(phase # "poll")
Restores == (<>[](work # "orphan")) => <>(phase = "done")
============================================================================
