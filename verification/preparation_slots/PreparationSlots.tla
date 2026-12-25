------------------------- MODULE PreparationSlots -------------------------
\* Which prepared tracks the engine holds and how many more it allows the
\* loader to prepare. funkot-core/src/engine.rs, without head-only prefetch.
EXTENDS Naturals, FiniteSets

CONSTANTS
  Tracks,            \* occurrences the source delivers
  Histories,         \* {TRUE} keeps the previous track, {FALSE} is new_forward_only
  Navigation,        \* TRUE lets the listener navigate
  HostEdits,         \* TRUE lets the host revoke or replace the queue and lets preparation fail
  QueueSurplus,      \* FALSE is the product: a prepared track that finds the next slot taken is discarded
  ForwardReturnsLoan \* FALSE breaks release_outgoing_slot on a forward-only engine

VARIABLES
  history,           \* retain_history
  permits,           \* tokens in permit_tx
  loader,            \* "idle" waits for a permit, "preparing" holds one, "done" sent Exhausted
  made, mail,        \* last prepared occurrence; Ready in the channel
  active, next, prev, last,   \* prev is the outgoing deck of a fade; last is last_track
  later,             \* a second queued track, used only with QueueSurplus
  loan,              \* third_permit_armed
  reserved,          \* replacement_current_slot_reserved
  replaced,          \* the host has replaced the queue
  dropped            \* a prepared track was discarded and nobody was told
vars == <<history,permits,loader,made,mail,active,next,later,prev,last,loan,reserved,replaced,dropped>>

Init ==
  /\ history \in Histories /\ permits = 2 /\ loader = "idle" /\ made = 0 /\ mail = 0
  /\ active = 0 /\ next = 0 /\ later = 0 /\ prev = 0 /\ last = 0
  /\ loan = FALSE /\ reserved = FALSE /\ replaced = FALSE /\ dropped = FALSE

\* The engine part as a record, so that each step reads like the product function.
E == [permits |-> permits, active |-> active, next |-> next, later |-> later, prev |-> prev,
      last |-> last, loan |-> loan, reserved |-> reserved]
Set(e) ==
  /\ permits' = e.permits /\ active' = e.active /\ next' = e.next /\ later' = e.later /\ prev' = e.prev
  /\ last' = e.last /\ loan' = e.loan /\ reserved' = e.reserved
Same == UNCHANGED <<history,loader,made,mail,replaced,dropped>>

TakeNext(e) == [e EXCEPT !.next = e.later, !.later = 0]   \* take_next
Release(e) == [e EXCEPT !.permits = IF @ < 3 THEN @ + 1 ELSE @]
ArmLoan(e) ==       \* arm_third_permit_if_needed
  IF ~e.loan /\ (e.last # 0 \/ (e.prev # 0 /\ e.prev # e.active))
  THEN Release([e EXCEPT !.loan = TRUE]) ELSE e
ReleaseOutgoing(e) ==   \* release_outgoing_slot
  IF ~history /\ e.loan /\ ForwardReturnsLoan THEN [e EXCEPT !.loan = FALSE] ELSE Release(e)
PushHistory(e,t) ==
  IF ~history THEN ReleaseOutgoing(e)
  ELSE IF e.last # 0 THEN Release([e EXCEPT !.last = t])
  ELSE ArmLoan([e EXCEPT !.last = t])
DropPrev(e) ==
  IF e.prev = 0 THEN e
  ELSE IF e.prev = e.active THEN [e EXCEPT !.prev = 0]
  ELSE PushHistory([e EXCEPT !.prev = 0], e.prev)
AbortFade(e) ==     \* abort_active_transition
  IF e.prev = 0 \/ e.prev = e.active THEN [e EXCEPT !.prev = 0]
  ELSE ReleaseOutgoing([e EXCEPT !.prev = 0])
Start(e,t) ==       \* start_first
  LET s == IF e.reserved THEN Release([e EXCEPT !.reserved = FALSE]) ELSE e
  IN [s EXCEPT !.active = t]
FadeTo(e,t) == ArmLoan([e EXCEPT !.prev = e.active, !.active = t])

LoaderTakesPermit ==
  /\ loader = "idle" /\ permits > 0 /\ permits' = permits - 1
  /\ loader' = IF made < Tracks THEN "preparing" ELSE "done"
  /\ UNCHANGED <<history,made,mail,active,next,later,prev,last,loan,reserved,replaced,dropped>>
LoaderSendsTrack ==
  /\ loader = "preparing" /\ mail = 0 /\ loader' = "idle"
  /\ made' = made + 1 /\ mail' = made + 1
  /\ UNCHANGED <<history,permits,active,next,later,prev,last,loan,reserved,replaced,dropped>>
LoaderFails ==      \* Failed before Ready
  /\ HostEdits /\ loader = "preparing" /\ mail = 0 /\ loader' = "idle" /\ made' = made + 1
  /\ Set(Release(E)) /\ UNCHANGED <<history,mail,replaced,dropped>>
\* drain_loader. One render call drains the channel and starts a waiting track,
\* so nothing else is received between the two.
EngineReceives ==
  /\ mail # 0 /\ mail' = 0 /\ (active # 0 \/ next = 0)
  /\ IF next = 0 THEN next' = mail /\ UNCHANGED <<later,dropped>>
     ELSE IF QueueSurplus /\ later = 0 THEN later' = mail /\ UNCHANGED <<next,dropped>>
     ELSE dropped' = TRUE /\ UNCHANGED <<next,later>>
  /\ UNCHANGED <<history,permits,loader,made,active,prev,last,loan,reserved,replaced>>

SoloStart ==
  /\ active = 0 /\ next # 0 /\ Set(Start(TakeNext(E), next)) /\ Same
AutoFade ==
  /\ active # 0 /\ prev = 0 /\ next # 0 /\ Set(FadeTo(TakeNext(E), next)) /\ Same
FadeEnds == prev # 0 /\ Set(DropPrev(E)) /\ Same
TrackEnds ==
  /\ active # 0 /\ prev = 0
  /\ LET e == PushHistory([E EXCEPT !.active = 0], active)
     IN Set(IF next = 0 THEN e ELSE Start(TakeNext(e), next))
  /\ Same

CanNavigate == Navigation /\ active # 0
YouFadeToNext ==
  /\ CanNavigate /\ next # 0 /\ Set(FadeTo(AbortFade(TakeNext(E)), next)) /\ Same
YouFadeToPrevious ==
  /\ CanNavigate /\ last # 0 /\ Set(FadeTo(AbortFade([E EXCEPT !.last = 0]), last)) /\ Same
YouRestart == CanNavigate /\ Set(FadeTo(AbortFade(E), active)) /\ Same
YouJumpToNext ==
  /\ CanNavigate /\ next # 0
  /\ Set(Start(PushHistory([AbortFade(TakeNext(E)) EXCEPT !.active = 0], active), next))
  /\ Same
YouJumpToPrevious ==
  /\ CanNavigate /\ last # 0
  /\ LET e == AbortFade([E EXCEPT !.last = 0])
         keep == QueueSurplus /\ later = 0
     IN /\ Set(Start(IF next = 0 THEN [e EXCEPT !.next = active]      \* push_front_next
                     ELSE IF keep THEN [e EXCEPT !.next = active, !.later = next]
                     ELSE Release([e EXCEPT !.next = active]), last))
        /\ dropped' = (dropped \/ (next # 0 /\ ~keep))
  /\ UNCHANGED <<history,loader,made,mail,replaced>>
Revoke == HostEdits /\ next # 0 /\ Set(Release(TakeNext(E))) /\ Same
ReplaceQueue ==     \* commit_future_update; begin_future_update refuses during a fade
  /\ HostEdits /\ ~replaced /\ prev = 0 /\ replaced' = TRUE
  /\ next' = 0 /\ later' = 0 /\ mail' = 0 /\ loader' = "idle" /\ loan' = (last # 0)
  /\ reserved' = (active = 0) /\ permits' = 1
  /\ UNCHANGED <<history,made,active,prev,last,dropped>>

Ended == loader = "done" /\ active = 0 /\ next = 0 /\ mail = 0 /\ UNCHANGED vars
Next ==
  \/ LoaderTakesPermit \/ LoaderSendsTrack \/ LoaderFails \/ EngineReceives
  \/ SoloStart \/ AutoFade \/ FadeEnds \/ TrackEnds
  \/ YouFadeToNext \/ YouFadeToPrevious \/ YouRestart \/ YouJumpToNext \/ YouJumpToPrevious
  \/ Revoke \/ ReplaceQueue \/ Ended
Spec == Init /\ [][Next]_vars
\* An action constraint for the charts, which end at the first lost track.
NothingLostYet == ~dropped

TypeOK ==
  /\ permits \in 0..3 /\ loader \in {"idle","preparing","done"} /\ made \in 0..Tracks
  /\ {active,next,later,prev,last,mail} \subseteq 0..Tracks
NoPreparedTrackDiscarded == ~dropped
\* Outside a fade, an empty next slot is always being refilled.
NextSlotIsRefilled ==
  loader = "idle" /\ mail = 0 /\ next = 0 /\ prev = 0 => permits > 0
Held == Cardinality({active,next,later,prev,last,mail} \ {0}) + (IF loader = "preparing" THEN 1 ELSE 0)
HoldsAtMostThree == Held <= 3
ForwardHoldsNoHistory == ~history => last = 0
=============================================================================
