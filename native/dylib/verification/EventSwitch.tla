------------------------ MODULE EventSwitch ------------------------
EXTENDS Naturals, FiniteSets

\* One mixed service/Hook provider, two revisions and bounded callers.
\* Enter models an admitted callback, not an enumerated, revocable snapshot.
\* A handler may call next once, veto, or be cancelled during the continuation.
CONSTANT Clients
C == 1..Clients
Versions == {1,2}

\* A second topic, unknown to the host at boot. Two incompatible shapes
\* stand for distinct version/mode/signature tuples. "unknown" is used by
\* emit-only declarations; an unphased receiver is a deliberate policy.
Shapes == {1,2}
Unknown == "unknown"
ReceivePolicies == {"unphased", "before", "after"}

VARIABLES phase, service, listener, mapped, job, optedIn, catalog, rejection
lifecycle == <<phase,service,listener,mapped,job>>
vars == <<lifecycle,optedIn,catalog,rejection>>

Init ==
  /\ phase = "old"
  /\ service = 1 /\ listener = 1 /\ mapped = {1}
  /\ job = [i \in C |-> [stage |-> "ready", owner |-> 0, executions |-> 0, reply |-> 0]]
  /\ optedIn \in BOOLEAN
  /\ catalog = [shape |-> 0, receive |-> Unknown]
  /\ rejection = "untried"

Prepare ==
  /\ phase = "old" /\ phase' = "staged"
  /\ mapped' = mapped \cup {2}
  /\ UNCHANGED <<service,listener,job>>

Commit ==
  /\ phase = "staged" /\ phase' = "new"
  /\ service' = 2 /\ listener' = 2
  /\ UNCHANGED <<mapped,job>>

Abort ==
  /\ phase = "staged" /\ phase' = "failed"
  /\ UNCHANGED <<service,listener,mapped,job>>

Withdraw ==
  /\ phase \in {"new","failed"} /\ phase' = "removed"
  /\ service' = 0 /\ listener' = 0
  /\ UNCHANGED <<mapped,job>>

Enter(i) ==
  /\ job[i].stage = "ready" /\ listener # 0
  /\ job' = [job EXCEPT ![i].stage = "hook", ![i].owner = listener]
  /\ UNCHANGED <<service,listener,phase,mapped>>

Continue(i) ==
  /\ job[i].stage = "hook" /\ job[i].executions = 0
  /\ job' = [job EXCEPT ![i].stage = "next", ![i].executions = @ + 1]
  /\ UNCHANGED <<service,listener,phase,mapped>>

Veto(i) ==
  /\ job[i].stage = "hook"
  /\ job' = [job EXCEPT ![i].stage = "denied"]
  /\ UNCHANGED <<service,listener,phase,mapped>>

Finish(i) ==
  /\ job[i].stage = "next"
  /\ job' = [job EXCEPT ![i].stage = "done", ![i].reply = job[i].owner]
  /\ UNCHANGED <<service,listener,phase,mapped>>

Cancel(i) ==
  /\ job[i].stage \in {"hook","next"}
  /\ job' = [job EXCEPT ![i].stage = "cancelled"]
  /\ UNCHANGED <<service,listener,phase,mapped>>

InUse(v) == \E i \in C : job[i].owner = v /\ job[i].stage \in {"hook","next"}

Unmap(v) ==
  /\ v \in mapped /\ v # service /\ ~(v=2 /\ phase="staged")
  /\ ~InUse(v)
  /\ mapped' = mapped \ {v}
  /\ UNCHANGED <<phase,service,listener,job>>

LifecycleStep ==
  /\ \/ Prepare \/ Commit \/ Abort \/ Withdraw
     \/ \E i \in C : Enter(i) \/ Continue(i) \/ Veto(i) \/ Finish(i) \/ Cancel(i)
     \/ \E v \in Versions : Unmap(v)
  /\ UNCHANGED <<optedIn,catalog,rejection>>

\* complete = FALSE models a batch with an otherwise valid declaration
\* followed by an invalid one. Observe one rejection to bound the trace;
\* a later valid admission is still possible.
Admit(shape, receive, complete) ==
  IF optedIn /\ complete /\ catalog.shape \in {0,shape}
     /\ (receive = Unknown \/ catalog.receive \in {Unknown,receive})
  THEN /\ catalog' = [shape |-> shape,
                     receive |-> IF receive = Unknown THEN catalog.receive ELSE receive]
       /\ UNCHANGED rejection
  ELSE /\ rejection = "untried"
       /\ UNCHANGED catalog
       /\ rejection' = IF catalog' = catalog THEN "preserved" ELSE "changed"

CatalogStep ==
  /\ \E shape \in Shapes, receive \in ReceivePolicies \cup {Unknown}, complete \in BOOLEAN :
       Admit(shape, receive, complete)
  /\ UNCHANGED <<lifecycle,optedIn>>

\* No new work after withdrawal. Cooperative jobs eventually finish or are
\* dropped, and the collector progresses independently of catalog admission.
Next == LifecycleStep \/ CatalogStep \/ (mapped = {} /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(LifecycleStep)

SingleRevision == service = listener
Published == service=0 \/ service \in mapped
Fallback == phase="failed" => service=1
Pinned == \A v \in Versions : InUse(v) => v \in mapped
SameReply == \A i \in C : job[i].stage="done" => job[i].reply=job[i].owner
Once == \A i \in C : job[i].executions <= 1
Refusal == \A i \in C : job[i].stage="denied" => job[i].executions=0
RequiresOptIn == catalog.shape # 0 => optedIn
RejectedKeepsCatalog == rejection # "changed"
CatalogSticky ==
  [][ /\ (catalog.shape # 0 => catalog'.shape = catalog.shape)
      /\ (catalog.receive # Unknown => catalog'.receive = catalog.receive)
    ]_vars
Released == <> (phase="removed" /\ mapped={})
====================================================================
