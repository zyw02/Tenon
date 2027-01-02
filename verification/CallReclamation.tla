-------------------------- MODULE CallReclamation --------------------------
EXTENDS Naturals
\* Two child publications in one scope. The last holder can be an unrelated
\* reader (0). Cleanup may finish out of order or outlive its publisher.
Editors == {1, 2}
Waiting == 3
TimedOut == 4
Cancelled == 5
VARIABLES phase, holder, tag, failed, evidence, last, reply, reader
v == <<phase, holder, tag, failed, evidence, last, reply, reader>>

Init ==
    /\ phase = [i \in Editors |-> "busy"]
    /\ holder \in [Editors -> {0,1,2}]
    /\ \A i \in Editors : holder[i] \in {0,i}
    /\ tag = [i \in Editors |-> i]
    /\ failed = {} /\ last = 0
    /\ evidence = [i \in Editors |-> 0]
    /\ reply = [i \in Editors |-> Waiting]
    /\ reader = "calling"

Release(i) ==
    /\ phase[i] = "busy"
    /\ tag' = [tag EXCEPT ![i] = tag[i]]
    /\ phase' = [phase EXCEPT ![i] = "dispatched"]
    /\ UNCHANGED <<holder,failed,evidence,last,reply,reader>>

Finish(i) ==
    /\ phase[i] = "dispatched"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ \E error \in BOOLEAN :
        /\ failed' = IF error THEN failed \cup {i} ELSE failed
        /\ last' = IF error THEN i ELSE last
        /\ evidence' = IF error THEN [evidence EXCEPT ![tag[i]] = i] ELSE evidence
    /\ UNCHANGED <<holder,tag,reply,reader>>

Released == \A i \in Editors : holder[i] = 0 => phase[i] # "busy"
CanRead == reader = "calling" /\ Released
Read ==
    /\ CanRead
    /\ reader' = "returned"
    /\ UNCHANGED <<holder,phase,tag,failed,evidence,last,reply>>

Ready(i) == phase[i] = "done"
Observe(i) ==
    /\ reply[i] = Waiting /\ Ready(i)
    /\ reply' = [reply EXCEPT ![i] = evidence[i]]
    /\ UNCHANGED <<holder,phase,tag,failed,evidence,last,reader>>

Stop(i) ==
    /\ reply[i] = Waiting /\ phase[i] # "done"
    /\ \E reason \in {Cancelled, TimedOut} :
        reply' = [reply EXCEPT ![i] = reason]
    /\ UNCHANGED <<holder,phase,tag,failed,evidence,last,reader>>

Next == Read \/ (\E i \in Editors : Release(i) \/ Finish(i) \/ Observe(i) \/ Stop(i))
        \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Read)
        /\ \A i \in Editors : WF_v(Release(i)) /\ WF_v(Finish(i)) /\ WF_v(Observe(i))

Publisher == \A i \in Editors : tag[i] = i
Independent == /\ (reader = "calling" /\ Released => ENABLED Read)
               /\ (reader = "returned" => Released)
               /\ \A i \in Editors :
                     (reply[i] = Waiting /\ phase[i] = "done") => ENABLED Observe(i)
Receipt == \A i \in Editors :
    reply[i] \in {0,1,2} =>
        (phase[i] = "done" /\ reply[i] = (IF i \in failed THEN i ELSE 0))
Progress == <>(reader = "returned" /\
               \A i \in Editors : phase[i] = "done" /\ reply[i] # Waiting)
=============================================================================
