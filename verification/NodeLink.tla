----------------------------- MODULE NodeLink -------------------------------
EXTENDS Naturals

\* One dependency, two link lifetimes, two service incarnations with a
\* withdrawal in between. An ordered reader can also see an old notification.
\* One admitted operation may finish on its old provider, never on another.
VARIABLES epoch, online, revision, lease, mounted, admitted, active, result, bad
v == <<epoch,online,revision,lease,mounted,admitted,active,result,bad>>
Gen == 1..2
Revisions == 1..3
Offers == {1,3}
Init ==
  /\ epoch = 0 /\ online = FALSE /\ revision = 0 /\ lease = 0 /\ mounted = FALSE
  /\ admitted = FALSE /\ active = 0 /\ result = "none" /\ bad = FALSE

Connect ==
  /\ ~online /\ epoch < 2
  /\ epoch' = epoch+1 /\ online' = TRUE
  /\ UNCHANGED <<revision,lease,mounted,admitted,active,result,bad>>

Close(e) ==
  /\ online /\ epoch < 2 /\ e = epoch
  /\ online' = FALSE /\ revision' = 0 /\ lease' = 0 /\ mounted' = FALSE
  /\ active' = 0 /\ result' = IF active # 0 THEN "unknown" ELSE result
  /\ UNCHANGED <<epoch,admitted,bad>>

Select(e, allowed) ==
  /\ online /\ e = epoch /\ allowed /\ ~mounted
  /\ mounted' = TRUE /\ bad' = (bad \/ ~allowed \/ e # epoch)
  /\ UNCHANGED <<epoch,online,revision,lease,admitted,active,result>>

Advertise(e,r) ==
  /\ online /\ epoch = e /\ r > revision
  /\ revision' = r /\ lease' = IF r \in Offers THEN r ELSE 0
  /\ bad' = (bad \/ e # epoch \/ r <= revision)
  /\ UNCHANGED <<epoch,online,mounted,admitted,active,result>>

Invoke(grant) ==
  /\ online /\ mounted /\ grant = lease /\ ~admitted
  /\ admitted' = TRUE /\ active' = grant
  /\ bad' = (bad \/ grant # lease \/ result # "none")
  /\ UNCHANGED <<epoch,online,revision,lease,mounted,result>>

Reply(e,g) ==
  /\ active # 0 /\ online /\ e = epoch /\ active = g
  /\ result' = "received" /\ active' = 0
  /\ bad' = (bad \/ e # epoch \/ active # g)
  /\ UNCHANGED <<epoch,online,revision,lease,mounted,admitted>>

Timeout ==
  /\ active # 0 /\ active' = 0 /\ result' = "unknown"
  /\ UNCHANGED <<epoch,online,revision,lease,mounted,admitted,bad>>

Next ==
  \/ Connect
  \/ \E e \in Gen: Close(e)
  \/ \E e \in Gen, a \in BOOLEAN: Select(e,a)
  \/ \E e \in Gen, r \in Revisions: Advertise(e,r)
  \/ \E g \in Offers: Invoke(g)
  \/ \E e \in Gen, g \in Offers: Reply(e,g)
  \/ Timeout
  \/ UNCHANGED v

Spec == Init /\ [][Next]_v
  /\ WF_v(Connect) /\ WF_v(Select(epoch,TRUE))
  /\ WF_v(Advertise(epoch,3)) /\ WF_v(Timeout)

TypeOK ==
  /\ epoch \in 0..2 /\ online \in BOOLEAN /\ revision \in 0..3
  /\ lease \in {0,1,3} /\ active \in {0,1,3}
  /\ mounted \in BOOLEAN /\ admitted \in BOOLEAN /\ bad \in BOOLEAN
  /\ result \in {"none","received","unknown"}

Bound == ~bad
Consistent == lease = (IF revision \in Offers THEN revision ELSE 0)
Revoked == ~online => (lease=0 /\ ~mounted /\ active=0 /\ revision=0)
Settled == (result # "none" => admitted /\ active=0)
NoReplay == [][admitted => admitted']_v
EventuallySettled == (active # 0) ~> (result # "none")
Restored == <>[](online /\ mounted /\ revision=3 /\ lease=3)
=============================================================================
