-------------------------- MODULE CatalogWake ------------------------------
EXTENDS Naturals, FiniteSets

\* Registration changes during the first preparation or any later refresh.
\* The serial watch covers all requested ids, including unknown and standby
\* factories. A batch may affect only an unrelated target.
CONSTANT MaxChanges
VARIABLES catalog, changes, epoch, phase, watch, basis, draft, active, notice
v == <<catalog,changes,epoch,phase,watch,basis,draft,active,notice>>
Relevant == {"primary","backup","consumer"}
All == Relevant \cup {"other"}
Running == {"reserved","waiting","ready"}
Snapshot == [version : 0..MaxChanges, names : SUBSET Relevant]
Empty == [version |-> 0, names |-> {}]
Desired == [version |-> epoch, names |-> catalog \cap Relevant]

Init ==
    /\ catalog \in SUBSET All /\ changes = 0 /\ epoch = 0
    /\ phase = "idle" /\ watch = FALSE /\ basis = 0
    /\ draft = Empty /\ active = Empty /\ notice = FALSE

Batch(incoming) ==
    /\ incoming # catalog /\ changes < MaxChanges
    /\ catalog' = incoming /\ changes' = changes + 1
    /\ IF catalog \cap Relevant = incoming \cap Relevant
       THEN UNCHANGED <<epoch,phase,watch,notice>>
       ELSE /\ epoch' = epoch + 1
            /\ phase' = IF phase = "published" THEN "idle" ELSE phase
            /\ watch' = FALSE
            /\ notice' = (phase = "waiting")
    /\ UNCHANGED <<basis,draft,active>>

Reserve ==
    /\ phase = "idle" /\ phase' = "reserved" /\ watch' = TRUE
    /\ basis' = epoch /\ draft' = Desired
    /\ UNCHANGED <<catalog,changes,epoch,active,notice>>

RegisterWait ==
    /\ phase = "reserved" /\ watch /\ phase' = "waiting"
    /\ UNCHANGED <<catalog,changes,epoch,watch,basis,draft,active,notice>>

FactoryReady ==
    /\ phase = "waiting" /\ watch /\ phase' = "ready"
    /\ UNCHANGED <<catalog,changes,epoch,watch,basis,draft,active,notice>>

Discard ==
    /\ phase \in Running /\ ~watch /\ (phase = "waiting" => notice)
    /\ phase' = "idle" /\ notice' = FALSE
    /\ UNCHANGED <<catalog,changes,epoch,watch,basis,draft,active>>

Publish ==
    /\ phase = "ready" /\ watch
    /\ phase' = "published" /\ watch' = FALSE /\ active' = draft
    /\ UNCHANGED <<catalog,changes,epoch,basis,draft,notice>>

Next ==
    \/ \E incoming \in SUBSET All : Batch(incoming)
    \/ Reserve \/ RegisterWait \/ FactoryReady \/ Discard \/ Publish
    \/ UNCHANGED v

Spec == Init /\ [][Next]_v
    /\ WF_v(Reserve) /\ WF_v(RegisterWait) /\ WF_v(FactoryReady)
    /\ WF_v(Discard) /\ WF_v(Publish)

TypeOK ==
    /\ catalog \subseteq All /\ changes \in 0..MaxChanges
    /\ basis \in 0..epoch /\ epoch \in 0..changes
    /\ phase \in Running \cup {"idle","published"}
    /\ watch \in BOOLEAN /\ notice \in BOOLEAN /\ active \in Snapshot /\ draft \in Snapshot

Fresh ==
    /\ (phase \in Running => (watch <=> basis = epoch))
    /\ (watch => draft = Desired)
    /\ (phase = "published" => active = Desired)
    /\ (notice <=> phase = "waiting" /\ ~watch)

NoStaleCommit == [][phase' = "published" /\ phase # "published" =>
    watch /\ active' = Desired]_v
UnrelatedStable == [][catalog' # catalog /\ catalog' \cap Relevant = catalog \cap Relevant =>
    UNCHANGED <<watch,phase,epoch,notice>>]_v
InvalidatedLeaves == (phase \in Running /\ ~watch) ~> (phase = "idle")
Converges == <>[](phase = "published" /\ active = Desired)
=============================================================================
