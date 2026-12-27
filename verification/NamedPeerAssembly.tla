-------------------------- MODULE NamedPeerAssembly ---------------------------
EXTENDS Naturals

\* Two named peers with independent incarnations, one detachable plugin,
\* one locally approved routing companion, and one protected alias.
\* An epoch denotes a particular authenticated port and wire. A pin models
\* admitted work, which may delay physical cleanup after closing admissions.
\* Complete preparation, final admission and registry publication have an
\* order. Admission wins if it precedes loss of the wire's permission. The
\* resulting local row then follows normal withdrawal, even if the wire was
\* lost before publication. A ready receipt still needs a current wire.
CONSTANT Fault
VARIABLES latest, wires, posted, queued, candidate, resident, components,
          callable, pin, retiredPin, receipt, cleanupExact, pinPreserved,
          approval, approvalExact, withdrawn, publicationClean

vars == <<latest, wires, posted, queued, candidate, resident, components,
          callable, pin, retiredPin, receipt, cleanupExact, pinPreserved,
          approval, approvalExact, withdrawn, publicationClean>>

gate == <<withdrawn, callable>>
history == <<cleanupExact, pinPreserved, approvalExact, publicationClean>>

Peers == 1..2
Owner == 1
Epochs == 1..2
ProfileAlias == "worker"
Aliases == {ProfileAlias, "protected", "unknown"}
Rows == {"plugin", "gateway"}
NoRows == {}
Request(peer, epoch, alias, local) ==
    [peer |-> peer, epoch |-> epoch, alias |-> alias, local |-> local]
Requests == [peer : Peers, epoch : Epochs, alias : Aliases, local : BOOLEAN]
None == Request(0, 0, "", FALSE)
LocalSelection == Request(0, 0, ProfileAlias, TRUE)

Init ==
    /\ latest = [p \in Peers |-> 0]
    /\ wires = [p \in Peers |-> 0]
    /\ posted = 0 /\ queued = None /\ candidate = None /\ resident = None
    /\ components = NoRows /\ callable = FALSE /\ pin = FALSE /\ retiredPin = FALSE
    /\ receipt = "none" /\ cleanupExact = TRUE /\ pinPreserved = TRUE
    /\ approval = "none" /\ approvalExact = TRUE /\ withdrawn = TRUE
    /\ publicationClean = TRUE

Current(req) == req.peer \in Peers /\ wires[req.peer] = req.epoch
LocallyAllowed(req) ==
    req.peer = Owner /\ req.alias = ProfileAlias /\ req.local

Connect(p) ==
    /\ wires[p] = 0 /\ latest[p] < 2
    /\ (p # Owner \/ (resident = None /\ approval = "none")
        \/ Fault = "reuse before cleanup")
    /\ latest' = [latest EXCEPT ![p] = @ + 1]
    /\ wires' = [wires EXCEPT ![p] = latest[p] + 1]
    /\ UNCHANGED <<posted, queued, candidate, resident, components, gate,
                   pin, retiredPin, receipt, approval, history>>

PostProfile ==
    \* The immutable outbound Profile intent is projected after each hello
    \* and catalog. It survives a transport reset, unlike wire and serials.
    /\ wires[Owner] # 0 /\ posted < wires[Owner] /\ queued = None
    /\ (Fault # "forget start on reconnect" \/ wires[Owner] = 1)
    /\ posted' = wires[Owner]
    /\ queued' = Request(Owner, wires[Owner], ProfileAlias, TRUE)
    /\ UNCHANGED <<latest, wires, candidate, resident, components, gate,
                   pin, retiredPin, receipt, approval, history>>

Receive(p, alias, local) ==
    /\ wires[p] # 0 /\ queued = None
    /\ queued' = Request(p, wires[p], alias, local)
    /\ UNCHANGED <<latest, wires, posted, candidate, resident, components, gate,
                   pin, retiredPin, receipt, approval, history>>

LocalSelect ==
    /\ candidate = None
    /\ candidate' = IF Fault = "allow local selection" THEN LocalSelection ELSE None
    /\ receipt' = "rejected"
    /\ UNCHANGED <<latest, wires, posted, queued, resident, components, gate,
                   pin, retiredPin, approval, history>>

Decode ==
    /\ queued # None /\ candidate = None
    /\ LET authorized ==
                /\ Current(queued)
                /\ (queued.peer = Owner \/ Fault = "trust alias")
                /\ (queued.alias = ProfileAlias
                    \/ (Fault = "allow protected role" /\ queued.alias = "protected"))
                /\ (queued.local \/ Fault = "accept remote config")
       IN /\ candidate' = IF authorized /\ queued # resident THEN queued ELSE None
          /\ receipt' =
                 IF ~authorized THEN "rejected"
                 ELSE IF queued # resident THEN "none"
                 ELSE IF components = Rows THEN "ready" ELSE "waiting"
    /\ queued' = None
    /\ UNCHANGED <<latest, wires, posted, resident, components, gate,
                   pin, retiredPin, approval, history>>

FinishStartup(result) ==
    /\ candidate # None /\ approval = "none"
    /\ LET current == Current(candidate)
           ready == current \/ Fault = "skip commit recheck"
           accepted == ready /\ (result # "failed" \/ Fault = "expose rejected partial")
       IN /\ approval' = IF accepted THEN result ELSE "none"
          /\ approvalExact' = IF accepted THEN current ELSE approvalExact
          /\ receipt' = IF accepted THEN "none" ELSE "rejected"
          /\ candidate' = IF accepted THEN candidate ELSE None
    /\ UNCHANGED <<latest, wires, posted, queued, resident, components, gate,
                   pin, retiredPin, cleanupExact, pinPreserved, publicationClean>>

Publish ==
    /\ approval # "none"
    /\ resident' = candidate
    /\ components' = IF approval = "ok" THEN Rows ELSE {"plugin"}
    /\ publicationClean' = (approval # "failed")
    /\ callable' = TRUE /\ withdrawn' = FALSE
    /\ receipt' =
           IF ~Current(candidate) THEN "none"
           ELSE IF approval = "failed" THEN "rejected"
           ELSE IF approval = "ok" \/ Fault = "ignore companion" THEN "ready"
           ELSE "waiting"
    /\ candidate' = None /\ approval' = "none"
    /\ UNCHANGED <<latest, wires, posted, queued, pin, retiredPin,
                   cleanupExact, pinPreserved, approvalExact>>

DependenciesReady ==
    \* The kernel may complete a waiting deployment without a new Desired.
    /\ resident # None /\ Current(resident) /\ receipt = "waiting"
    /\ components' = Rows /\ receipt' = "ready"
    /\ UNCHANGED <<latest, wires, posted, queued, candidate, resident, gate,
                   pin, retiredPin, approval, history>>

Disconnect(p) ==
    /\ wires[p] # 0
    /\ wires' = [wires EXCEPT ![p] = 0]
    /\ receipt' = IF p = Owner THEN "none" ELSE receipt
    /\ UNCHANGED <<latest, posted, queued, candidate, resident,
                   components, gate, pin, retiredPin, approval, history>>

WithdrawGate ==
    /\ resident # None /\ ~Current(resident) /\ ~withdrawn
    /\ Fault # "skip withdrawal"
    /\ withdrawn' = TRUE /\ callable' = (Fault = "leave gate open")
    /\ UNCHANGED <<latest, wires, posted, queued, candidate, resident, components,
                   pin, retiredPin, receipt, approval, history>>

Admit ==
    /\ callable /\ ~pin /\ pin' = TRUE
    /\ UNCHANGED <<latest, wires, posted, queued, candidate, resident, components,
                   gate, retiredPin, receipt, approval, history>>

FinishCall ==
    /\ pin /\ pin' = FALSE
    /\ UNCHANGED <<latest, wires, posted, queued, candidate, resident, components,
                   gate, retiredPin, receipt, approval, history>>

FinishRetired ==
    /\ retiredPin /\ retiredPin' = FALSE
    /\ UNCHANGED <<latest, wires, posted, queued, candidate, resident, components,
                   gate, pin, receipt, approval, history>>

Detach(e) ==
    \* The logical target can omit a closed epoch before its pending work
    \* finishes if there is a retirement slot. Admission stays closed when
    \* an earlier generation pins the last slot.
    /\ resident # None
    /\ (~pin \/ ~retiredPin \/ Fault = "drop pinned work")
    /\ (withdrawn \/ Fault = "stale cleanup")
    /\ e \in 1..latest[Owner] /\ e # wires[Owner]
    /\ (resident.epoch = e \/ Fault = "stale cleanup")
    /\ cleanupExact' = (resident.epoch = e)
    /\ resident' = None /\ components' = NoRows /\ callable' = FALSE /\ withdrawn' = TRUE
    /\ pin' = FALSE
    /\ retiredPin' = IF Fault = "drop pinned work" THEN FALSE ELSE (retiredPin \/ pin)
    /\ pinPreserved' = (~(retiredPin \/ pin) \/ retiredPin')
    /\ UNCHANGED <<latest, wires, posted, queued, candidate, receipt, approval,
                   approvalExact, publicationClean>>

ClearDesired ==
    \* An empty accepted desired set withdraws this same epoch's row. The
    \* Profile startup intent remains available on the next connection.
    /\ (Current(resident) \/ Current(candidate))
    /\ ~pin /\ queued = None /\ approval = "none"
    /\ resident' = None /\ components' = NoRows /\ callable' = FALSE /\ withdrawn' = TRUE
    /\ receipt' = "none" /\ candidate' = None
    /\ UNCHANGED <<latest, wires, posted, queued, pin, retiredPin, approval, history>>

Next ==
    \/ \E p \in Peers : Connect(p) \/ Disconnect(p)
    \/ \E p \in Peers, a \in Aliases, local \in BOOLEAN : Receive(p, a, local)
    \/ \E r \in {"ok", "waiting", "failed"} : FinishStartup(r)
    \/ \E e \in Epochs : Detach(e)
    \/ PostProfile \/ Decode \/ Admit \/ FinishCall \/ FinishRetired
    \/ ClearDesired \/ LocalSelect \/ Publish \/ DependenciesReady \/ WithdrawGate

Spec == Init /\ [][Next]_vars /\ SF_vars(PostProfile) /\ WF_vars(WithdrawGate)

TypeOK ==
    /\ latest \in [Peers -> 0..2] /\ wires \in [Peers -> 0..2]
    /\ posted \in 0..2
    /\ queued \in Requests \cup {None}
    /\ candidate \in Requests \cup {None, LocalSelection}
    /\ resident \in Requests \cup {None}
    /\ components \subseteq Rows
    /\ <<callable, pin, retiredPin, cleanupExact, pinPreserved>>
       \in BOOLEAN \X BOOLEAN \X BOOLEAN \X BOOLEAN \X BOOLEAN
    /\ <<approvalExact, withdrawn, publicationClean>> \in BOOLEAN \X BOOLEAN \X BOOLEAN
    /\ approval \in {"none", "ok", "waiting", "failed"}
    /\ receipt \in {"none", "waiting", "rejected", "ready"}

HostAuthority ==
    \A req \in {candidate, resident} \ {None} : LocallyAllowed(req)
CurrentAdmission == approvalExact /\ (withdrawn => ~callable)
WholeAssembly == publicationClean /\ (resident = None => components = NoRows)
                 /\ (receipt = "ready" => components = Rows)
ResourceReuse == resident # None /\ wires[Owner] # 0 => resident.epoch = wires[Owner]
PinnedWork == (pin => resident # None) /\ pinPreserved
ExactCleanup == cleanupExact
ReadyAssembly == receipt = "ready" => callable /\ components = Rows
RestoreIntent ==
    (<>[](wires[Owner] # 0) /\ []<>(queued = None))
    => <>[](posted = wires[Owner])
RetireAdmission == (<>[](wires[Owner] = 0)) => <>[]~callable
=============================================================================
