-------------------------- MODULE AsyncAdmission ---------------------------
EXTENDS Naturals

\* One burst on a shared service, listener or Hook. A nonzero history models
\* a stable width confirmed before the previous drain and still fresh on this
\* instance and service. Absent, stale or vetoed history start cold. Timing and memory
\* evidence are nondeterministic. Include a longer cold burst for a second
\* successful expansion. A smaller window never evicts running handlers.
VARIABLES kind, cpu, cap, history, width, goal, prior, staging, samples, waiting, running, completed
v == <<kind,cpu,cap,history,width,goal,prior,staging,samples,waiting,running,completed>>
Min(a,b) == IF a < b THEN a ELSE b
Requests == IF kind = "async" /\ cpu = 1 /\ cap = 0 /\ history = 0 THEN 24 ELSE 6
Safe(k) == IF k \in {"async","mixed","listener","hook"} THEN Requests
           ELSE IF k = "limited" THEN 3 ELSE 1
Initial == Min(Safe(kind), IF cap = 0 THEN cpu ELSE cap)

Init ==
    /\ kind \in {"async","limited","single","mixed","unknown","listener","hook","sync"}
    /\ cpu \in 1..2 /\ cap \in {0,1,4}
    /\ history \in {0,2,4}
    /\ history = 0 \/ (cap = 0 /\ Initial < history /\ history <= Safe(kind))
    /\ width = Initial /\ prior = Initial /\ samples = 0
    /\ goal = IF history = 0 THEN Initial ELSE Min(2 * history, Safe(kind))
    /\ staging = (history > 0)
    /\ waiting = Requests /\ running = 0 /\ completed = 0

Admit ==
    /\ waiting > 0 /\ running < width
    /\ waiting' = waiting - 1 /\ running' = running + 1
    /\ UNCHANGED <<kind,cpu,cap,history,width,goal,prior,staging,samples,completed>>

\* A short first Pending releases one slot at saturation. Another admission
\* is necessary to reach saturation again. No queued waiter is needed.
Stage ==
    /\ staging /\ width < goal /\ running = width
    /\ width' = width + 1
    /\ staging' = (width' < goal)
    /\ UNCHANGED <<kind,cpu,cap,history,goal,prior,samples,waiting,running,completed>>

\* Every ordinary probe can double. A completed doubling can allow fourfold
\* growth, and a completed larger probe can allow up to eightfold growth.
Growth == IF width < 2 * prior THEN 2 ELSE IF goal > 2 * prior THEN 8 ELSE 4
Probe ==
    /\ samples + 1 = width
    /\ goal' \in Initial..Min(Growth * width, Safe(kind))
    /\ width' = Min(2 * width, goal')
    /\ staging' = (width' < goal')
    /\ prior' = Min(width, goal') /\ samples' = 0

Reset(w) ==
    /\ width' = w /\ goal' = w /\ prior' = w /\ samples' = 0 /\ staging' = FALSE
Rollback ==
    /\ goal > prior
    /\ Reset(prior)
Hold ==
    /\ staging' = FALSE
    /\ UNCHANGED <<width,goal,prior,samples>>
Sample ==
    /\ samples + 1 < width
    /\ samples' = samples + 1 /\ staging' = FALSE
    /\ UNCHANGED <<width,goal,prior>>

Finish ==
    /\ running > 0
    /\ running' = running - 1 /\ completed' = completed + 1
    /\ IF running = 1 /\ waiting = 0
          THEN Reset(Initial)
          ELSE IF cap = 0 /\ running = width /\ waiting > 0
               THEN Hold \/ Sample \/ Probe \/ Rollback
               ELSE Hold \/ Rollback
    /\ UNCHANGED <<kind,cpu,cap,history,waiting>>
Next == Admit \/ Stage \/ Finish
Spec == Init /\ [][Next]_v /\ WF_v(Admit) /\ WF_v(Finish)

Serial == kind \in {"single","unknown","sync"} => width = 1
Configured == cap > 0 => width = Initial /\ goal = Initial
DefaultWidth == kind \in {"async","mixed","listener","hook"} /\ cap = 0
                /\ completed = 0 /\ history = 0 => width = cpu /\ goal = cpu
WarmBound == history > 0 /\ completed = 0 => goal <= 2 * history
Bound == /\ prior \in Initial..width /\ width \in Initial..goal /\ goal <= Safe(kind)
         /\ running <= Safe(kind) /\ (cap > 0 => running <= cap)
Conservation == waiting + running + completed = Requests
Staged == [][(completed' = completed /\ width' > width) =>
             (staging /\ running = width /\ width' - width = 1 /\ goal' = goal)]_v
Stopped == [][(staging /\ completed' > completed) => staging' = FALSE]_v
Retreated == [][(Finish /\ Rollback) => (width' = prior /\ goal' = prior)]_v
Drained == <>(completed = Requests /\ width = Initial /\ goal = Initial)
===========================================================================
