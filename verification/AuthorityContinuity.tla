------------------------ MODULE AuthorityContinuity ------------------------
EXTENDS Naturals

\* A trusted fixture directory shares one independently retained witness.
\* Each revision identifies one immutable complete directory image. Restore
\* may replace the primary with a previously produced image. The witness is
\* outside that restore operation. No automatic repair is assumed.

VARIABLES image, witness, staged, up, phase, acknowledged, bad
v == <<image, witness, staged, up, phase, acknowledged, bad>>

Init ==
    /\ image = 0 /\ witness = 0 /\ staged = 0
    /\ up = TRUE /\ phase = "idle" /\ acknowledged = 0 /\ bad = FALSE

Stage ==
    /\ up /\ phase = "idle" /\ witness < 3
    /\ staged' = witness + 1 /\ phase' = "staged"
    /\ UNCHANGED <<image, witness, up, acknowledged, bad>>

Witness ==
    /\ up /\ phase = "staged"
    /\ witness' = staged /\ phase' = "witnessed"
    /\ UNCHANGED <<image, staged, up, acknowledged, bad>>

Publish ==
    /\ up /\ phase = "witnessed"
    /\ image' = staged /\ phase' = "idle"
    /\ UNCHANGED <<witness, staged, up, acknowledged, bad>>

Read ==
    /\ up /\ phase = "idle"
    /\ acknowledged' = image
    /\ bad' = (bad \/ image # witness \/ image < acknowledged)
    /\ UNCHANGED <<image, witness, staged, up, phase>>

Crash ==
    /\ up /\ up' = FALSE /\ phase' = "idle"
    /\ UNCHANGED <<image, witness, staged, acknowledged, bad>>

Restore(revision) ==
    /\ ~up /\ revision <= witness /\ image' = revision
    /\ UNCHANGED <<witness, staged, up, phase, acknowledged, bad>>

Open ==
    /\ ~up /\ image = witness /\ up' = TRUE
    /\ UNCHANGED <<image, witness, staged, phase, acknowledged, bad>>

Next ==
    Stage \/ Witness \/ Publish \/ Read \/ Crash \/ Open
    \/ (\E revision \in 0..3: Restore(revision))

Spec == Init /\ [][Next]_v
NoStaleAuthority == ~bad

============================================================================
