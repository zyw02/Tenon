----------------------- MODULE InspectRevalidation -----------------------
EXTENDS Naturals
\* One grant sampled by a list, one possible replacement, and a parallel
\* targeted lookup. Grant 0 is absent. Model each peer at revalidation,
\* not an atomic observation of all peers or a guarantee about later calls.
VARIABLES had, live, hint, response, reported, visible, pending, failed, deferred,
          retained, newer
v == <<had, live, hint, response, reported, visible, pending, failed, deferred,
       retained, newer>>
Init ==
    /\ live = 1 /\ had \in {0,1} /\ hint = had /\ response = "waiting" /\ reported = FALSE
    /\ visible = 0 /\ pending = FALSE /\ failed = FALSE /\ deferred = FALSE
    /\ retained = FALSE /\ newer = FALSE
Change ==
    /\ ~reported /\ live # 2
    /\ live' \in (IF live = 1 THEN {0,2} ELSE {2})
    /\ UNCHANGED <<had,hint,response,reported,visible,pending,failed,deferred,retained,newer>>
Locate ==
    /\ ~reported /\ live = 2 /\ ~newer /\ hint' = live /\ newer' = TRUE
    /\ UNCHANGED <<had,live,response,reported,visible,pending,failed,deferred,retained>>
Respond ==
    /\ response = "waiting" /\ response' \in {"candidate","timeout","deferred"}
    /\ UNCHANGED <<had,live,hint,reported,visible,pending,failed,deferred,retained,newer>>
Publish ==
    /\ ~reported /\ response # "waiting" /\ reported' = TRUE
    /\ LET same == live = 1
           answer == response = "candidate"
           keep == ~answer /\ same /\ hint = 1
       IN /\ visible' = IF answer /\ same THEN 1 ELSE 0
          /\ pending' = ((same /\ ~answer) \/ live = 2)
          /\ retained' = keep
          /\ hint' = IF visible' = 1 \/ keep THEN 1
                     ELSE IF hint = 2 THEN hint ELSE 0
    /\ failed' = (response = "timeout")
    /\ deferred' = (response = "deferred")
    /\ UNCHANGED <<had,live,response,newer>>
Next == Change \/ Locate \/ Respond \/ Publish
Spec == Init /\ [][Next]_v /\ WF_v(Respond) /\ WF_v(Publish)
Exact == reported => (visible = 1 <=> (live = 1 /\ response = "candidate"))
Unconfirmed == reported => (pending <=> (live # 0 /\ visible = 0))
Revoked == reported => (hint = 0 \/ hint = live)
NewerKept == (reported /\ newer) => hint = 2
Retention == reported => ((retained <=> (hint = 1 /\ visible = 0)) /\
                         (retained <=> (had = 1 /\ live = 1 /\ response # "candidate")))
Work == reported => ((failed <=> response = "timeout") /\
                     (deferred <=> response = "deferred"))
Progress == <>reported
==========================================================================
