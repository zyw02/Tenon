------------------------- MODULE FiberControl -------------------------
EXTENDS Naturals, FiniteSets
\* A parent remains installed. Its service may be absent (0), registered
\* but not ready (1), or ready (2). One request can retain an old binding.
CONSTANT Max
VARIABLES rev, service, closed, raw, config, live, retired, freed, held, stage
v == <<rev,service,closed,raw,config,live,retired,freed,held,stage>>
Init ==
    /\ rev = 1 /\ service = 2 /\ closed = FALSE /\ raw = 1 /\ config = 1
    /\ live = 1 /\ retired = {} /\ freed = {} /\ held = 0 /\ stage = 0
Prepare ==
    /\ rev < Max /\ ~closed /\ stage = 0
    /\ stage' \in 1..2
    /\ UNCHANGED <<rev,service,closed,raw,config,live,retired,freed,held>>
Abandon ==
    /\ stage # 0 /\ stage' = 0
    /\ UNCHANGED <<rev,service,closed,raw,config,live,retired,freed,held>>
Commit(s, withdraw, accept) ==
    /\ stage # 0
    /\ rev' = rev + 1 /\ stage' = 0
    /\ service' = s /\ closed' = withdraw /\ raw' = stage
    /\ LET enabled == s = 2 /\ ~withdraw
           next == IF ~enabled THEN 0 ELSE IF live # 0 /\ accept THEN live ELSE rev+1
       IN /\ live' = next
          /\ config' = IF enabled THEN stage ELSE 0
          /\ retired' = IF live # 0 /\ live # next THEN retired \cup {live} ELSE retired
    /\ UNCHANGED <<freed,held>>
Acquire ==
    /\ live # 0 /\ held = 0 /\ held' = live
    /\ UNCHANGED <<rev,service,closed,raw,config,live,retired,freed,stage>>
Release ==
    /\ held # 0 /\ held' = 0
    /\ UNCHANGED <<rev,service,closed,raw,config,live,retired,freed,stage>>
Drain ==
    /\ \E owner \in retired :
        /\ owner # held
        /\ retired' = retired \ {owner}
        /\ freed' = freed \cup {owner}
    /\ UNCHANGED <<rev,service,closed,raw,config,live,held,stage>>
Next == Prepare \/ Abandon \/ Acquire \/ Release \/ Drain
        \/ (\E s \in 0..2, w \in BOOLEAN, a \in BOOLEAN : Commit(s,w,a))
        \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Release) /\ WF_v(Drain)
OnlyReady == (live # 0) = (service = 2 /\ ~closed)
Consistent == config = (IF live # 0 THEN raw ELSE 0)
Pinned == held = 0 \/ (held \notin freed /\ (held = live \/ held \in retired))
Unique == live \notin freed /\ live \notin retired /\ retired \cap freed = {}
Rollback == [][Abandon => UNCHANGED <<raw,config,live>>]_v
Permanent == [][closed => closed']_v
Reclaimed == (retired # {}) ~> (retired = {})
=========================================================================
