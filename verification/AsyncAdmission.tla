-------------------------- MODULE AsyncAdmission ---------------------------
EXTENDS Naturals

\* One burst on a shared service, listener or Hook. A nonzero history models
\* a stable width confirmed before the previous drain and still fresh on this
\* instance and service. Zero history includes a completed clock wave whose late
\* replies require fresh cold evidence. Timing and memory
\* evidence are nondeterministic. Include a longer cold burst for a second
\* successful expansion. A smaller window never evicts running handlers.
VARIABLES kind, cpu, cap, adaptive, history, width, goal, prior, staging, samples, waiting, running, completed,
          timerOnly, timerWait, timerGrants, votes, room
v == <<kind,cpu,cap,adaptive,history,width,goal,prior,staging,samples,waiting,running,completed,
       timerOnly,timerWait,timerGrants,votes,room>>
Min(a,b) == IF a < b THEN a ELSE b
Max(a,b) == IF a > b THEN a ELSE b
Requests == IF kind = "async" /\ cpu = 1 /\ cap = 0 /\ history = 0 THEN 24 ELSE 6
\* Exercise the 256x cold and 64x subsequent target bounds without offering
\* hundreds of requests. The longer 24-request scenario covers ordinary probes.
Ceiling == IF kind = "mixed" /\ cpu = 1 /\ cap = 0 /\ history = 0 THEN 257 ELSE Requests
Provider(k) == IF k \in {"async","mixed","listener","hook"} THEN Ceiling
           ELSE IF k = "limited" THEN 3 ELSE 1
Adjust == cap = 0 \/ adaptive
Safe(k) == IF adaptive THEN Min(cap, Provider(k)) ELSE Provider(k)
Initial == Min(Safe(kind), IF Adjust THEN cpu ELSE cap)
Cold == Adjust /\ history = 0 /\ completed = 0 /\ Requests = 6
\* Scale just the listener's first checkpoint down so six requests can
\* exhaust two successive tranches. The mixed case keeps the actual 256.
FirstLimit == IF kind = "listener" THEN 2 * cpu ELSE 256 * cpu

Init ==
    /\ kind \in {"async","limited","single","mixed","unknown","listener","hook","sync"}
    /\ cpu \in 1..2 /\ cap \in (IF kind = "listener" THEN {0,1,4,5} ELSE {0,1,4})
    \* Explicit adaptive budgets are checked at their lower and upper edges.
    /\ adaptive \in (IF cap > 0 /\ kind \in {"listener","limited"} THEN BOOLEAN ELSE {FALSE})
    /\ history \in {0,2,4}
    /\ history = 0 \/ (Adjust /\ Initial < history /\ history <= Safe(kind))
    /\ width = Initial /\ prior = Initial /\ samples = 0
    /\ goal = IF history = 0 THEN Initial ELSE Min(2 * history, Safe(kind))
    /\ staging = (history > 0)
    /\ timerOnly \in (IF staging THEN BOOLEAN ELSE {FALSE})
    /\ timerWait = FALSE /\ timerGrants = 0
    /\ votes = 0 /\ room = 0
    /\ waiting = Requests /\ running = 0 /\ completed = 0

Admit ==
    /\ waiting > 0 /\ running < width
    /\ waiting' = waiting - 1 /\ running' = running + 1
    \* Abstract the first finite wait of each distinct call. A vote requires
    \* a short poll, the same service and a similar remaining wait.
    /\ votes' \in (IF Cold /\ ~timerOnly THEN {votes, votes + 1} ELSE {votes})
    /\ UNCHANGED room
    \* Distinguish a finite wait observed by the host from an opaque Pending.
    /\ timerWait' \in (IF timerOnly /\ running' = width THEN BOOLEAN ELSE {FALSE})
    /\ UNCHANGED <<kind,cpu,cap,adaptive,history,width,goal,prior,staging,samples,completed,timerOnly,timerGrants>>

ColdProbe ==
    /\ Cold /\ ~timerOnly /\ running = width /\ votes = cpu
    \* room is the total width allowed by visible memory and CPU cost.
    \* No room, or a first completion during the check, gives no approval.
    /\ room' \in (IF Ceiling > Requests THEN {0, cpu + 1, Ceiling} ELSE 0..Ceiling)
    /\ goal' = Min(FirstLimit, Min(room', Safe(kind)))
    /\ goal' > width
    /\ staging' = TRUE /\ timerOnly' = TRUE /\ timerWait' = TRUE
    /\ UNCHANGED <<kind,cpu,cap,adaptive,history,width,prior,samples,waiting,running,completed,timerGrants,votes>>

\* A checkpoint is reached only after the prior goal has been issued.
\* Require the final timer vote and a fresh non-increasing resource ceiling.
\* An interrupted check is represented by Finish or the absence of renewal.
Renew ==
    /\ adaptive /\ Cold /\ timerOnly /\ ~staging /\ width = goal
    /\ running = goal /\ timerWait /\ goal < room
    /\ room' \in 0..room
    /\ goal' = Min(2 * width, Min(Safe(kind), room'))
    /\ goal' > width /\ staging' = TRUE
    /\ UNCHANGED <<kind,cpu,cap,adaptive,history,width,prior,samples,waiting,running,completed,
                   timerOnly,timerWait,timerGrants,votes>>

\* A short first Pending releases one slot at saturation. Another admission
\* is necessary to reach saturation again. No queued waiter is needed.
Stage ==
    /\ staging /\ width < goal /\ running = width
    /\ (~timerOnly \/ timerWait)
    /\ timerWait' = FALSE
    /\ timerGrants' = IF timerOnly THEN timerGrants + 1 ELSE timerGrants
    /\ width' = width + 1
    /\ staging' = (width' < goal)
    /\ UNCHANGED <<kind,cpu,cap,adaptive,history,goal,prior,samples,waiting,running,completed,timerOnly,votes,room>>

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
    /\ votes' = 0 /\ room' = 0
    /\ IF running = 1 /\ waiting = 0
          THEN Reset(Initial)
          ELSE IF Adjust /\ running = width /\ waiting > 0
               THEN Hold \/ Sample \/ Probe \/ Rollback \/ TimerRollback
               ELSE Hold \/ Rollback \/ TimerRollback
    /\ UNCHANGED <<kind,cpu,cap,adaptive,history,waiting>>
Next == Admit \/ ColdProbe \/ Renew \/ Stage \/ Finish
Spec == Init /\ [][Next]_v /\ WF_v(Admit) /\ WF_v(Finish)

Serial == kind \in {"single","unknown","sync"} => width = 1
Configured == ~Adjust => width = Initial /\ goal = Initial
Budget == adaptive => (cap > 0 /\ goal <= cap /\ width <= cap /\ running <= cap /\
          (history = 0 /\ completed = 0 /\ ~timerOnly => width <= cpu))
DefaultWidth == kind \in {"async","mixed","listener","hook"} /\ cap = 0
                /\ completed = 0 /\ history = 0 /\ ~timerOnly => width = cpu /\ goal = cpu
ColdBound == history = 0 /\ completed = 0 /\ timerOnly =>
             (Adjust /\ votes = cpu /\ goal <= room /\
              (width < FirstLimit => goal <= FirstLimit))
Rechecked == [][(completed = 0 /\ completed' = 0 /\ history = 0 /\ timerOnly /\ goal' > goal) =>
                (adaptive /\ width = goal /\ running = width /\ timerWait /\ room' <= room /\
                 goal' <= 2 * width /\ goal' <= room')]_v
WarmBound == history > 0 /\ completed = 0 => goal <= 2 * history
Bound == /\ prior \in Initial..width /\ width \in Initial..goal /\ goal <= Safe(kind)
         /\ running <= Safe(kind) /\ (cap > 0 => running <= cap)
Conservation == waiting + running + completed = Requests
Staged == [][(completed' = completed /\ width' > width) =>
             (staging /\ running = width /\ width' - width = 1 /\ goal' = goal)]_v
TimerCredit == [][(timerOnly /\ completed' = completed /\ width' > width) => timerWait]_v
\* Only Finish can increase completed. TimerBound limits a new Probe on
\* that transition to 64 times the previous width. ColdBound and Rechecked
\* cover the first cold goal and each subsequent check before a reply.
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
