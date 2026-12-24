------------------------- MODULE EffectCleanup -------------------------------
EXTENDS Naturals, FiniteSets, Sequences

\* Owner 1 is replaced by 2. Owner 3 is independent. Each owner has a single
\* cleanup stack; an interrupted driver hands back the exact pending operation.
CONSTANT Depth
Owners == {1,2,3}
Work == {"call","task","child","candidate"}
VARIABLES active, held, retired, stack, claimed, failed, finished, parked, cancelled
v == <<active, held, retired, stack, claimed, failed, finished, parked, cancelled>>

Init ==
    /\ active = {1,3} /\ retired = {}
    /\ held \in SUBSET Work
    /\ stack = [o \in Owners |-> Depth]
    /\ claimed = {} /\ failed = {} /\ finished = {}
    /\ parked = {} /\ cancelled = {}

Swap ==
    /\ 1 \in active
    /\ active' = (active \ {1}) \cup {2}
    /\ retired' = retired \cup {1}
    /\ UNCHANGED <<held,stack,claimed,failed,finished,parked,cancelled>>

Withdraw(o) ==
    /\ o \in active /\ o # 1
    /\ active' = active \ {o} /\ retired' = retired \cup {o}
    /\ UNCHANGED <<held,stack,claimed,failed,finished,parked,cancelled>>

Release(w) ==
    /\ w \in held /\ held' = held \ {w}
    /\ UNCHANGED <<active,retired,stack,claimed,failed,finished,parked,cancelled>>

Claim(o) ==
    /\ o \in retired \ (claimed \cup finished)
    /\ o # 1 \/ held = {}
    /\ claimed' = claimed \cup {o}
    /\ parked' = parked \ {o}
    /\ UNCHANGED <<active,held,retired,stack,failed,finished,cancelled>>

\* At most one interruption per owner in this finite model.
Interrupt(o) ==
    /\ o \in claimed \ cancelled
    /\ claimed' = claimed \ {o}
    /\ parked' = parked \cup {o} /\ cancelled' = cancelled \cup {o}
    /\ UNCHANGED <<active,held,retired,stack,failed,finished>>

Complete(o, error) ==
    /\ o \in claimed /\ stack[o] > 0
    /\ stack' = [stack EXCEPT ![o] = @ - 1]
    /\ failed' = IF error THEN failed \cup {o} ELSE failed
    /\ finished' = IF stack[o] = 1 THEN finished \cup {o} ELSE finished
    /\ claimed' = IF stack[o] = 1 THEN claimed \ {o} ELSE claimed
    /\ UNCHANGED <<active,held,retired,parked,cancelled>>

Advance(o) == Complete(o, TRUE) \/ Complete(o, FALSE)
Next ==
    \/ Swap \/ (\E w \in Work: Release(w))
    \/ \E o \in Owners: Withdraw(o) \/ Claim(o) \/ Interrupt(o) \/ Advance(o)
    \/ UNCHANGED v

\* An admitted operation eventually releases its pin, an eligible reaper is
\* polled, and a started cleanup returns success or failure.
Spec ==
    /\ Init /\ [][Next]_v
    /\ \A w \in Work: WF_v(Release(w))
    /\ \A o \in Owners: WF_v(Claim(o)) /\ WF_v(Advance(o))

TypeOK ==
    /\ active \subseteq Owners /\ retired \subseteq Owners
    /\ held \subseteq Work /\ stack \in [Owners -> 0..Depth]
    /\ claimed \subseteq retired /\ finished \subseteq retired
    /\ failed \subseteq retired /\ parked \subseteq cancelled /\ cancelled \subseteq retired

SafeReclamation ==
    /\ active \cap retired = {}
    /\ claimed \cap parked = {} /\ finished \cap (claimed \cup parked) = {}
    /\ (held # {} => 1 \notin claimed \cup parked \cup finished /\ stack[1] = Depth)
    /\ \A o \in Owners:
          /\ (o \in finished <=> stack[o] = 0)
          /\ (o \in active => stack[o] = Depth)
          /\ (o \in failed => stack[o] < Depth)

ExactlyOneStep ==
    [][\A o \in Owners: stack'[o] # stack[o] =>
        /\ o \in claimed /\ stack'[o] = stack[o] - 1
        /\ \A other \in Owners \ {o}: stack'[other] = stack[other]]_v

IndependentRemoval ==
    [][ (stack' # stack) => active' = active /\ retired' = retired /\ failed \subseteq failed' ]_v

NoLostCleanup == \A o \in Owners : (o \in retired) ~> (o \in finished)
=============================================================================
