------------------------- MODULE RetirementWake ----------------------------
EXTENDS Naturals

\* The last call or task drives a cleanup poll. An async completion can race
\* with handoff of a parked operation, including a wake from inside poll.
CONSTANT Depth, MaxCancellations
Holders == {"call", "task", "child", "candidate"}
VARIABLES held, driver, job, ready, notified, remaining, cancellations
v == <<held, driver, job, ready, notified, remaining, cancellations>>

Init ==
    /\ cancellations = 0
    /\ held \in SUBSET Holders /\ driver = IF held = {} THEN "enter" ELSE "idle"
    /\ job = "new" /\ remaining = Depth /\ ready = FALSE /\ notified = FALSE

Release ==
    /\ UNCHANGED cancellations
    /\ held # {}
    /\ \E h \in held : held' = held \ {h}
    /\ driver' = IF held' = {} THEN "enter" ELSE driver
    /\ UNCHANGED <<job,ready,notified,remaining>>

\* A notified driver already owns the polling bit while its submission
\* is queued. A discarded submission also enters through the drop guard.
Dispatch ==
    /\ driver = "enter" /\ driver' \in {"run","drop"}
    /\ UNCHANGED <<held,job,ready,notified,remaining,cancellations>>

Enter ==
    /\ UNCHANGED cancellations
    /\ driver \in {"run","drop"} /\ job \in {"new","parked"}
    /\ driver' = "poll" /\ job' = "claimed"
    /\ UNCHANGED <<held,ready,notified,remaining>>

Notify ==
    /\ UNCHANGED cancellations
    /\ held = {} /\ job # "complete"
    /\ ready' = TRUE
    /\ IF driver = "idle"
       THEN /\ driver' = "enter" /\ notified' = FALSE
       ELSE /\ driver' = driver /\ notified' = TRUE
    /\ UNCHANGED <<held,job,remaining>>

Park ==
    /\ UNCHANGED cancellations
    /\ driver = "poll" /\ ~ready
    /\ job' = "parked" /\ driver' = "handoff"
    /\ UNCHANGED <<held,ready,notified,remaining>>

Advance ==
    /\ UNCHANGED cancellations
    /\ driver = "poll" /\ ready /\ remaining > 0
    /\ remaining' = remaining - 1 /\ ready' = FALSE
    /\ IF remaining = 1
       THEN /\ job' = "complete" /\ driver' = "handoff"
       ELSE UNCHANGED <<job,driver>>
    /\ UNCHANGED <<held,notified>>

Handoff ==
    /\ UNCHANGED cancellations
    /\ driver = "handoff"
    /\ driver' = IF notified /\ job # "complete" THEN "enter" ELSE "idle"
    /\ notified' = FALSE
    /\ UNCHANGED <<held,job,ready,remaining>>

\* Dropping the outer waiter must first return the pending future, then
\* schedule a replacement poll. The old waiter might never be woken again.
Cancel ==
    /\ driver = "poll" /\ cancellations < MaxCancellations
    /\ cancellations' = cancellations + 1
    /\ job' = "parked" /\ driver' = "enter" /\ notified' = FALSE
    /\ UNCHANGED <<held,ready,remaining>>

Next ==
    \/ Cancel
    \/ Release \/ Dispatch \/ Enter \/ Notify \/ Park \/ Advance \/ Handoff
    \/ UNCHANGED v
Spec == Init /\ [][Next]_v
    /\ WF_v(Release) /\ WF_v(Dispatch) /\ WF_v(Enter) /\ WF_v(Notify) /\ WF_v(Park)
    /\ WF_v(Advance) /\ WF_v(Handoff)

TypeOK ==
    /\ cancellations \in 0..MaxCancellations
    /\ held \subseteq Holders /\ driver \in {"idle","enter","run","drop","poll","handoff"}
    /\ job \in {"new","claimed","parked","complete"}
    /\ remaining \in 0..Depth /\ ready \in BOOLEAN /\ notified \in BOOLEAN

Ownership ==
    /\ (held # {} => job = "new" /\ remaining = Depth /\ driver = "idle")
    /\ (job = "claimed" <=> driver = "poll")
    /\ (job = "complete" <=> remaining = 0)
    /\ (notified => driver # "idle")

NoLostNotification ==
    job = "parked" /\ ready => driver \in {"enter","run","drop"} \/ (driver = "handoff" /\ notified)

Ordered == [][remaining' # remaining =>
    remaining' + 1 = remaining /\ job = "claimed" /\ held = {} /\ ready]_v
Rescheduled == [][cancellations' # cancellations =>
    job' = "parked" /\ driver' = "enter" /\ remaining' = remaining /\ ready' = ready]_v
Finished == <>[](driver = "idle" /\ job = "complete" /\ remaining = 0)
=============================================================================
