------------------------ MODULE FailureRecovery ----------------------------
EXTENDS Naturals

\* A critical task may fail while asynchronous health checks or preparations
\* are outstanding. A failed instance fences every already-issued check.
CONSTANTS MaxChecks, MaxFaults
Providers == {1,2}
VARIABLES issued, applied, barrier, healthy, failed, faults, candidate, active
v == <<issued,applied,barrier,healthy,failed,faults,candidate,active>>
Epoch == applied + faults
Usable == healthy \ failed
Pick == IF 1 \in Usable THEN 1 ELSE IF 2 \in Usable THEN 2 ELSE 0
None == [stamp |-> 0, choice |-> 0]
NextView == [stamp |-> Epoch, choice |-> Pick]

Init ==
    /\ issued = 0 /\ applied = 0 /\ barrier = 0
    /\ healthy = Providers /\ failed = {} /\ faults = 0
    /\ active = 1 /\ candidate = None

Issue ==
    /\ issued < MaxChecks /\ issued' = issued + 1
    /\ UNCHANGED <<applied,barrier,healthy,failed,faults,candidate,active>>

Report(i,ok) ==
    /\ i \in 1..issued
    /\ IF i > applied
       THEN /\ applied' = i /\ healthy' = ok /\ failed' = {}
            /\ active' = IF active \in ok THEN active ELSE 0
       ELSE UNCHANGED <<applied,healthy,failed,active>>
    /\ UNCHANGED <<issued,barrier,faults,candidate>>

Fail ==
    /\ active # 0 /\ faults < MaxFaults
    /\ failed' = failed \cup {active} /\ active' = 0
    /\ faults' = faults + 1 /\ applied' = issued /\ barrier' = issued
    /\ UNCHANGED <<issued,healthy,candidate>>

Start ==
    /\ active # Pick /\ candidate = None
    /\ candidate' = NextView
    /\ UNCHANGED <<issued,applied,barrier,healthy,failed,faults,active>>

Finish ==
    /\ candidate # None
    /\ active' = IF candidate.stamp = Epoch THEN candidate.choice ELSE active
    /\ candidate' = None
    /\ UNCHANGED <<issued,applied,barrier,healthy,failed,faults>>

Next == Issue \/ Fail \/ (\E i \in 1..issued, ok \in SUBSET Providers : Report(i,ok))
        \/ Start \/ Finish \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Start) /\ WF_v(Finish)

TypeOK ==
    /\ issued \in 0..MaxChecks /\ applied \in 0..issued /\ barrier \in 0..issued
    /\ healthy \subseteq Providers /\ failed \subseteq Providers /\ faults \in 0..MaxFaults
    /\ candidate \in [stamp : 0..(MaxChecks+MaxFaults), choice : 0..2] /\ active \in 0..2

FailureFence == barrier <= applied
NoReentry == active = 0 \/ active \in Usable
NoAttemptOnFailed == candidate # None /\ candidate.stamp = Epoch => candidate.choice = Pick
ReenableAfterNewCheck == [][failed \ failed' # {} => applied' > barrier]_v
EventualChoice == <>[](active = Pick /\ candidate = None)
StandbyRecovers == (<>[](1 \notin Usable /\ 2 \in Usable)) => <>[](active = 2)
=============================================================================
