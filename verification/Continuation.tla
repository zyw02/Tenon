---------------------------- MODULE Continuation ----------------------------
EXTENDS Naturals, FiniteSets
\* Three synchronous wrappers. Requests 1 and 2 use one serial provider.
\* Request 3 may run independently on the other provider. Two distinct
\* callbacks can run in sequence under one frame (transform and observe).
Frames == 1..3
Providers == 1..2
Owner == <<1,1,2>>
Callbacks == 1..2
VARIABLES active, done, stopped, loans, used
v == <<active,done,stopped,loans,used>>
Live(f) == {l \in loans: l[1] = f}
Init == /\ active = {} /\ done = {} /\ stopped = {}
        /\ loans = {} /\ used = {}
Enter(f) ==
    /\ f \notin active \cup done
    /\ \A a \in active: Owner[a] # Owner[f]
    /\ active' = active \cup {f}
    /\ UNCHANGED <<done,stopped,loans,used>>
Cancel(f) ==
    /\ f \in active \ stopped /\ stopped' = stopped \cup {f}
    /\ UNCHANGED <<active,done,loans,used>>
Borrow(f,r,p,c) ==
    /\ f \in active /\ f \notin stopped
    /\ r = f /\ p = Owner[f]
    /\ Live(f) = {} /\ <<f,c>> \notin used
    /\ loans' = loans \cup {<<f,r,p,c>>}
    /\ used' = used \cup {<<f,c>>}
    /\ UNCHANGED <<active,done,stopped>>
Return(f) ==
    /\ Live(f) # {}
    /\ loans' = loans \ Live(f)
    /\ UNCHANGED <<active,done,stopped,used>>
Exit(f) ==
    /\ f \in active /\ Live(f) = {}
    /\ active' = active \ {f} /\ done' = done \cup {f}
    /\ UNCHANGED <<loans,stopped,used>>
Finish(f) == Return(f) \/ Exit(f)
Next == (done = Frames /\ UNCHANGED v)
        \/ \E f \in Frames: Enter(f) \/ Cancel(f) \/ Finish(f)
            \/ \E r \in Frames, p \in Providers, c \in Callbacks: Borrow(f,r,p,c)
Spec == Init /\ [][Next]_v /\ (\A f \in Frames: WF_v(Finish(f)))
Exclusive == /\ \A p \in Providers: Cardinality({a \in active: Owner[a] = p}) <= 1
             /\ \A f \in Frames: Cardinality(Live(f)) <= 1
Matched == \A l \in loans: l[2] = l[1] /\ l[3] = Owner[l[1]]
Held == \A l \in loans: l[1] \in active
NoLateBorrow == [][\A f \in stopped: Live(f)' \subseteq Live(f)]_v
Drains == \A f \in Frames: (f \in active) ~> (f \in done)
=============================================================================
