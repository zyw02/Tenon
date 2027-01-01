----------------------------- MODULE CallDeadline -----------------------------
EXTENDS Integers
\* One asynchronous hop. Time advances between reservation, quota retry,
\* invocation and acknowledgement. Infinity exceeds the entire horizon.
Infinity == 5
VARIABLES parent, cap, submitted, now, due, phase, retried, started,
          permit, ticket, result, expiries, withdrawn
v == <<parent, cap, submitted, now, due, phase, retried, started,
       permit, ticket, result, expiries, withdrawn>>
origin == <<parent, cap, submitted>>
NextDeadline(at) == IF cap = Infinity \/ parent <= at + cap THEN parent ELSE at + cap
Pending == result = "pending"
Init ==
    /\ parent \in {1, 3, Infinity} /\ cap \in {1, 2, Infinity}
    /\ submitted \in 0..1 /\ now = submitted /\ due = NextDeadline(submitted)
    /\ phase = "queue" /\ retried = FALSE /\ started = -1
    /\ permit = FALSE /\ ticket = (due # Infinity)
    /\ result = "pending" /\ expiries = 0 /\ withdrawn = FALSE

Tick ==
    /\ (Pending \/ phase \in {"unlink", "return"}) /\ now < 4 /\ now' = now + 1
    /\ UNCHANGED <<origin, due, phase, retried, started, permit, ticket, result, expiries, withdrawn>>
Reserve ==
    /\ Pending /\ phase = "queue" /\ phase' = "reserved" /\ permit' = TRUE
    /\ UNCHANGED <<origin, now, retried, started, due, ticket, result, expiries, withdrawn>>
Quota ==
    /\ phase = "reserved" /\ ~retried /\ now < due
    /\ phase' = "quota" /\ permit' = FALSE /\ retried' = TRUE
    /\ UNCHANGED <<origin, now, started, due, ticket, result, expiries, withdrawn>>
Retry ==
    /\ phase = "quota" /\ phase' = "queue" /\ due' = due
    /\ UNCHANGED <<origin, now, retried, started, permit, ticket, result, expiries, withdrawn>>
Enter ==
    /\ phase = "reserved" /\ now < due
    /\ phase' = "working" /\ started' = now
    /\ UNCHANGED <<origin, now, retried, due, permit, ticket, result, expiries, withdrawn>>

\* Settle the operation once. Queue teardown may be delayed beyond the
\* deadline. A reserved slot stays charged until the queue node is unlinked.
\* Active work must first be dropped or confirm its actual exit.
Finish(outcome) ==
    /\ Pending
    /\ result' = IF outcome = "cancelled" /\ phase \in {"queue", "reserved"}
                 THEN "withdrawn" ELSE outcome
    /\ withdrawn' = (result' = "withdrawn") /\ ticket' = FALSE
    /\ expiries' = IF outcome = "expired" THEN 1 ELSE 0
    /\ phase' = CASE phase = "queue" -> "unlink"
                  [] phase = "reserved" -> "return"
                  [] phase = "working" /\ outcome # "ok" -> "stopping"
                  [] OTHER -> "done"
    /\ permit' = (phase' \in {"return", "stopping"})
    /\ UNCHANGED <<origin, now, retried, due, started>>
Reply == phase = "working" /\ now < due /\ Finish("ok")
Expire == now >= due /\ Finish("expired")
Cancel == now < due /\ Finish("cancelled")
Unlink ==
    /\ phase \in {"unlink", "return"} /\ phase' = "done" /\ permit' = FALSE
    /\ withdrawn' = withdrawn
    /\ UNCHANGED <<origin, now, retried, due, started, ticket, result, expiries>>
Exit ==
    /\ phase = "stopping" /\ phase' = "done" /\ permit' = FALSE
    /\ UNCHANGED <<origin, now, retried, due, started, ticket, result, expiries, withdrawn>>
Progress == Reserve \/ Quota \/ Retry \/ Enter \/ Reply \/ Expire
Next == Tick \/ Progress \/ Cancel \/ Unlink \/ Exit
Spec == Init /\ [][Next]_v /\ WF_v(Progress) /\ WF_v(Unlink) /\ WF_v(Exit)
FixedBudget == due = NextDeadline(submitted) /\ due <= parent /\ due <= submitted + cap
SafeEntry == started < due
NoLateSuccess == result = "ok" => now < due
OneExpiry == expiries = (IF result = "expired" THEN 1 ELSE 0)
OneWithdrawal == withdrawn = (result = "withdrawn")
NoStaleTicket == ticket = (Pending /\ due # Infinity)
OwnsCredit == permit = (phase \in {"reserved", "working", "stopping", "return"})
Drained == <>(phase = "done" /\ ~ticket /\ ~permit)
=============================================================================
