--------------------------- MODULE ScopedCalls -------------------------------
EXTENDS Naturals, Sequences

\* Both consumers call the same provider. A second scope can inherit it
\* while cutting off the parent's metadata. The declared import may differ
\* from its routed destination. A handle captured before a fault is retried.
CONSTANT Bound
Clients == {"a","b"}
Routes == {"main","alias"}
Root == "base"
App == "app"
Scopes == {Root,App}
Epoch == 1..Bound
View == [rev: Epoch, isolated: BOOLEAN]
Route(c) == IF c = "a" THEN "alias" ELSE "main"
Entry == [client: Clients, route: Routes, scope: Scopes, view: View]
Defaults(view, s) ==
    IF s = Root THEN <<view.rev>>
    ELSE IF view.isolated THEN <<0>> ELSE <<view.rev, 0>>
Edges(view, s, c, r) ==
    IF Route(c) = r THEN Append(Defaults(view, s), c) ELSE <<>>
Expected(call) ==
    IF call.scope = Root THEN <<call.view.rev, call.client>>
    ELSE IF call.view.isolated THEN <<0, call.client>>
    ELSE <<call.view.rev, 0, call.client>>

VARIABLES head, calls, revoked, bad, retiring, result, active
v == <<head,calls,revoked,bad,retiring,result,active>>
Init ==
    /\ head = [rev |-> 1, isolated |-> FALSE]
    /\ calls = {} /\ revoked = {} /\ bad = FALSE
    /\ retiring = FALSE /\ result = <<>> /\ active = {}

Update ==
    /\ head.rev < Bound
    /\ \E cut \in BOOLEAN: head' = [rev |-> head.rev+1, isolated |-> cut]
    /\ UNCHANGED <<calls,revoked,bad,retiring,result,active>>
Fault(c) ==
    /\ c \notin revoked /\ revoked' = revoked \cup {c}
    /\ UNCHANGED <<head,calls,bad,retiring,result,active>>
Close ==
    /\ ~retiring /\ retiring' = TRUE
    /\ UNCHANGED <<head,calls,revoked,bad,result,active>>
Admit(c,s,r) ==
    /\ ~retiring /\ c \notin revoked /\ r = Route(c)
    /\ \A held \in calls: held.client # c
    /\ calls' = calls \cup {[client |-> c, scope |-> s, route |-> r, view |-> head]}
    /\ UNCHANGED <<head,revoked,bad,retiring,result,active>>
Enter(call) ==
    /\ call \in calls /\ active = {} /\ ~bad
    /\ call.client \notin revoked
    /\ result' = Edges(call.view, call.scope, call.client, call.route)
    /\ active' = {call} /\ bad' = (call.client \in revoked)
    /\ UNCHANGED <<head,calls,revoked,retiring>>
Leave ==
    /\ active # {} /\ active' = {} /\ result' = <<>>
    /\ UNCHANGED <<head,calls,revoked,retiring,bad>>
Finish(call) ==
    /\ call \in calls \ active
    /\ calls' = calls \ {call}
    /\ UNCHANGED <<head,revoked,retiring,bad,result,active>>
Next ==
    \/ Update \/ Close \/ Leave
    \/ (\E c \in Clients: Fault(c))
    \/ (\E c \in Clients, s \in Scopes, r \in Routes: Admit(c,s,r))
    \/ (\E call \in calls: Enter(call) \/ Finish(call))
    \/ UNCHANGED v
Spec == Init /\ [][Next]_v
TypeOK ==
    /\ head \in View /\ calls \subseteq Entry /\ active \subseteq calls
    /\ revoked \subseteq Clients /\ bad \in BOOLEAN /\ retiring \in BOOLEAN
DeclaredOnly == \A call \in calls: call.route = Route(call.client)
NoRevokedEntry == ~bad
ExactPolicy == \A call \in active: result = Expected(call)
Pinned == [][ active # {} /\ active' # {} => result = result' ]_v
NoNewCalls == [][ retiring => calls' \subseteq calls ]_v
=============================================================================
