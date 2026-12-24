--------------------------- MODULE OwnedPlugins -------------------------------
EXTENDS Naturals

\* A root can request a feature with one mandatory late service. The
\* feature owns a leaf. A sibling requires neither. Owner 0 is absent.
\* A request from a pinned call can race a replacement or a service change.
CONSTANT Bound
Epoch == 1..Bound
Owner == 0..Bound
Input == [rev : Epoch, root : Owner, wanted : BOOLEAN, ready : BOOLEAN]
Proposal == [base : Epoch, issuer : Owner, root : Owner, wanted : BOOLEAN, ready : BOOLEAN]
Empty == [base |-> 1, issuer |-> 0, root |-> 0, wanted |-> FALSE, ready |-> FALSE]

VARIABLES head, phase, draft, live, private
v == <<head,phase,draft,live,private>>
Initial == [rev |-> 1, root |-> 1, wanted |-> FALSE, ready |-> TRUE]
Resolve(r, w, d) ==
    IF r = 0 THEN {}
    ELSE IF w /\ d THEN {"root","sibling","feature","leaf"}
    ELSE {"root","sibling"}
Init ==
    /\ head = Initial /\ live = {"root", "sibling"}
    /\ phase = "idle" /\ draft = Empty /\ private = 0

\* The authority is the identity captured by a factory, not its string ID.
Begin ==
    /\ phase = "idle" /\ head.rev < Bound /\ head.root # 0
    /\ \E token \in 0..head.rev:
          /\ token = head.root
          /\ draft' = [base |-> head.rev, issuer |-> token, root |-> head.root,
                       wanted |-> ~head.wanted, ready |-> head.ready]
    /\ phase' = "starting" /\ private' = 1
    /\ UNCHANGED <<head,live>>

Advance ==
    /\ phase = "starting" /\ draft.base = head.rev
    /\ phase' = "prepared" /\ private' = 2
    /\ UNCHANGED <<head,live,draft>>

Publish ==
    /\ phase = "prepared" /\ head.rev < Bound
    /\ draft.base = head.rev /\ draft.root = head.root
    /\ head' = [head EXCEPT !.rev = @ + 1, !.wanted = draft.wanted]
    /\ live' = Resolve(draft.root, draft.wanted, draft.ready)
    /\ phase' = "idle" /\ draft' = Empty /\ private' = 0

\* The old owner cannot carry requests over a restart. A provider-only
\* change preserves the identity of the parent and its other children.
Change ==
    /\ head.rev < Bound
    /\ \E newRoot \in {0,head.root,head.rev + 1}, ready \in BOOLEAN:
        LET wanted == IF newRoot = head.root THEN head.wanted ELSE FALSE IN
            /\ head' = [rev |-> head.rev+1, root |-> newRoot, wanted |-> wanted, ready |-> ready]
            /\ live' = Resolve(newRoot,wanted,ready)
    /\ UNCHANGED <<phase,draft,private>>

Abort ==
    /\ phase \in {"starting","prepared"}
    /\ phase' = "undo"
    /\ UNCHANGED <<head,live,draft,private>>
Undo ==
    /\ phase = "undo" /\ private > 0
    /\ private' = private - 1
    /\ phase' = IF private = 1 THEN "idle" ELSE "undo"
    /\ draft' = IF private = 1 THEN Empty ELSE draft
    /\ UNCHANGED <<head,live>>

Next == Begin \/ Advance \/ Publish \/ Change \/ Abort \/ Undo \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Advance \/ Publish \/ Abort) /\ WF_v(Undo)

TypeOK ==
    /\ head \in Input /\ head.root <= head.rev /\ draft \in Proposal
    /\ phase \in {"idle","starting","prepared","undo"} /\ private \in 0..2
    /\ (phase = "idle" <=> private = 0)
    /\ (phase = "starting" => private = 1)
    /\ (phase = "prepared" => private = 2)

Ownership ==
    /\ (phase # "idle" => draft.issuer = draft.root /\ draft.issuer # 0)
    /\ (head.root = 0 => ~head.wanted)
    /\ ("root" \in live <=> head.root # 0)
    /\ ("sibling" \in live <=> "root" \in live)
    /\ ("feature" \in live <=> head.ready /\ head.wanted /\ "root" \in live)
    /\ ("leaf" \in live <=> "feature" \in live)

CurrentOnly == [][ (phase = "prepared" /\ phase' = "idle") =>
    draft.base = head.rev /\ draft.issuer = head.root /\ head'.root = head.root
    /\ head'.wanted = draft.wanted ]_v
NoOrphan == [][ (head.root # head'.root) => ~head'.wanted ]_v
Locality == [][ (head'.root = head.root) =>
    ("sibling" \in live <=> "sibling" \in live') ]_v
Invalidated == ((phase # "idle") /\ draft.base # head.rev) ~> (private = 0)
Settles == (phase # "idle") ~> (phase = "idle")
=============================================================================
