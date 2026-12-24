----------------------- MODULE ComposedLifecycle --------------------------
EXTENDS Naturals

\* Follow a provider and a second independent contributor (slot zero) from
\* planning through a child grant, a pinned call, replacement and cleanup.
\* The visible cuts are successful tree updates. ManagedAssembly checks
\* intermediate parent / child publications. Faults are in FailureRecovery.
CONSTANT MaxEpoch
Owners == 1..MaxEpoch
Options == {0,1,2}
Depth == 2
Plan == [epoch: Owners, service: Options, isolated: BOOLEAN]
Grant == [owner: 0..MaxEpoch, serial: 0..MaxEpoch]
Empty == [owner |-> 0, serial |-> 0]

VARIABLES target, head, draft, owner, grant, handle, invalid, call, effects
v == <<target,head,draft,owner,grant,handle,invalid,call,effects>>

Init ==
    /\ head = [epoch |-> 1, service |-> 1, isolated |-> FALSE]
    /\ target = head /\ draft = head
    /\ owner = 1 /\ grant = [owner |-> 1, serial |-> 1]
    /\ handle = Empty /\ invalid = FALSE /\ call = Empty
    /\ effects = [i \in 0..MaxEpoch |-> IF i <= 1 THEN Depth ELSE 0]

Select ==
    /\ target.epoch < MaxEpoch
    /\ \E service \in Options, cut \in BOOLEAN:
        target' = [epoch |-> target.epoch + 1, service |-> service, isolated |-> cut]
    /\ UNCHANGED <<head,draft,owner,grant,handle,invalid,call,effects>>

Prepare ==
    /\ draft.epoch < target.epoch
    /\ draft' = target
    /\ UNCHANGED <<target,head,owner,grant,handle,invalid,call,effects>>

\* The specification remembers the interruption independently of the handle
\* algorithm. Re-enabling access to a still-running provider must not revive it.
NextOwner == IF draft.service = 0 THEN 0
             ELSE IF draft.service = head.service THEN owner ELSE draft.epoch
Continuous == ~draft.isolated /\ ~head.isolated /\ head.service = draft.service
NextGrant == IF draft.isolated \/ NextOwner = 0 THEN Empty
             ELSE IF Continuous THEN grant ELSE [owner |-> NextOwner, serial |-> draft.epoch]

Publish ==
    /\ draft.epoch = target.epoch /\ head.epoch < draft.epoch
    /\ head' = draft /\ owner' = NextOwner /\ grant' = NextGrant
    /\ invalid' = (invalid \/ (handle # Empty /\ ~Continuous))
    /\ effects' = IF NextOwner # 0 /\ NextOwner # owner
                  THEN [effects EXCEPT ![NextOwner] = Depth] ELSE effects
    /\ UNCHANGED <<target,draft,handle,call>>

Lookup ==
    /\ grant # Empty /\ handle = Empty
    /\ handle' = grant /\ invalid' = FALSE
    /\ UNCHANGED <<target,head,draft,owner,grant,call,effects>>

Forget ==
    /\ handle # Empty /\ handle' = Empty /\ invalid' = FALSE
    /\ UNCHANGED <<target,head,draft,owner,grant,call,effects>>

Admit ==
    /\ call = Empty /\ handle # Empty /\ handle = grant
    /\ call' = handle
    /\ UNCHANGED <<target,head,draft,owner,grant,handle,invalid,effects>>

Finish ==
    /\ call # Empty /\ call' = Empty
    /\ UNCHANGED <<target,head,draft,owner,grant,handle,invalid,effects>>

Clean(i) ==
    /\ i # owner /\ i # call.owner /\ effects[i] > 0
    /\ effects' = [effects EXCEPT ![i] = @ - 1]
    /\ UNCHANGED <<target,head,draft,owner,grant,handle,invalid,call>>

Next == Select \/ Prepare \/ Publish \/ Lookup \/ Forget \/ Admit \/ Finish
        \/ (\E i \in Owners: Clean(i)) \/ UNCHANGED v

Spec == Init /\ [][Next]_v /\ WF_v(Prepare) /\ WF_v(Publish) /\ WF_v(Finish)
        /\ \A i \in Owners: WF_v(Clean(i))

TypeOK ==
    /\ head \in Plan /\ draft \in Plan /\ target \in Plan
    /\ head.epoch <= draft.epoch /\ draft.epoch <= target.epoch
    /\ owner \in 0..head.epoch /\ invalid \in BOOLEAN
    /\ handle \in Grant /\ call \in Grant /\ grant \in Grant
    /\ effects \in [0..MaxEpoch -> 0..Depth]

Coherent ==
    /\ (head.service = 0 <=> owner = 0)
    /\ (head.epoch = target.epoch => head = target)
    /\ (grant = Empty <=> head.isolated \/ owner = 0)
    /\ (grant # Empty => grant.owner = owner /\ grant.serial > 0)
    /\ (invalid => handle # grant)

ProtectedEffects ==
    /\ effects[0] = Depth
    /\ effects[owner] = Depth
    /\ effects[call.owner] = Depth

CurrentAdmission ==
    [][call' # Empty /\ call = Empty =>
         ~invalid /\ ~head.isolated /\ call'.owner = owner /\ call' = grant]_v

CurrentPublication ==
    [][head' # head => head' = target /\ head'.epoch > head.epoch]_v

Pinned == [][call # Empty /\ call' # Empty => call' = call]_v

Cleanup ==
    [][\A i \in Owners: effects'[i] < effects[i] =>
        /\ effects'[i] + 1 = effects[i] /\ owner # i /\ call.owner # i
        /\ \A j \in (0..MaxEpoch) \ {i}: effects'[j] = effects[j]]_v

Converged == <>[](head = target /\ \A i \in Owners: i = owner \/ effects[i] = 0)
=============================================================================
