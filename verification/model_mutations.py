"""Each broken transition must produce the expected TLC violation, not a crash."""

from pathlib import Path
from hashlib import sha256
import shutil
import sys
import tempfile

from evidence import Report

CASES = [
    ("AsyncAdmission", r'k \in {"async","mixed","listener","hook"}', r'k \in {"async","mixed","listener","hook","single"}', "Serial is violated"),
    ("AsyncAdmission", r'k \in {"async","mixed","listener","hook"}', r'k \in {"async","listener","hook"}', "DefaultWidth is violated"),
    ("AsyncAdmission", r'k \in {"async","mixed","listener","hook"}', r'k \in {"async","mixed"}', "DefaultWidth is violated"),
    ("AsyncAdmission", 'IF cap = 0 /\\ running = width', 'IF running = width', "Configured is violated"),
    ("AsyncAdmission", "THEN Reset(Initial)", "THEN Reset(width)", "Temporal properties were violated"),
    ("AsyncAdmission", "Min(2 * history, Safe(kind))", "Safe(kind)", "WarmBound is violated"),
    ("AsyncAdmission", "/\\ width' = width + 1", "/\\ width' = goal", "Staged is violated"),
    ("AsyncAdmission", "Hold ==\n    /\\ staging' = FALSE", "Hold ==\n    /\\ staging' = staging", "Stopped is violated"),
    ("AsyncAdmission", "Reset(prior)", "Reset(width)", "Retreated is violated"),
    ("AsyncAdmission", r"(~timerOnly \/ timerWait)", "TRUE", "TimerCredit is violated"),
    ("AsyncAdmission", "THEN 64 ELSE Growth", "THEN 65 ELSE Growth", "TimerBound is violated"),
    ("AsyncAdmission", r"Min(timerGrants, width \div 2)", "timerGrants", "TimerRetreated is violated"),
    ("AsyncAdmission", r"running = width /\ votes = cpu", "running = width", "ColdBound is violated"),
    ("AsyncAdmission", "Min(256 * cpu,", "Min(257 * cpu,", "ColdBound is violated"),
    ("AsyncAdmission", "Min(room', Safe(kind))", "Safe(kind)", "ColdBound is violated"),
    ("SenderBackpressure", "Cardinality(buffered) < capacity", "Cardinality(buffered) <= capacity", "Bound is violated"),
    ("SenderBackpressure", "IF busy THEN active \\ {i} ELSE active", "active", "Conservation is violated"),
    ("SenderBackpressure", "IF busy THEN @ ELSE @+1", "@+1", "ExactlyOnce is violated"),
    ("SenderBackpressure", "WF_v(Retry(i))", "TRUE", "Temporal properties were violated"),
    ("SlotReplacement", r'phase = "idle" /\ owner = slot', 'phase = "idle"', "Authorized is violated"),
    ("SlotReplacement", "phase' = \"prepared\" /\\ pinned' = FALSE", 'phase\' = "prepared" /\\ pinned\' = TRUE', "Pinned is violated"),
    ("SlotReplacement", r'phase = "prepared" /\ slot = 1', 'phase = "prepared"', "Current is violated"),
    ("SlotReplacement", r'phase = "prepared" /\ slot = 1 /\ revision = 1', r'phase = "prepared" /\ slot = 1', "Current is violated"),
    ("SlotReplacement", r'phase = "prepared" /\ slot = 1 /\ revision = 1 /\ ready', r'phase = "prepared" /\ slot = 1 /\ revision = 1', "Current is violated"),
    ("SlotReplacement", "WF_v(Publish \\/ Reject)", "TRUE", "Temporal properties were violated"),
    ("ImageImports", 'phase = "prepared"\n    /\\ published', 'phase = "starting"\n    /\\ published', "Publication is violated"),
    ("ImageImports", r"(retired # 1 \/ ~inFlight)", "TRUE", "NoOldUsers is violated"),
    ("ImageImports", "IF handedOff THEN retired ELSE 0", "retired", "RollbackLocal is violated"),
    ("ImageImports", "IF handedOff THEN retired ELSE 0", "IF handedOff THEN published ELSE 0", "OriginalImports is violated"),
    ("ImageImports", r'phase = "cleaning" /\ ~useHeld', 'phase = "cleaning"', "Borrowed is violated"),
    ("ImageImports", r'phase = "drained" /\ phase', r'phase \in {"drained","quarantined"} /\ phase', "SafeRelease is violated"),
    ("ImageImports", "SF_v(Finish)", "TRUE", "Temporal properties were violated"),
    ("ImageBranches", r"held = 1 /\ head = 1 /\ ~reserved", r"held = 1 /\ head = 1", "Exclusive is violated"),
    ("ImageBranches", r"held = 1 /\ head = 1 /\ ~reserved", r"held = 1 /\ ~reserved", r"(NoStale|Complete) is violated"),
    ("ImageBranches", r'reserved /\ candidate = "simple"', "reserved", "Complete is violated"),
    ("ImageBranches", r"head = 2 /\ held = 0 /\ (~local \/ undone)", r"head = 2 /\ held = 0", "Pinned is violated"),
    ("ImageBranches", r"WF_v(Dispose)", "TRUE", "Temporal properties were violated"),
    ("LinkSuspend", r"phase # 1 /\ hello = phase", "phase # 1", "NoStale is violated"),
    ("LinkSuspend", "active' = Absent", "active' = active", "Withdrawn is violated"),
    ("LinkSuspend", "UNCHANGED <<hello,sibling,stale>>", r"sibling' = FALSE /\ UNCHANGED <<hello,stale>>", "Sibling is violated"),
    ("LinkSuspend", "WF_v(Resume)", "TRUE", "Temporal properties were violated"),
    ("InboxOrder", "/\\ delivered >= before", "/\\ delivered >= 0", "Ordered is violated"),
    ("InboxOrder", 'THEN "cancelled" ELSE outcome', 'THEN "pending" ELSE outcome', "Revoked is violated"),
    ("InboxOrder", r"/\ accepted > 0 /\ ~callback", r"/\ delivered > 0 /\ ~callback", "Temporal properties were violated"),
    ("ListenerMesh", r"Allowed == ingress \cap egress \cap up", r"Allowed == egress \cap up", "Authorized is violated"),
    ("ListenerMesh", r"IF 1 \in Allowed THEN {1} ELSE Allowed", "Allowed", "Unique is violated"),
    ("ListenerMesh", r"WF_v(Reconcile)", "TRUE", "Temporal properties were violated"),
    ("RuntimeRestore", "desired' = desired", "desired' = 3", "Configured is violated"),
    ("RuntimeRestore", "actual' = desired", "actual' = 1", "Configured is violated"),
    ("RuntimeRestore", r"/\ saved = generation", r"/\ saved > 0", "NoStale is violated"),
    ("RuntimeRestore", "WF_v(Restart)", "TRUE", "Temporal properties were violated"),
    ("GrantDrain", r'phase # "removed" /\ ~held', r'phase # "removed"', "NoRevival is violated"),
    ("GrantDrain", "dependent' = FALSE", "dependent' = TRUE", "NoRevival is violated"),
    ("GrantDrain", "UNCHANGED <<sibling, pinned, seen>>",
     r"sibling' = FALSE /\ UNCHANGED <<pinned, seen>>", "Isolated is violated"),
    ("GrantDrain", r'phase = "closing" /\ ~pinned', r'phase = "closing"', "PinnedCall is violated"),
    ("GrantDrain", "WF_v(Remove)", "TRUE", "Temporal properties were violated"),
    ("NodeLink", "/\\ epoch = e /\\ r > revision", "/\\ r > revision", "Bound is violated"),
    ("NodeLink", "/\\ epoch = e /\\ r > revision", "/\\ epoch = e /\\ r # revision", "Bound is violated"),
    ("NodeLink", "/\\ allowed /\\ ~mounted", "/\\ ~mounted", "Bound is violated"),
    ("NodeLink", "/\\ grant = lease /\\ ~admitted", "/\\ ~admitted", "Bound is violated"),
    ("NodeLink", "/\\ active = g", "/\\ active # 0", "Bound is violated"),
    ("NodeLink", "WF_v(Advertise(epoch,3))", "TRUE", "Temporal properties were violated"),
    ("NodeLink", "WF_v(Timeout)", "TRUE", "Temporal properties were violated"),
    ("CreditHandoff", "shared' = local", "shared' = Empty", "Accounted is violated"),
    ("CreditHandoff", "central /\\ shared = Empty /\\ q = <<>>", "central /\\ q = <<>>", "Exclusive is violated"),
    ("CreditHandoff", "THEN 0 ELSE Head(q)", "THEN 0 ELSE 0", r"(Accounted|NoLostWait) is violated"),
    ("CreditHandoff", "WF_v(Progress(i))", "TRUE", "Temporal properties were violated"),
    ("CallbackQueue", r"Eligible(i) == Free(i) /\ ~Older(i)", "Eligible(i) == ~Older(i)", "Capacity is violated"),
    ("CallbackQueue", r"Eligible(i) == Free(i) /\ ~Older(i)", "Eligible(i) == Free(i)", "Ordered is violated"),
    ("CallbackQueue", r"~Free(i) /\ Closed(i)", "~Free(i)", "NoFalseRejection is violated"),
    ("CallbackQueue", r"~Free(i) /\ Closed(i)", "FALSE", "Temporal properties were violated"),
    ("CallbackQueue", "SelectSeq(q, LAMBDA j: j # i)", "q", "NoLeak is violated"),
    ("AsyncCallback", r'''credits = {} /\ credits' = {"lookup"}''',
     "credits' = credits \\cup {\"lookup\"}", "NoInversion is violated"),
    ("AsyncCallback", "credits' = credits\n", "credits' = {}\n", "RemoteHeld is violated"),
    ("AsyncCallback", r'inner = "done" /\ ~sent', r'inner # "unused" /\ ~sent', "ChildFirst is violated"),
    ("AsyncCallback", r"closing /\ ~closed /\ credits = {}", r"closing /\ ~closed", "DrainBeforeUnload is violated"),
    ("AsyncCallback", "WF_v(Progress)", "TRUE", "Temporal properties were violated"),
    ("Continuation", r"/\ r = f /\ p = Owner[f]", r"/\ r = f", "Matched is violated"),
    ("Continuation", r"/\ r = f /\ p = Owner[f]", r"/\ p = Owner[f]", "Matched is violated"),
    ("Continuation", r"Live(f) = {} /\ <<f,c>>", r"TRUE /\ <<f,c>>", "Exclusive is violated"),
    ("Continuation", r"f \in active /\ Live(f) = {}", r"f \in active", "Held is violated"),
    ("Continuation", r"f \in active /\ f \notin stopped", r"f \in active", "NoLateBorrow is violated"),
    ("Continuation", "WF_v(Finish(f))", "TRUE", "Temporal properties were violated"),
    ("FiniteDispatch", "charged' = charged /\\ UNCHANGED", "charged' = charged \\ {i} /\\ UNCHANGED", "Held is violated"),
    ("FiniteDispatch", r"i \notin stopped /\ Free(i)", r"i \notin stopped", "Bound is violated"),
    ("FiniteDispatch", r'phase[i] = "granted" /\ i \notin stopped', r'phase[i] = "granted"', "NoLateStart is violated"),
    ("FiniteDispatch", "WF_v(Progress(i))", "TRUE", "Temporal properties were violated"),
    ("GateDrain", "slow' = TRUE", "slow' = FALSE", r"NoLateDispatch is violated"),
    ("GateDrain", r'IF closed /\ calls = 1', r'IF closed /\ calls = 2', r"NoMissedWake is violated"),
    ("GateDrain", "WF_v(Return)", "TRUE", r"Temporal properties were violated"),
    ("LocalChannel", r'owner = "native" /\ native = 0 /\ pending = 0', r'owner = "native" /\ native = 0', r"Exclusive is violated"),
    ("LocalChannel", r'owner = "closing" /\ active = 0 /\ waiting = 0', r'owner = "closing" /\ waiting = 0', r"Drained is violated"),
    ("LocalChannel", r'''owner' = "lost" /\ credit' = FALSE''', r'''owner' = "lost" /\ credit' = TRUE''', r"Exclusive is violated"),
    ("LocalChannel", "WF_v(Exit)", "TRUE", r"Temporal properties were violated"),
    ("FiberControl", "owner # held", "TRUE", r"Pinned is violated"),
    ("FiberControl", r"enabled == s = 2 /\ ~withdraw", r"enabled == s # 0 /\ ~withdraw", r"OnlyReady is violated"),
    ("FiberControl", "config' = IF enabled THEN stage ELSE 0", "config' = IF enabled THEN raw ELSE 0", r"Consistent is violated"),
    ("FiberControl", "WF_v(Drain)", "TRUE", r"Temporal properties were violated"),
    ("CapacityWaits", "Checked == Bounds", "Checked == <<1,2,1>>", r"NoFalseRejection is violated"),
    ("CapacityWaits", "Checked == Bounds", "Checked == <<2,2,1>>", r"NoClosedSet is violated"),
    ("CapacityWaits", "Cardinality(Blocked(pending, Providers, 1)) < width'", "TRUE", r"NoClosedSet is violated"),
    ("CapacityWaits", "~Reject(i)", "TRUE", r"NoClosedSet is violated"),
    ("CapacityWaits", "Core(pending \\cup {i}) # {}",
     "Core(pending \\cup {i}) # {} \\/ i = 1", r"NoFalseRejection is violated"),
    ("CapacityWaits", "WF_v(End(i))", "TRUE", r"Temporal properties were violated"),
    ("SerialWaits", "~Blocked(i)", "TRUE", r"Acyclic is violated"),
    ("SerialWaits", "WF_v(End(i))", "TRUE", r"Temporal properties were violated"),
    ("ScopedFibers", "IF closed THEN 0 ELSE p\n", "p\n", r"ExactBinding is violated"),
    ("ScopedFibers", "WF_vars(Drain)", "TRUE", r"Temporal properties were violated"),
    ("TaskScope", r'phase[i] = "granted" /\ i \notin stopped', r'phase[i] = "granted"',
     r"NoLateStart is violated"),
    ("TaskScope", r"pending[g] = 0 /\ g \notin joined", r"g \notin joined",
     r"NoEarlyJoin is violated"),
    ("TaskScope", r"stopped' = stopped \cup s", "stopped' = Ids", r"OnlySubtree is violated"),
    ("TaskScope", "WF_v(Leave(i))", "TRUE", r"Temporal properties were violated"),
    ("JointAdmission", r"/\ First(i,l)", r"/\ TRUE", r"Ordered is violated"),
    ("JointAdmission", r"\A j \in Active: held[j] # l", "TRUE", r"Exclusive is violated"),
    ("JointAdmission", "i \\in Waiting\n    /\\ listed' = Clear(i)",
     "i \\in Waiting\n    /\\ listed' = listed", r"Membership is violated"),
    ("JointAdmission", "held' = [held EXCEPT ![i] = 0]", "held' = held",
     r"Charge is violated"),
    ("JointAdmission", "WF_v(Grant(i))", "TRUE", r"Temporal properties were violated"),
    ("ReplicaRouting", r"\A j \in Held(Key(i)): i <= j", "TRUE",
     r"(Ordered|Exclusive) is violated"),
    ("ReplicaRouting", "owner[Key(i)] \\in {0,s}", "TRUE", r"Stable is violated"),
    ("ReplicaRouting", r"2 \notin {owner[k]: k \in Keys}", "TRUE", r"LiveOwner is violated"),
    ("ReplicaRouting", "WF_v(Forget(k))", "TRUE", r"Temporal properties were violated"),
    ("NativeAdmission", "Provider(j) # Provider(i)", "j # i",
     r"OneSlotPerProvider is violated"),
    ("NativeAdmission", "held' = held\n", "held' = held \\ {i}\n",
     r"ChargedUntilReturn is violated"),
    ("NativeAdmission", "UNCHANGED <<phase,held>>", "UNCHANGED phase /\\ held' = {}",
     r"ChargedUntilReturn is violated"),
    ("NativeAdmission", "WF_v(WorkerExited)", "TRUE", r"Temporal properties were violated"),
    ("RequestChannel", "Destination(i) == i", "Destination(i) == 1",
     r"Correlated is violated"),
    ("RequestChannel", r"signals' = signals \cup {i}", "signals' = Ids",
     r"NoForeignCancel is violated"),
    ("RequestChannel", "Charged == Active", r'Charged == {i \in Active : phase[i] = "running"}',
     r"(Independent|Bounded) is violated"),
    ("RequestChannel", "WF_v(Reply(i))", "TRUE", r"Temporal properties were violated"),
    ("CollectorHandoff", 'phase = "removed" /\\ phase\' = "done"',
     'phase = "cleaned" /\\ phase\' = "done"', r"PublishBeforeNotify is violated"),
    ("CollectorHandoff", 'deadline\' = TRUE /\\ observer\' = "pending"',
     'deadline\' = FALSE /\\ observer\' = "pending"', r"Budget is violated"),
    ("CollectorHandoff", "WF_v(Notify)", "TRUE", r"Temporal properties were violated"),
    ("Scheduling", "bytes + Bytes(i) <= Budget", "bytes <= Budget", r"Bounded is violated"),
    ("Scheduling", 'phase[i] = "selected" /\\ i \\notin revoked',
     'phase[i] = "selected"', r"NoStaleStart is violated"),
    ("Scheduling", 'THEN rest ELSE Append(rest,g)', 'THEN rest ELSE turn',
     r"TakeTurns is violated"),
    ("Scheduling", r"2 \notin {slot[i]: i \in Active}", "TRUE", r"KeptUntilExit is violated"),
    ("Scheduling", r"/\ WF_v(Reserve)", "", r"Temporal properties were violated"),
    ("ManagedAssembly", r"candidate.epoch = parent.epoch /\ parent.epoch = request",
     "TRUE", r"(NoStaleCommit|NoWrongProvider) is violated"),
    ("EffectCleanup", r"/\ o # 1 \/ held = {}", r"/\ TRUE", r"SafeReclamation is violated"),
    ("CatalogWake", """notice' = (phase = "waiting")""", "notice' = FALSE", r"Fresh is violated"),
    ("RetirementWake", r"/\ WF_v(Advance)", "", r"Temporal properties were violated"),
    ("RetirementWake", """job' = "parked" /\\ driver' = "enter" /\\ notified' = FALSE""",
     """job' = "parked" /\\ driver' = "idle" /\\ notified' = FALSE""",
     r"(Rescheduled|NoLostNotification) is violated"),
    ("FailureRecovery", r"applied' = issued /\ barrier' = issued",
     r"applied' = applied /\ barrier' = issued", r"FailureFence is violated"),
    ("CapacityResume", 'IF busy THEN "wait" ELSE "run"', '"wait"', r"NoLostRelease is violated"),
    ("ComposedLifecycle", r"handle # Empty /\ handle = grant",
     r"handle # Empty /\ handle.owner = grant.owner", r"CurrentAdmission is violated"),
    ("ComposedLifecycle", r"draft.epoch = target.epoch /\ head.epoch < draft.epoch",
     r"head.epoch < draft.epoch", r"CurrentPublication is violated"),
    ("ComposedLifecycle", r"i # owner /\ i # call.owner /\ effects[i] > 0",
     r"i # owner /\ effects[i] > 0", r"(Cleanup|ProtectedEffects) is violated"),
    ("TreeHandoff", 'IF executor THEN "executor" ELSE "none"', '"none"', r"Authority is violated"),
    ("OwnedPlugins", "token = head.root", "TRUE", r"Ownership is violated"),
    ("OwnedPlugins", r"draft.base = head.rev /\ draft.root = head.root",
     "TRUE", r"(Ownership|NoOrphan|CurrentOnly) is violated"),
    ("OwnedPlugins", "IF newRoot = head.root THEN head.wanted ELSE FALSE",
     "head.wanted", r"(Ownership|NoOrphan) is violated"),
    ("OwnedPlugins", r"/\ WF_v(Undo)", "", r"Temporal properties were violated"),
    ("ScopedCalls", r"/\ call.client \notin revoked", r"/\ TRUE", r"NoRevokedEntry is violated"),
    ("ScopedCalls", "Edges(call.view, call.scope, call.client, call.route)",
     "Edges(head, call.scope, call.client, call.route)", r"ExactPolicy is violated"),
    ("ScopedCalls", r"/\ r = Route(c)", r"/\ TRUE", r"DeclaredOnly is violated"),
    ("EffectSlots", r"/\ entries' = entries \ {i}" + "\n    " + r"/\ running'",
     r"/\ entries' = entries" + "\n    " + r"/\ running'", r"SingleOwner is violated"),
    ("EffectSlots", "released' = (failed = {})", "released' = TRUE", r"SafeRelease is violated"),
    ("EffectSlots", r"Idle == ~open /\ held = {} /\ ~installing",
     r"Idle == ~open /\ held = {}", r"(SafeRelease|NothingLost) is violated"),
    ("CodeUpdate", "!.hook = draft", "!.hook = head.hook", r"WholeRelease is violated"),
    ("CodeUpdate", r"prepared = Pair /\ base = rev /\ rev < MaxRevision",
     r"prepared # {} /\ base = rev /\ rev < MaxRevision", r"ApprovedOnly is violated"),
    ("CodeUpdate", r"base = rev /\ rev < MaxRevision",
     r"rev < MaxRevision", r"ApprovedOnly is violated"),
    ("CodeUpdate", r"i \notin {head.tool, previous, call, draft}",
     r"i \notin {head.tool, previous, draft}", r"ImagesHeld is violated"),
    ("CodeUpdate", "rollback => code = previous", "TRUE", r"RollbackSource is violated"),
    ("CodeUpdate", "UNCHANGED <<head, previous, rev, images, call>>",
     r"previous' = 0 /\ UNCHANGED <<head, rev, images, call>>", r"NoAdvanceOnFailure is violated"),
    ("CodeUpdate", r"/\ WF_v(Finish)", "", r"Temporal properties were violated"),
    ("NativeUnload", r"""phase[i] = "retired" /\ caller # i""", 'phase[i] = "retired"',
     r"ReachableCode is violated"),
    ("NativeUnload", r"""phase[i] = "drain" /\ i \notin tasks""", 'phase[i] = "drain"',
     r"SafeClose is violated"),
    ("NativeUnload", r"""phase[i] = "exit" /\ i \notin tls""", 'phase[i] = "exit"',
     r"SafeClose is violated"),
    ("NativeUnload", r"IF ok /\ known /\ gone", r"IF ok /\ gone", r"EvidenceRequired is violated"),
    ("NativeUnload", r"IF ok /\ known /\ gone", r"IF ok /\ known",
     r"(SafeClose|EvidenceRequired) is violated"),
    ("NativeUnload", r"""/\ phase[last] # "draft" /\ Blocked = {}""",
     r"""/\ phase[last] # "draft" """, r"(NoRetry|Temporal properties) (is|were) violated"),
    ("NativeUnload", r"/\ (\A i \in Ids: WF_v(Advance(i)))", "", r"Temporal properties were violated"),
    ("NativeUnload", r"""UNCHANGED <<head,last,phase,caller,tasks,tls,ack,joined,attempted,certified>>""",
     r"""certified' = certified \cup {i} /\ UNCHANGED <<head,last,phase,caller,tasks,tls,ack,joined,attempted>>""",
     r"EvidenceRequired is violated"),
]


# Preserve the release order for the standalone and complete suites.
MODELS = (
    "AsyncAdmission", "LinkSuspend", "InboxOrder", "ListenerMesh", "RuntimeRestore",
    "NodeLink", "GrantDrain", "AsyncCallback", "CallbackQueue", "Continuation",
    "FiniteDispatch", "CreditHandoff", "GateDrain", "Assembly", "Availability",
    "InstanceReuse", "Notifications", "MessageRetention", "ScopeLifetime", "ExclusiveResources",
    "ComponentRegistry", "TaskActivation", "InstanceCapacity", "StartupWake", "ScopedBindings",
    "ManagedAssembly", "EffectCleanup", "CatalogWake", "RetirementWake", "FailureRecovery",
    "CapacityResume", "LocalChannel", "ComposedLifecycle", "TreeHandoff", "OwnedPlugins",
    "ScopedCalls", "EffectSlots", "CodeUpdate", "NativeUnload", "ImageBranches",
    "ImageImports", "SlotReplacement", "Scheduling", "ReplicaRouting", "JointAdmission",
    "TaskScope", "RequestChannel", "NativeAdmission", "CollectorHandoff", "ScopedFibers",
    "FiberControl", "SerialWaits", "CapacityWaits", "SenderBackpressure",
)
JAR_SHA256 = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"


def model_id(model, original, replacement, _violation):
    # Several edits expose the same invariant. IDs are independent of list order.
    edit = sha256((original + "\0" + replacement).encode()).hexdigest()[:12]
    return f"model.{model}.{edit}"


def validate_jar(jar):
    if sha256(jar.read_bytes()).hexdigest() != JAR_SHA256:
        raise SystemExit("expected the TLC 1.7.4 jar used by verification/check.sh")
    print(f"{jar}: OK", flush=True)


def baselines(jar, selected=None, report=None):
    report = report or Report()
    validate_jar(jar)
    with tempfile.TemporaryDirectory() as tmp:
        for model in MODELS:
            key = f"model.{model}"
            if selected is not None and key not in selected:
                continue
            report.run(key, ["java", "-XX:+UseParallelGC", "-Xmx512m", "-jar", jar,
                             "-workers", "2", "-metadir", Path(tmp) / model,
                             "-config", f"verification/{model}.cfg", f"verification/{model}.tla"],
                       kind="tlc", echo=True)


def check(jar: Path, selected=None, report=None) -> None:
    report = report or Report()
    for model, expected, incorrect, violation in CASES:
        key = model_id(model, expected, incorrect, violation)
        if selected is not None and key not in selected:
            continue
        source = Path("verification") / model
        body = source.with_suffix(".tla").read_text()
        if body.count(expected) != 1:
            raise SystemExit(f"{model}: update mutation after model change")
        with tempfile.TemporaryDirectory(prefix="kernel-model-") as temporary:
            scratch = Path(temporary)
            (scratch / f"{model}.tla").write_text(body.replace(expected, incorrect))
            shutil.copyfile(source.with_suffix(".cfg"), scratch / f"{model}.cfg")
            report.run(key, ["java", "-XX:+UseParallelGC", "-Xmx256m", "-jar", jar,
                             "-workers", "1", "-config", f"{model}.cfg", f"{model}.tla"],
                       cwd=scratch, timeout=90, kind="tlc", expected=violation, mutation=True)
            print(f"Rejected model mutation: {model}", flush=True)


if __name__ == "__main__":
    jar = Path(sys.argv[1]).resolve(strict=True)
    if sys.argv[2:] == ["--baselines"]:
        baselines(jar)
    elif not sys.argv[2:]:
        validate_jar(jar)
        check(jar)
    else:
        raise SystemExit("usage: model_mutations.py JAR [--baselines]")
