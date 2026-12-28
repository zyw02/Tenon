-------------------------- MODULE AsyncAdmission ---------------------------
EXTENDS Naturals

\* One burst on a shared service, listener or Hook. A nonzero history models
\* a stable width confirmed before the previous drain and still fresh on this
\* instance and service. Absent, stale or vetoed history start cold. Timing and memory
\* evidence are nondeterministic. Include a longer cold burst for a second
\* successful expansion. A smaller window never evicts running handlers.
VARIABLES kind, cpu, cap, history, width, goal, prior, staging, samples, waiting, running, completed,
          timerOnly, timerWait, timerGrants
v == <<kind,cpu,cap,history,width,goal,prior,staging,samples,waiting,running,completed,
       timerOnly,timerWait,timerGrants>>
Min(a,b) == IF a < b THEN a ELSE b
Max(a,b) == IF a > b THEN a ELSE b
Requests == IF kind = "async" /\ cpu = 1 /\ cap = 0 /\ history = 0 THEN 24 ELSE 6
\* A provider can allow more calls than are offered. Exercise the 64x target
\* at width one without expanding the entire request population to 65.
Ceiling == IF kind = "mixed" /\ cpu = 1 /\ cap = 0 /\ history = 0 THEN 65 ELSE Requests
Safe(k) == IF k \in {"async","mixed","listener","hook"} THEN Ceiling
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
    /\ timerOnly \in (IF staging THEN BOOLEAN ELSE {FALSE})
    /\ timerWait = FALSE /\ timerGrants = 0
    /\ waiting = Requests /\ running = 0 /\ completed = 0

Admit ==
    /\ waiting > 0 /\ running < width
    /\ waiting' = waiting - 1 /\ running' = running + 1
    \* Distinguish a finite wait observed by the host from an opaque Pending.
    /\ timerWait' \in (IF timerOnly /\ running' = width THEN BOOLEAN ELSE {FALSE})
    /\ UNCHANGED <<kind,cpu,cap,history,width,goal,prior,staging,samples,completed,timerOnly,timerGrants>>

\* A short first Pending releases one slot at saturation. Another admission
\* is necessary to reach saturation again. No queued waiter is needed.
Stage ==
    /\ staging /\ width < goal /\ running = width
    /\ (~timerOnly \/ timerWait)
    /\ timerWait' = FALSE
    /\ timerGrants' = IF timerOnly THEN timerGrants + 1 ELSE timerGrants
    /\ width' = width + 1
    /\ staging' = (width' < goal)
    /\ UNCHANGED <<kind,cpu,cap,history,goal,prior,samples,waiting,running,completed,timerOnly>>

\* Every ordinary probe can double. A completed doubling can allow fourfold
\* growth, and a completed larger probe can allow up to eightfold growth.
Growth == IF width < 2 * prior THEN 2 ELSE IF goal > 2 * prior THEN 8 ELSE 4
Probe ==
    /\ samples + 1 = width
    \* A complete qualifying window of light timer waits is abstracted as
    \* a choice here. The longer 24-request run covers ordinary probes only.
    /\ timerOnly' \in (IF Requests = 6 THEN BOOLEAN ELSE {FALSE})
    /\ goal' \in Initial..Min((IF timerOnly' THEN 64 ELSE Growth) * width, Safe(kind))
    /\ width' = Min(2 * width, goal')
    /\ staging' = (width' < goal')
    /\ timerOnly' => staging'
    /\ timerGrants' = 0
    /\ prior' = Min(width, goal') /\ samples' = 0

Reset(w) ==
    /\ width' = w /\ goal' = w /\ prior' = w /\ samples' = 0 /\ staging' = FALSE
    /\ timerOnly' = FALSE /\ timerGrants' = 0
Rollback ==
    /\ goal > prior
    /\ Reset(prior)
\* Only a quick first refusal can retain credits granted by Stage.
\* Neither the initial doubling nor the goal counts as a timer grant.
TimerRollback ==
    /\ timerOnly /\ goal > prior /\ timerGrants > 1
    /\ Reset(Max(prior, Min(timerGrants, width \div 2)))
Hold ==
    /\ staging' = FALSE
    /\ timerOnly' = FALSE /\ timerGrants' = 0
    /\ UNCHANGED <<width,goal,prior,samples>>
Sample ==
    /\ samples + 1 < width
    /\ samples' = samples + 1 /\ staging' = FALSE
    /\ timerOnly' = FALSE /\ timerGrants' = 0
    /\ UNCHANGED <<width,goal,prior>>

Finish ==
    /\ running > 0
    /\ running' = running - 1 /\ completed' = completed + 1
    /\ timerWait' = FALSE
    /\ IF running = 1 /\ waiting = 0
          THEN Reset(Initial)
          ELSE IF cap = 0 /\ running = width /\ waiting > 0
               THEN Hold \/ Sample \/ Probe \/ Rollback \/ TimerRollback
               ELSE Hold \/ Rollback \/ TimerRollback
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
TimerCredit == [][(timerOnly /\ completed' = completed /\ width' > width) => timerWait]_v
TimerBound == [][(completed' > completed /\ width' > width /\ goal' > Growth * width) =>
                 (timerOnly' /\ samples + 1 = width /\ goal' <= 64 * width)]_v
Stopped == [][(staging /\ completed' > completed /\ staging') =>
              (samples + 1 = width /\ prior' = width /\ width' > width)]_v
Retreated == [][(Finish /\ Rollback) => (width' = prior /\ goal' = prior)]_v
TimerRetreated == [][(Finish /\ TimerRollback) =>
                    (timerOnly /\ prior <= width' /\ width' <= width /\ goal' = width' /\ prior' = width'
                     /\ (width' = prior \/ (width' <= timerGrants /\ 2 * width' <= width)))]_v
Drained == <>(completed = Requests /\ width = Initial /\ goal = Initial)
===========================================================================
