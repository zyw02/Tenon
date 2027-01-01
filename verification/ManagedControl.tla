-------------------------- MODULE ManagedControl --------------------------
EXTENDS Naturals
\* Dispatcher after framing. At most three calls and two operator transactions,
\* with two concurrent call slots. Queries may keep arriving indefinitely.
\* A disconnected client cannot cancel a reservation or start a second attempt.
VARIABLES calls, returns, reserved, began, finished, fence, lost, signal,
          planned, cleaned, released, ack, query
v == <<calls, returns, reserved, began, finished, fence, lost, signal,
       planned, cleaned, released, ack, query>>

Init ==
    /\ calls = 0 /\ returns = 0 /\ fence = 0
    /\ reserved = 0 /\ began = 0 /\ finished = 0
    /\ lost = FALSE /\ signal = FALSE /\ planned = FALSE
    /\ cleaned = FALSE /\ released = FALSE /\ ack = FALSE /\ query = FALSE

Closing == signal \/ planned
Writing == began > finished
Pending == reserved > finished

Call ==
    /\ ~Closing /\ ~Pending /\ calls < 3 /\ calls - returns < 2
    /\ calls' = calls + 1
    /\ UNCHANGED <<returns, reserved, began, finished, fence, lost, signal,
                   planned, cleaned, released, ack, query>>
Return ==
    /\ returns < calls /\ returns' = returns + 1
    /\ UNCHANGED <<calls, reserved, began, finished, fence, lost, signal,
                   planned, cleaned, released, ack, query>>

\* This is the live query path. Busy rejections are stuttering steps.
Observe ==
    /\ ~Closing /\ ~Writing /\ query' = ~query
    /\ UNCHANGED <<calls, returns, reserved, began, finished, fence, lost,
                   signal, planned, cleaned, released, ack>>

Reserve ==
    /\ ~Closing /\ ~Pending /\ reserved < 2
    /\ reserved' = reserved + 1 /\ fence' = calls
    /\ UNCHANGED <<calls, returns, began, finished, lost, signal,
                   planned, cleaned, released, ack, query>>
Disconnect ==
    /\ Pending /\ ~lost /\ lost' = TRUE
    /\ UNCHANGED <<calls, returns, reserved, began, finished, fence, signal,
                   planned, cleaned, released, ack, query>>
Begin ==
    /\ began < reserved /\ calls = returns
    /\ began' = began + 1
    /\ UNCHANGED <<calls, returns, reserved, finished, fence, lost, signal,
                   planned, cleaned, released, ack, query>>
Finish ==
    \* Only an accepted stop closes the host. A refused stop or any other
    \* transaction can reopen admission unless a signal has arrived.
    /\ Writing /\ finished' = finished + 1 /\ planned' \in BOOLEAN
    /\ UNCHANGED <<calls, returns, reserved, began, fence, lost, signal,
                   cleaned, released, ack, query>>
Signal ==
    /\ ~Closing /\ signal' = TRUE /\ fence' = calls
    /\ UNCHANGED <<calls, returns, reserved, began, finished, lost,
                   planned, cleaned, released, ack, query>>
Cleanup ==
    /\ Closing /\ ~Pending /\ returns = calls /\ ~cleaned
    /\ cleaned' = TRUE
    /\ UNCHANGED <<calls, returns, reserved, began, finished, fence, lost,
                   signal, planned, released, ack, query>>
Release ==
    \* The listener is released before completing stop. Earlier replies
    \* can finish over their own sockets after another host binds.
    /\ cleaned /\ ~released /\ released' = TRUE
    /\ UNCHANGED <<calls, returns, reserved, began, finished, fence, lost,
                   signal, planned, cleaned, ack, query>>
Acknowledge ==
    \* Attempt the final receipt with the actual shutdown result.
    /\ planned /\ released /\ ~ack /\ ack' = TRUE
    /\ UNCHANGED <<calls, returns, reserved, began, finished, fence, lost,
                   signal, planned, cleaned, released, query>>

Next == Call \/ Return \/ Observe \/ Reserve \/ Disconnect \/ Begin \/
        Finish \/ Signal \/ Cleanup \/ Release \/ Acknowledge \/ UNCHANGED v
Spec == Init /\ [][Next]_v /\ WF_v(Return) /\ WF_v(Begin) /\ WF_v(Finish)
             /\ WF_v(Cleanup) /\ WF_v(Release) /\ WF_v(Acknowledge)

Slots == returns <= calls /\ calls <= returns + 2
SingleWriter == finished <= began /\ began <= reserved /\ reserved <= finished + 1
NoOvertake == (Closing \/ Pending) => calls = fence
Drained == (Writing \/ cleaned) => calls = returns
LiveRead == (ENABLED Observe) = (~Closing /\ ~Writing)
FinalReceipt == (cleaned => Closing /\ ~Pending) /\ (released => cleaned)
                /\ (ack => planned /\ released)
Settles == (Pending ~> ~Pending) /\ (Closing ~> released) /\ (planned ~> ack)
=============================================================================
