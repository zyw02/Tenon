----------------------------- MODULE ImageImports -----------------------------
EXTENDS Naturals
\* A running version 1, a candidate version 2, one old call and one deferred
\* operation. A binding id denotes the imports of the corresponding instance.
\* Zero is a local rollback with no borrowed dependency view.
VARIABLES phase, published, inFlight, handedOff, retired, binding, useHeld, undone
v == <<phase, published, inFlight, handedOff, retired, binding, useHeld, undone>>

Init ==
    /\ phase = "starting" /\ published = 1 /\ inFlight \in BOOLEAN
    /\ handedOff = FALSE /\ retired = 0 /\ binding = 0
    /\ useHeld = FALSE /\ undone = FALSE

\* Successful apply hands its cleanup stack to the host. The candidate can
\* still fail validation before publication.
Prepare ==
    /\ phase = "starting"
    /\ phase' = "prepared" /\ handedOff' = TRUE
    /\ UNCHANGED <<published, inFlight, retired, binding, useHeld, undone>>
Reject ==
    /\ phase \in {"starting", "prepared"}
    /\ phase' = "retiring" /\ retired' = 2
    /\ UNCHANGED <<published, inFlight, handedOff, binding, useHeld, undone>>
Commit ==
    /\ phase = "prepared"
    /\ published' = 2 /\ retired' = 1 /\ phase' = "retiring"
    /\ UNCHANGED <<inFlight, handedOff, binding, useHeld, undone>>
ReturnOld ==
    /\ inFlight /\ inFlight' = FALSE
    /\ UNCHANGED <<phase, published, handedOff, retired, binding, useHeld, undone>>
BeginCleanup ==
    /\ phase = "retiring" /\ (retired # 1 \/ ~inFlight)
    /\ phase' = "cleaning"
    /\ binding' = IF handedOff THEN retired ELSE 0
    /\ UNCHANGED <<published, inFlight, handedOff, retired, useHeld, undone>>
\* The async cleanup can await an import. An abandoned or failed call may
\* release its borrow, but cannot turn a failed cleanup into a safe unmap.
CallImport ==
    /\ phase = "cleaning" /\ binding # 0 /\ ~useHeld
    /\ useHeld' = TRUE
    /\ UNCHANGED <<phase, published, inFlight, handedOff, retired, binding, undone>>
ReturnImport ==
    /\ useHeld /\ useHeld' = FALSE
    /\ UNCHANGED <<phase, published, inFlight, handedOff, retired, binding, undone>>
Finish ==
    /\ phase = "cleaning" /\ ~useHeld
    /\ phase' \in {"drained", "quarantined"}
    /\ undone' = (phase' = "drained") /\ binding' = 0
    /\ UNCHANGED <<published, inFlight, handedOff, retired, useHeld>>
Release ==
    /\ phase = "drained" /\ phase' = "released"
    /\ UNCHANGED <<published, inFlight, handedOff, retired, binding, useHeld, undone>>

Next == Prepare \/ Reject \/ Commit \/ ReturnOld \/ BeginCleanup \/ CallImport
        \/ ReturnImport \/ Finish \/ Release \/ UNCHANGED v
\* Initializers settle (success, failure or timeout). An async cleanup must
\* eventually return or report failure; arbitrary uncooperative code is excluded.
Spec == Init /\ [][Next]_v
        /\ WF_v(Prepare \/ Reject \/ Commit) /\ WF_v(ReturnOld)
        /\ WF_v(BeginCleanup) /\ WF_v(ReturnImport) /\ SF_v(Finish) /\ WF_v(Release)
Publication == /\ (published = 2 => handedOff)
               /\ (retired # 0 => published # retired)
NoOldUsers == (retired = 1 /\ phase # "retiring") => ~inFlight
RollbackLocal == ~handedOff => binding = 0
OriginalImports == phase = "cleaning" /\ handedOff => binding = retired
Borrowed == useHeld => phase = "cleaning" /\ binding # 0
Closed == phase # "cleaning" => binding = 0
SafeRelease == phase = "released" => undone
Settles == <>(phase \in {"released", "quarantined"})
=============================================================================
