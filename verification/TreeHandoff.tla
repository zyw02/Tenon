------------------------- MODULE TreeHandoff -----------------------------
EXTENDS Naturals

\* A parent switches to its next configuration. Its two descendants
\* may still have pending refreshes. A private host edit can be withdrawn,
\* but all work due to an already committed edit belongs to the kernel.
Children == {1,2}
VARIABLES executor, driver, phase, cancelled, root, updated, pending, started
v == <<executor,driver,phase,cancelled,root,updated,pending,started>>

Init ==
    /\ executor \in BOOLEAN /\ driver = "caller" /\ phase = "private"
    /\ cancelled = FALSE /\ root = 0 /\ updated = {}
    /\ pending = 0 /\ started = {}

Publish ==
    /\ driver = "caller" /\ phase = "private"
    /\ phase' = "refresh" /\ root' = 1
    /\ UNCHANGED <<executor,driver,cancelled,updated,pending,started>>

Begin ==
    /\ driver # "none" /\ phase = "refresh" /\ pending = 0
    /\ \E child \in Children \ updated :
          /\ pending' = child /\ started' = started \cup {child}
    /\ UNCHANGED <<executor,driver,phase,cancelled,root,updated>>

Finish ==
    /\ driver # "none" /\ phase = "refresh" /\ pending # 0
    /\ updated' = updated \cup {pending} /\ pending' = 0
    /\ IF updated' = Children THEN /\ phase' = "done" /\ driver' = "none"
       ELSE UNCHANGED <<phase,driver>>
    /\ UNCHANGED <<executor,cancelled,root,started>>

Cancel ==
    /\ driver = "caller" /\ ~cancelled
    /\ cancelled' = TRUE
    /\ IF phase = "private" THEN /\ phase' = "aborted" /\ driver' = "none"
       ELSE /\ phase' = "refresh"
            /\ driver' = IF executor THEN "executor" ELSE "none"
    /\ pending' = IF executor THEN pending ELSE 0
    /\ UNCHANGED <<executor,root,updated,started>>

\* Without an executor a stale child denies calls until the host resubmits.
Resume ==
    /\ driver = "none" /\ phase = "refresh" /\ ~executor
    /\ driver' = "caller"
    /\ UNCHANGED <<executor,phase,cancelled,root,updated,pending,started>>

Next == Publish \/ Begin \/ Finish \/ Cancel \/ Resume \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Publish) /\ WF_v(Begin) /\ WF_v(Finish)

TypeOK ==
    /\ driver \in {"caller","executor","none"} /\ root \in {0,1}
    /\ executor \in BOOLEAN /\ cancelled \in BOOLEAN
    /\ phase \in {"private","aborted","refresh","done"}
    /\ updated \subseteq started /\ started \subseteq Children
    /\ pending \in 0..2 /\ pending \notin updated

Authority ==
    /\ (root = 0 <=> phase \in {"private","aborted"})
    /\ (root = 0 => updated = {} /\ pending = 0)
    /\ (phase = "done" <=> updated = Children)
    /\ (driver = "executor" => root = 1 /\ cancelled /\ executor)
    /\ (executor /\ phase = "refresh" => driver # "none")
    /\ (executor /\ pending = 0 => started = updated)

PreserveJob == [][cancelled' # cancelled /\ executor =>
    pending' = pending /\ updated' = updated /\ root' = root]_v

NoDuplicateStart == [][executor /\ pending = 0 /\ pending' # 0 =>
    pending' \notin started]_v

NoPrivateReplay == [][phase = "aborted" => phase' = "aborted" /\ root' = 0]_v
Converges == (executor = TRUE) => <>[](phase = "done" \/ phase = "aborted")
=============================================================================
