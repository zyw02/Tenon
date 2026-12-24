------------------------- MODULE EffectSlots ---------------------------------
EXTENDS Naturals, FiniteSets

\* Two callers can dispose the same registration. An installer already
\* admitted before Close may still add an inverse after withdrawal.
Callers == {1,2}
Slots == {1,2,3}
VARIABLES open, held, installing, entries, running, done, failed, replayed,
          released, quarantined, torn
v == <<open, held, installing, entries, running, done, failed, replayed,
       released, quarantined, torn>>
Init ==
    /\ open = TRUE /\ held = {} /\ installing = FALSE
    /\ entries = {1,2} /\ running = [k \in {} |-> k] /\ done = {} /\ failed = {}
    /\ replayed = FALSE /\ released = FALSE /\ quarantined = FALSE /\ torn = FALSE

Admit(c) ==
    /\ open /\ c \notin held /\ held' = held \cup {c}
    /\ UNCHANGED <<open,installing,entries,running,done,failed,replayed,released,quarantined,torn>>
Leave(c) ==
    /\ c \in held /\ c \notin DOMAIN running
    /\ held' = held \ {c}
    /\ UNCHANGED <<open,installing,entries,running,done,failed,replayed,released,quarantined,torn>>
Claimed == {running[k]: k \in DOMAIN running}
Install ==
    /\ open /\ ~installing /\ 3 \notin (entries \cup done \cup Claimed)
    /\ installing' = TRUE
    /\ UNCHANGED <<open,held,entries,running,done,failed,replayed,released,quarantined,torn>>
Register ==
    /\ installing /\ installing' = FALSE /\ entries' = entries \cup {3}
    /\ UNCHANGED <<open,held,running,done,failed,replayed,released,quarantined,torn>>
Close ==
    /\ open /\ open' = FALSE
    /\ UNCHANGED <<held,installing,entries,running,done,failed,replayed,released,quarantined,torn>>

Claim(c,i) ==
    /\ c \in held /\ c \notin DOMAIN running /\ i \in entries
    /\ entries' = entries \ {i}
    /\ running' = [k \in DOMAIN running \cup {c} |-> IF k = c THEN i ELSE running[k]]
    /\ UNCHANGED <<open,held,installing,done,failed,replayed,released,quarantined,torn>>
End(i,error) ==
    /\ replayed' = (replayed \/ i \in done)
    /\ done' = done \cup {i}
    /\ failed' = IF error THEN failed \cup {i} ELSE failed
Complete(c) ==
    /\ c \in DOMAIN running
    /\ \E err \in BOOLEAN: End(running[c],err)
    /\ running' = [k \in DOMAIN running \ {c} |-> running[k]]
    /\ UNCHANGED <<open,held,installing,entries,released,quarantined,torn>>
Idle == ~open /\ held = {} /\ ~installing
Auto ==
    /\ Idle /\ entries # {}
    /\ \E i \in entries:
        /\ \A j \in entries: j <= i
        /\ entries' = entries \ {i}
        /\ \E err \in BOOLEAN: End(i,err)
    /\ UNCHANGED <<open,held,installing,running,released,quarantined,torn>>
Finish ==
    /\ Idle /\ entries = {} /\ ~torn
    /\ torn' = TRUE /\ quarantined' = (failed # {}) /\ released' = (failed = {})
    /\ UNCHANGED <<open,held,installing,entries,running,done,failed,replayed>>
Next ==
    \/ Close \/ Install \/ Register \/ Auto \/ Finish
    \/ (\E c \in Callers: Admit(c) \/ Leave(c) \/ Complete(c)
          \/ (\E i \in Slots: Claim(c,i)))
    \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Register) /\ WF_v(Auto) /\ WF_v(Finish)
        /\ \A c \in Callers: WF_v(Complete(c)) /\ WF_v(Leave(c))
SingleOwner ==
    /\ ~replayed /\ Cardinality(Claimed) = Cardinality(DOMAIN running)
    /\ DOMAIN running \subseteq held /\ held \subseteq Callers
    /\ entries \cap done = {} /\ entries \cap Claimed = {} /\ done \cap Claimed = {}
    /\ {1,2} \subseteq (entries \cup done \cup Claimed)
    /\ failed \subseteq done
SafeRelease ==
    /\ (torn => Idle /\ entries = {} /\ running = [k \in {} |-> k])
    /\ (torn <=> released \/ quarantined)
    /\ (released => failed = {} /\ ~quarantined)
    /\ (quarantined => failed # {})
ClosedDrains == (~open) ~> torn
NoLostRegistration == [][ installing /\ ~installing' => 3 \in entries' ]_v
NothingLost == [][ (entries \cup done \cup Claimed) \subseteq
                    (entries' \cup done' \cup Claimed') ]_v
=============================================================================
