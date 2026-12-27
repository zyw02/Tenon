-------------------------- MODULE AsyncAdmission ---------------------------
EXTENDS Naturals

\* One activation with six pending requests. Its typed services and listeners
\* share credits, including mixed methods and async Hooks. Shrinking the window
\* never evicts a running handler. A fixed product override is authoritative.
\* The model allows a larger probe after an earlier, completed expansion.
\* Timing evidence and the memory veto are abstracted as nondeterminism.
VARIABLES kind, cpu, cap, width, waiting, running, completed
v == <<kind,cpu,cap,width,waiting,running,completed>>
Min(a,b) == IF a < b THEN a ELSE b
Safe(k) == IF k \in {"async","mixed","listener","hook"} THEN 6 ELSE IF k = "limited" THEN 3 ELSE 1
Base(k,c,b) == Min(Safe(k), IF b = 0 THEN c ELSE b)
Initial == Base(kind,cpu,cap)
Init ==
    /\ kind \in {"async","limited","single","mixed","unknown","listener","hook","sync"}
    /\ cpu \in 1..2 /\ cap \in {0,1,4}
    /\ width = Initial
    /\ waiting = 6 /\ running = 0 /\ completed = 0
Admit ==
    /\ waiting > 0 /\ running < width
    /\ waiting' = waiting - 1 /\ running' = running + 1
    /\ UNCHANGED <<kind,cpu,cap,width,completed>>
Finish ==
    /\ running > 0
    /\ running' = running - 1 /\ completed' = completed + 1
    /\ IF running = 1 /\ waiting = 0
          THEN width' = Initial
          ELSE IF cap = 0 /\ running = width /\ waiting > 0
               THEN width' \in Initial..Min(
                    IF width >= 2 * Initial /\ completed + 1 >= 3 * Initial
                    THEN 4 * width ELSE 2 * width, Safe(kind))
               ELSE width' = width
    /\ UNCHANGED <<kind,cpu,cap,waiting>>
Next == Admit \/ Finish
Spec == Init /\ [][Next]_v /\ WF_v(Admit) /\ WF_v(Finish)
Serial == kind \in {"single","unknown","sync"} => width = 1
Configured == cap > 0 => width = Initial
DefaultWidth == kind \in {"async","mixed","listener","hook"} /\ cap = 0 /\ completed = 0 => width = cpu
Bound == /\ width \in Initial..Safe(kind)
         /\ running <= Safe(kind) /\ (cap > 0 => running <= cap)
Conservation == waiting + running + completed = 6
Drained == <>(completed = 6 /\ width = Initial)
===========================================================================
