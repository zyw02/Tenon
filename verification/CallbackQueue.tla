--------------------------- MODULE CallbackQueue --------------------------
EXTENDS Naturals, FiniteSets, Sequences
\* One shared connection with two or three independent parents. A (1) calls
\* B (2, optionally also 3). B calls A. The extra holder may finish without
\* nesting. A child uses its parent's root credit and one destination slot.
VARIABLES ids, pc, q, wrong, skipped
vars == <<ids,pc,q,wrong,skipped>>
Destinations == {"A","B"}
Owner(i) == IF i = 1 THEN "A" ELSE "B"
Target(i) == IF i = 1 THEN "B" ELSE "A"
Width(p) == Cardinality({i \in ids : Owner(i) = p})
Live == {i \in ids : pc[i] \in {"running", "waiting", "child"}}
Held(p) == Cardinality({i \in Live : Owner(i) = p})
           + Cardinality({i \in Live : pc[i] = "child" /\ Target(i) = p})
Waiting == {i \in ids : pc[i] = "waiting"}
Free(i) == Held(Target(i)) < Width(Target(i))
Older(i) == \E j \in 1..Len(q) : q[j] # i /\ Target(q[j]) = Target(i)
                    /\ \A k \in 1..j : q[k] # i
Eligible(i) == Free(i) /\ ~Older(i)

\* On this two-destination topology the closed wait set can only be {A,B}.
\* A single graph cycle is insufficient when another holder may release B.
Closed(i) == \A p \in Destinations :
    Cardinality({j \in Waiting \cup {i} : Owner(j) = p}) = Width(p)
\* Independent witness that all other live owners must wait for the candidate.
NoProgress(i) == /\ ~Free(i)
                 /\ \A j \in Live \ {i} : pc[j] = "waiting" /\ ~Free(j)
Reject(i) == ~Free(i) /\ Closed(i)

Init ==
    /\ ids \in {{1,2},{1,2,3}}
    /\ pc = [i \in ids |-> "running"]
    /\ q = <<>> /\ wrong = FALSE /\ skipped = FALSE
Request(i) ==
    /\ pc[i] = "running"
    /\ LET immediate == Eligible(i)
           reject == Reject(i)
       IN /\ pc' = [pc EXCEPT ![i] = IF immediate THEN "child"
                        ELSE IF reject THEN "refused" ELSE "waiting"]
          /\ q' = IF immediate \/ reject THEN q ELSE Append(q,i)
          /\ wrong' = (wrong \/ (reject /\ ~NoProgress(i)))
          /\ skipped' = (skipped \/ (immediate /\ Older(i)))
    /\ UNCHANGED ids
Grant(i) ==
    /\ pc[i] = "waiting" /\ Eligible(i)
    /\ pc' = [pc EXCEPT ![i] = "child"]
    /\ q' = SelectSeq(q, LAMBDA j: j # i)
    /\ skipped' = (skipped \/ Older(i))
    /\ UNCHANGED <<ids,wrong>>
Finish(i) ==
    /\ pc[i] = "child" \/ (i = 3 /\ pc[i] = "running")
    /\ pc' = [pc EXCEPT ![i] = "done"]
    /\ UNCHANGED <<ids,q,wrong,skipped>>
Progress == \E i \in ids : Request(i) \/ Grant(i) \/ Finish(i)
Next == Progress \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)
Capacity == \A p \in Destinations : Held(p) <= Width(p)
NoFalseRejection == ~wrong
Ordered == ~skipped
NoLeak == /\ Waiting = {q[k] : k \in 1..Len(q)}
          /\ Cardinality(Waiting) = Len(q)
Drains == <>(Live = {})
=============================================================================
