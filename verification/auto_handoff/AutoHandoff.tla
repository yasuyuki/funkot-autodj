---------------------------- MODULE AutoHandoff ----------------------------
\* Automatic hand-off from the playing track to the next one: the outro wait,
\* the queue freeze and the phase worker. funkot-core/src/engine.rs.
\* Positions are half bars. An even position is a bar line.
EXTENDS Naturals

CONSTANTS
  Tracks,             \* occurrences the source can deliver
  Arrivals,           \* how much of a track is prepared when the engine first receives it
  MaxEdits,           \* queue edits the host can start
  WaitAfterUpgrade,   \* FALSE is the product: a full track adopted past its outro does not wait for a bar line
  RestoreWait,        \* FALSE reproduces #51
  KeepSoloDecision,   \* FALSE reproduces #50
  ClearOnSoloStart,   \* FALSE reproduces #49
  Alignment,          \* FALSE leaves the phase worker out
  Manual              \* TRUE lets the listener restart, skip and revoke

VARIABLES
  act, pos, stage,    \* playing occurrence, its playhead, how much of it is prepared
  made, nxt,          \* last delivered occurrence, and what the next slot holds of it
  wait, anchor,       \* awaiting_next_at_outro, outro_anchor
  fade,               \* half bars of crossfade left
  frozen, edits,      \* future_fence
  exhausted, finished,
  phase, pair,        \* phase_align_rx / phase_align_ready and the material it was computed for
  began               \* what was wrong with the last automatic crossfade, if anything
vars == <<act,pos,stage,made,nxt,wait,anchor,fade,frozen,edits,exhausted,finished,phase,pair,began>>

Outro(t) == IF t = 1 THEN 2 ELSE 4
End(t) == Outro(t) + 6                   \* three bars of outro
Stages == {"short","long","full"}        \* short: at most its intro; long: past its own outro start
PlayableEnd == CASE stage = "short" -> 1 [] stage = "long" -> Outro(act) + 3 [] OTHER -> End(act)
NoPair == <<0,"none",0,"none">>
Pair == <<act,stage,made,nxt>>
Streaming == nxt \in {"short","long"} \/ stage \in {"short","long"}
EntryReady == nxt \in {"long","full"}    \* auto_entry_ready

Init ==
  /\ act = 0 /\ pos = 0 /\ stage = "none" /\ made = 0 /\ nxt = "none"
  /\ wait = FALSE /\ anchor = 0 /\ fade = 0 /\ frozen = FALSE /\ edits = 0
  /\ exhausted = FALSE /\ finished = FALSE /\ phase = "idle" /\ pair = NoPair /\ began = "ok"

ClearPhase == phase' = "idle" /\ pair' = NoPair

\* drain_loader: Ready
Deliver(k) ==
  /\ ~frozen /\ ~exhausted /\ nxt = "none" /\ made < Tracks
  /\ ~Streaming \/ (act = 1 /\ made = 1)  \* forward_loader prepares the second track beside the first
  /\ made' = made + 1 /\ nxt' = k
  /\ UNCHANGED <<act,pos,stage,wait,anchor,fade,frozen,edits,exhausted,finished,phase,pair,began>>
\* drain_loader: Extend or Upgrade of the queued track
GrowNext(k) ==
  /\ ~frozen /\ nxt \in {"short","long"} /\ (k = "full" \/ (nxt = "short" /\ k = "long"))
  /\ nxt' = k /\ ClearPhase
  /\ UNCHANGED <<act,pos,stage,made,wait,anchor,fade,frozen,edits,exhausted,finished,began>>
\* drain_loader: Extend or Upgrade of the playing track. The next frame decides at once,
\* so an outro wait that it starts belongs to this step.
GrowActive(k) ==
  /\ ~frozen /\ act # 0
  /\ stage \in {"short","long"} /\ (k = "full" \/ (stage = "short" /\ k = "long"))
  /\ stage' = k /\ ClearPhase
  /\ IF /\ k = "full" /\ fade = 0 /\ pos >= Outro(act)
        /\ IF EntryReady THEN WaitAfterUpgrade ELSE ~exhausted
     THEN wait' = TRUE /\ anchor' = Outro(act) ELSE UNCHANGED <<wait,anchor>>
  /\ UNCHANGED <<act,pos,made,nxt,fade,frozen,edits,exhausted,finished,began>>
Exhaust ==
  /\ ~frozen /\ ~exhausted /\ ~Streaming /\ made > 0
  /\ exhausted' = TRUE
  /\ UNCHANGED <<act,pos,stage,made,nxt,wait,anchor,fade,frozen,edits,finished,phase,pair,began>>
LoaderDelivers == \E k \in Arrivals: Deliver(k)
NextGrows == \E k \in {"long","full"}: GrowNext(k)
PlayingTrackGrows == \E k \in {"long","full"}: GrowActive(k)

\* kick_phase_align_if_needed, poll_phase_align
CanAlign == Alignment /\ act # 0 /\ nxt # "none" /\ fade = 0 /\ ~finished
PhaseKick ==
  /\ phase = "idle" /\ CanAlign
  /\ phase' = "computing" /\ pair' = Pair
  /\ UNCHANGED <<act,pos,stage,made,nxt,wait,anchor,fade,frozen,edits,exhausted,finished,began>>
PhaseReply ==
  /\ phase = "computing" /\ phase' = "ready"
  /\ UNCHANGED <<act,pos,stage,made,nxt,wait,anchor,fade,frozen,edits,exhausted,finished,pair,began>>

\* begin_transition(barsInto). A result is used only at the outro start it was computed for.
FadeLength == 2
BarsLeft == (End(act) - pos) \div 2
Verdict(planned) ==
  IF pos < Outro(act) THEN "beforeOutro"
  ELSE IF pos % 2 # 0 THEN "offBar"
  ELSE IF planned # BarsLeft THEN "wrongPlan"
  ELSE IF phase = "ready" /\ pos = Outro(pair[1]) /\ pair # Pair THEN "wrongPair"
  ELSE "ok"
BeginFade(barsInto) ==
  /\ began' = IF began = "ok" THEN Verdict(3 - barsInto) ELSE began
  /\ act' = made /\ stage' = nxt /\ pos' = 0 /\ nxt' = "none"
  /\ fade' = FadeLength /\ wait' = FALSE /\ ClearPhase
  /\ UNCHANGED <<made,anchor,frozen,edits,exhausted,finished>>

\* maybe_start_or_update_transition and try_begin_delayed_transition
CanDecide == act # 0 /\ ~frozen /\ fade = 0 /\ ~finished
AtOutro == stage = "full" /\ pos >= Outro(act)
OutroFade == CanDecide /\ ~wait /\ AtOutro /\ EntryReady
Past == IF pos > anchor THEN pos - anchor ELSE 0
OnAnchorBar == pos >= anchor /\ Past % 2 = 0
DelayedDue == CanDecide /\ wait /\ EntryReady /\ OnAnchorBar
BarsAfterWait == IF 3 >= Past \div 2 THEN 3 - Past \div 2 ELSE 0
DelayedFade == DelayedDue /\ BarsAfterWait >= 2
FadeAtOutro == OutroFade /\ BeginFade(0)
FadeAfterWait == DelayedFade /\ BeginFade(Past \div 2)

\* start_first for the successor of a track that ended
SoloStart ==
  /\ act' = made /\ stage' = nxt /\ pos' = 0 /\ nxt' = "none"
  /\ IF ClearOnSoloStart THEN wait' = FALSE /\ anchor' = 0 /\ ClearPhase
     ELSE UNCHANGED <<wait,anchor,phase,pair>>
  /\ UNCHANGED <<made,fade,frozen,edits,exhausted,finished,began>>
FirstStarts ==
  /\ act = 0 /\ ~frozen /\ ~finished /\ nxt # "none" /\ SoloStart

\* One rendered half bar without an adoption
Plays ==
  /\ act # 0 /\ ~finished /\ ~OutroFade /\ ~DelayedFade /\ pos < PlayableEnd
  /\ pos' = pos + 1
  /\ fade' = IF fade > 0 THEN fade - 1 ELSE 0
  /\ IF CanDecide /\ ~wait /\ AtOutro /\ ~exhausted
     THEN wait' = TRUE /\ anchor' = Outro(act)
     ELSE IF DelayedDue /\ ~KeepSoloDecision THEN wait' = FALSE /\ UNCHANGED anchor
     ELSE UNCHANGED <<wait,anchor>>
  /\ UNCHANGED <<act,stage,made,nxt,frozen,edits,exhausted,finished,phase,pair,began>>
\* The deck holds its last frame while the rest is prepared; a fade still completes.
PreviewRunsOut ==
  /\ act # 0 /\ stage # "full" /\ pos >= PlayableEnd /\ fade > 0 /\ fade' = fade - 1
  /\ UNCHANGED <<act,pos,stage,made,nxt,wait,anchor,frozen,edits,exhausted,finished,phase,pair,began>>
TrackOver == act # 0 /\ stage = "full" /\ pos >= End(act) /\ fade = 0 /\ ~frozen /\ ~finished
SoloAfterEnd == TrackOver /\ nxt # "none" /\ SoloStart
SilenceAfterEnd ==
  /\ TrackOver /\ nxt = "none" /\ ~exhausted
  /\ act' = 0 /\ stage' = "none" /\ pos' = 0
  /\ UNCHANGED <<made,nxt,wait,anchor,fade,frozen,edits,exhausted,finished,phase,pair,began>>
Finishes ==
  /\ ~finished /\ ~frozen /\ exhausted /\ nxt = "none" /\ (TrackOver \/ act = 0)
  /\ finished' = TRUE /\ act' = 0 /\ stage' = "none" /\ pos' = 0
  /\ UNCHANGED <<made,nxt,wait,anchor,fade,frozen,edits,exhausted,phase,pair,began>>

\* begin_future_update, abort_future_update, commit_future_update
Freeze ==
  /\ edits < MaxEdits /\ ~frozen /\ fade = 0 /\ stage \in {"none","full"}
  /\ ~(act # 0 /\ pos >= Outro(act) /\ ~(exhausted /\ nxt = "none"))
  /\ frozen' = TRUE /\ edits' = edits + 1
  /\ UNCHANGED <<act,pos,stage,made,nxt,wait,anchor,fade,exhausted,finished,phase,pair,began>>
RestoreOutroWait ==
  IF RestoreWait /\ act # 0 /\ pos >= Outro(act)
  THEN wait' = TRUE /\ anchor' = Outro(act) ELSE UNCHANGED <<wait,anchor>>
EditCancelled ==
  /\ frozen /\ frozen' = FALSE /\ RestoreOutroWait
  /\ UNCHANGED <<act,pos,stage,made,nxt,fade,edits,exhausted,finished,phase,pair,began>>
\* The host resumes a finished engine after the commit.
EditSaved ==
  /\ frozen /\ frozen' = FALSE /\ RestoreOutroWait
  /\ nxt' = "none" /\ exhausted' = FALSE /\ finished' = FALSE /\ ClearPhase
  /\ UNCHANGED <<act,pos,stage,made,fade,edits,began>>

\* begin_transition_to with an admitted plan. ManualNavigation.tla covers how a plan is admitted.
ManualFade(t,s) ==
  /\ Manual /\ act # 0 /\ ~frozen /\ ~finished /\ pos < PlayableEnd
  /\ act' = t /\ stage' = s /\ pos' = 0 /\ fade' = FadeLength /\ wait' = FALSE /\ ClearPhase
  /\ UNCHANGED <<made,anchor,frozen,edits,exhausted,finished,began>>
YouSkip == nxt # "none" /\ ManualFade(made,nxt) /\ nxt' = "none"
YouRestart == ManualFade(act,stage) /\ UNCHANGED nxt
Revoke ==
  /\ Manual /\ ~frozen /\ nxt # "none" /\ nxt' = "none" /\ ClearPhase
  /\ UNCHANGED <<act,pos,stage,made,wait,anchor,fade,frozen,edits,exhausted,finished,began>>

Done == finished /\ ~frozen /\ UNCHANGED vars
Next ==
  \/ LoaderDelivers \/ NextGrows \/ PlayingTrackGrows \/ Exhaust
  \/ PhaseKick \/ PhaseReply
  \/ FadeAtOutro \/ FadeAfterWait \/ FirstStarts \/ Plays \/ PreviewRunsOut
  \/ SoloAfterEnd \/ SilenceAfterEnd \/ Finishes
  \/ Freeze \/ EditCancelled \/ EditSaved
  \/ YouSkip \/ YouRestart \/ Revoke \/ Done
Spec == Init /\ [][Next]_vars
\* An action constraint for the charts, which end at the first wrong crossfade.
NothingWrongYet == began = "ok"

TypeOK ==
  /\ act \in 0..Tracks /\ made \in 0..Tracks /\ act <= made /\ pos \in 0..10
  /\ stage \in Stages \cup {"none"} /\ nxt \in Stages \cup {"none"}
  /\ (act = 0) = (stage = "none") /\ fade \in 0..FadeLength /\ edits \in 0..MaxEdits
  /\ phase \in {"idle","computing","ready"} /\ (phase = "idle") = (pair = NoPair)
FadeStartsInOutro == began # "beforeOutro"
FadeStartsOnBar == began # "offBar"
FadePlansRemainingBars == began # "wrongPlan"
FadeUsesItsOwnAlignment == began # "wrongPair"
WaitBelongsToThisOutro == wait /\ act # 0 => stage = "full" /\ anchor = Outro(act) /\ pos >= anchor
AlignmentMatchesPair == phase # "idle" /\ fade = 0 => pair = Pair
FinishedOnlyWhenEmpty == finished /\ ~frozen => nxt = "none" /\ exhausted
FreezeKeepsQueue == [][frozen /\ frozen' => <<act,stage,nxt,made,fade>>' = <<act,stage,nxt,made,fade>>]_vars
=============================================================================
