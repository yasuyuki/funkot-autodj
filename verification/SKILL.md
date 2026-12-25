---
name: verify-funkot-transition-geometry
description: Verify Funkot AutoDJ transition geometry, deck admission, asynchronous navigation and first-live lifecycle after changes to planning, markers, loader messages, preview upgrades, source fencing or their Kani and TLC checks.
---
# Verify transition geometry

Use an explicitly selected `funkot-autodj` working-set member. Read its
`AGENTS.md` and `verification/README.md`. The shared editing source is
`agent-rules/skills/verify-funkot-transition-geometry/SKILL.md`; the core's
`verification/SKILL.md` is a byte-identical distribution, reached from its
project instructions. Update the source and distribution together.

Last synchronization with product code is
`7b08c039a9c89966faf32053a2bfff693024a7f0`. This is an audit anchor, not a pin.
Advance it only after reading every intervening change to covered code and
confirming that the verifier still describes the new source. A pass against
stale caller assumptions is not a product proof.

Every change to covered code from the anchor through `424c5d3` has been read.
The anchor stays because two parts of `Engine::new_forward_only`, which the
player uses for normal playback, are outside the navigation and first-live models:

- It discards outgoing PCM in `push_history` and returns slots through
  `release_outgoing_slot`. The models' history, Prev and permit results
  describe only engines that retain history.
- Where `stream_forward` allows it, `stream_next` publishes each later track
  as a growing `Ready`/`Extend` series. The models publish a later track once,
  already complete.

The hand-off models below cover the slot count of the first and the growing next
track of the second. Native regressions remain the only evidence for PCM
identity and for which `Extend` reaches which buffer.

## Covered promises

`funkot-core/src/transition_geometry.rs` is both production and proof source.
`plan_transition` keeps its schedule within the intro/outro budgets for all
independent `u32` fade, intro and outro inputs, including zero and maximum values.
`outro_trigger_bars` keeps its trigger in the track body after the intro. Only
a structural boundary within that body gets an ordering and lead guarantee.
The full 16-bar lead is required whenever it physically fits. Contradictory
boundaries clip to the intro end. Counts are measured from the track end.
`admit_frames` checks arbitrary `u64` lengths and positions. An accepted full
plan keeps its endpoints and continuation horizon within both decks. A simple
plan clips its fade to common remaining material.

The adapter coverage is `engine.rs::bar_to_frames`, `build_manual_plan`,
`commit_manual_plan`, `begin_transition_to`, `begin_transition`, `start_first`,
`finish_prepare`, `Engine::new_with_source`, `Engine::from_prepared`, and
`Engine::from_prepared_first_live`. Inspect every new path that moves
their decks, entries, nudges or endpoints. The full target horizon comes from
the absolute main marker and corrected entry, including a real frame at main.
Manual rejection precedes queue/history consumption and start events.
Automatic fallback discards a rejected correction, then uses a bounded simple
fade or hard cut. Cached derived triggers are normalized by `cache.rs::read_entry`
without changing manual input fields or stored bytes.
These constructors reject non-finite bar durations and durations below
one output frame before starting workers or adopting tracks.

## Run and judge

From the selected core root on Linux x86_64 with Docker and cgroup v2:

```sh
./scripts/check-transition-geometry.sh --setup
./scripts/check-transition-geometry.sh
./dev.sh cargo test -p funkot-core --release --lib
./dev.sh cargo test -p funkot-core --release --test engine --test fade_curve
./work.sh --self-check
```

The proof entry fixes Kani 0.68.0, bundled Rust and CBMC. Its result validator
requires all named harnesses and all covers. No proof uses `kani::assume`;
there are no loops or recursion needing an input-size or unwind bound. Inspect
`summary.json`, `kani.json` and `kani.log`. Timeout, missing/failed checks,
unsupported reachability and unreached covers are failures, not a reduced proof.
The existing 15-minute deadline and 8-GiB cgroup limit bound the verifier process
tree. Keep the per-run revision, source hashes, elapsed time and peak memory.

A failing pure-function assertion is a product bug when its counterexample can
occur in the shared source. A wrong mapping from caller state or a stale absolute
main/horizon assumption is verification drift. Fix that mapping from the code,
then rerun before classifying the product. Preserve the property when fixing a
bug; change it only for an explicitly changed promise and record that evidence.

## Demonstrate detection

Use isolated copies of the actual production source and driver. Never apply
mutations to the product branch. The ordinary entry must pass again afterward.

- Replace `let skip = i.saturating_sub(m)` with `let skip = i`.
  `plan_all_u32` must fail skip-plus-intro and/or overflow checks.
- Replace the trigger's `saturating_add(OUTRO_LEAD_BARS)` with
  `saturating_add(0)`. `trigger_all_u32` must fail the lead requirement.
- Remove `fade_out_end > prev_frames - prev_start` from full frame admission.
  `frame_admission_all_u64` and
  `engine::tests::invalid_manual_correction_keeps_decks_queues_and_events_unchanged`
  must fail. A test that still passes after this break is not acceptance evidence.

The real-engine regressions also distinguish an absolute main at or before PCM
end, reject empty or mismatched prepared PCM, retain exact admitted entry/start,
keep the last one-frame simple fade audible, and reject unrepresentable bar
durations at both engine constructors. Preserve those observable
boundaries when updating the checker after a code change.

## Manual navigation ordering

The navigation coverage is `engine.rs::begin_nav`, `poll_nav_tempo`,
`manual_plan_matches`, `kick_manual_plan_if_idle`, `tick_pending_nav`,
`commit_manual_plan`, `cancel_pending_nav`, `replan_pending_nav`, `drop_prev`, `push_history`,
`apply_upgrade`, `drain_loader`, and the begin/abort/commit future-update methods.
Inspect every new writer of their active/target/history identities, navigation
generation, deadline or future fence. A source change invalidates navigation
through generation; `ManualKey` has no separate source-epoch field.

`funkot-core/src/manual_navigation.rs` is the production decision source.
`verification/manual_navigation.rs` directly imports it. The existing Kani
entry also checks both navigation harnesses and their reachable covers over
arbitrary `u64` frames/generations and optional facts. Preserve exact-start
adoption, exact-at-deadline precedence, a fixed replan deadline, and current
fallback construction. Borrowed identity facts remain an Engine adapter and
must be checked by real Engine regressions.

Run the finite event-order check on Linux with Python 3.12 or later and Java 21:

```sh
python3 -B verification/check_manual_navigation.py --setup
python3 -B verification/check_manual_navigation.py
```

Use the normal clean-checkout entries. They verify a commit archive and refuse
unavailable/malformed revisions, dirty source and nonempty evidence directories.
Read both `summary.json` results and the CI artifacts. Missing results, partial
exploration, unexpected tool bytes, timeout and an undetected mutation fail.
The navigation runner fixes TLC 1.7.4 by hash. `verification/README.md` owns the
bounds, fairness assumptions, transition-to-code table and unproved scope.

Read each TLC result with `/statechart`. Replay a counterexample in real Rust
before calling it a product bug. The accepted-Prev/history-rollover trace is
already replayed by `history_rollover_cancels_an_accepted_previous_navigation`.
Preserve its cancellation and the companion Next/Restart preservation test.

The runner checks generation, exact-start, missing-deadline, old-history and
cancel-on-upgrade variants in isolated model copies. The shared Rust generation/identity/deadline/
start variants must fail completed Kani safety assertions and their named Engine
regressions. `manual_navigation_mutations.py` owns edits and test names; the
native identity variant also disables the independent Engine identity recheck.
A compiler error, a missing test or a timeout is not mutation detection.
The native suite must pass again on the unchanged committed source afterward.

A model mismatch is verification drift. An actual accepted target silently
changing during a pending operation is a product bug. Keep the promise while
repairing either. The stable TLC configuration proves adoption only under its
stated noninterference and progress assumptions. The ordinary configuration checks safety over the complete bounded event
graph; conditional resolution and adoption are checked by the stable configuration.
Neither model covers sound quality, devices, arbitrary-length operation streams,
or first-live lifecycle; that promise has a separate model below.

## First-live lifecycle

Inspect `prepare_live`, `loader_main_mode`, `forward_loader`, `stream_next`,
`send_msg`, `drain_loader`, `apply_matching_upgrade`,
`apply_queued_first_live_upgrade`, `await_preview_upgrade`,
`revoke_next`, `start_first`, `push_history`, `retire_active`, accepted Prev,
and future receiver exchange. The private `first_live.rs` predicates are
imported directly by the existing Kani entry. Its four harnesses cover Upgrade
admission, wait classification, failed-attempt permit transfer and unfinished
output counts, with 7, 8, 2 and 4 reachable covers. Caller path/index, Weak PCM identity and failure-stage
facts remain native adapters.

Ready transfers one preparation slot to its buffer. Upgrade owns no extra slot.
The private Failed payload distinguishes BeforeReady from AfterPreview(Weaks).
The latter releases nothing, even if `revoke_next` already returned the slot.
It names every preview PCM the producer sent, whether or not the Engine
adopted it. Its Weaks track terminal PCM through
queued/active/history and source changes without retaining the large payload. Do not infer this ownership from whether
a matching deck happens to remain when failure is drained. Do not clear a
retained terminal history merely because the receiver generation changed.
Ordinary later failures release their own untransferred slots even when a
looping source reuses the earlier path/index.

Only an unfailed non-head preview can accept a same-occurrence Upgrade: the
full track, or a bridge, which is a non-head preview longer than the target.
The bridge still awaits the full track and does not set
`is_first_live_full_ready`. A full first track sets it, and after a skip so does
a full successor once it is active; completing a queued successor does not.
`Extend` must also name the exact PCM it replaces, because a repeated track can
hold the same path and index in the active and next slots at once. Duplicates
cannot replace adopted full PCM or
restart its fade, and an equal, shorter or head-only preview cannot replace a
preview or bridge. A final failure
preserves the audible preview tail, then ends that deck at EOF without waiting
for global Exhausted. Realtime and staged replay never select sleeping polling.
Stop remains terminal; offline polling holds an exclusive Engine borrow and
cannot assume a concurrently callable stop method.

Ending a deck does not end playback while a live source prepares its successor.
`waiting_output_frames` checks every `usize` remaining count: an unfinished
render writes all remaining frames, and zero is allowed only when finished or
nothing remains. Native regressions check a positive silent result and matching
render_frame advance at EOF, preserved PCM prefix for mid-chunk EOF, delayed
Ready recovery, and true final partial/zero output. Preserve the valid nonempty
buffer precondition. A final partial chunk can be positive even when finished;
do not claim the reverse implication for the whole render method.
The finite model observes internal finished, not the public return count. This
Kani/native adapter keeps a zero-terminating caller from abandoning its fair
render/drain continuation. A premature-zero mutation must fail both checks.

Use the existing TLC entry with a separate profile:

```sh
python3 -B verification/check_manual_navigation.py --setup
python3 -B verification/check_manual_navigation.py --model first-live
```

Read all three complete results: legal FIFO safety, conditional stable progress,
and separately injected Upgrade robustness. `verification/README.md` owns the
finite bounds, fairness assumptions, transition mapping and excluded behavior.
For the first track `prepare_live` sends up to three previews before the full
track: a streamed prefix, the complete head, and a longer bridge when
`first_live_bridge_frames` says the full track would not be ready in time. The
prefix needs pitch-preserving rendering. Provenance capture sends only the head
and the full track. The first `Ready` lets `forward_loader` admit later tracks,
so their messages interleave with the first track's upgrades; `Exhausted` still
waits for the last of them. A replacement worker has no first-live track.
Reassess the model's two bridge stages if the producer may send more previews.
The model leaves the bridge choice nondeterministic; no test forces its timing
in `prepare_first_live`, so the R4 diagnostics `preview_upgrades` and
`preview_wait_frames` are the evidence that the producer sends it. Generation isolation is receiver/channel ownership, not a
fictional generation field in the message.

Preserve real Engine regressions for final failure followed by later Ready,
revocation before failure, terminal history restoration, exact PCM/fade identity,
head-only, stopped/missing-upgrade behavior, and recorded recipe recreation.
`first_live_mutations.py` owns production mutations and named native adapters.
Occurrence, preview stage, bridge stage, bridge admission, terminal admission
and permit variants must fail both Kani and their Engine assertions. Stop/realtime wait variants must fail Kani;
the native entry has additional independent guards. Breaking receiver exchange
must fail its real Engine test. Misclassifying the producer after Ready must
fail the synthetic producer adapter. Removing the outro-wait guard
(`first_live_outro_wait`) must fail
`preview_end_before_upgrade_does_not_arm_the_outro_transition`. Ignoring the PCM
that `Extend` names (`first_live_stream_identity`) must fail
`repeated_track_extensions_follow_their_own_pcm`. Model variants
separately break receiver, permit, terminal retention, bridge identity in the
final failure (`ReportBridge`), failed EOF resolution, stage, bridge length
(`CheckBridgeExtends`) and occurrence.
Unsupported Ready/Failed duplication and premature Exhausted are separate
transport-assumption diagnostics, not reachable product bugs or promises of
unreliable-channel progress. Keep their counterexamples distinct from the
passing legal model and Upgrade robustness checks.
Tool failures, compiler errors, timeouts and zero selected tests never qualify.
Read counterexamples with `/statechart` and replay applicable traces in Rust.

## Automatic solo starts

`engine.rs::start_first` starts a new occurrence. It clears the outgoing
outro wait, anchor and active/next phase receiver or result before scheduling
alignment for the new pair. The `natural_handoff_tests` Engine regressions
cover a successor after silence or on the outgoing track's final frame,
the successor's own outro countdown and transition frame, and repeated
path/index/marker values with ready or pending old phase work. They also check
adoption of the actual new phase-worker result in realtime mode.

A preview or bridge awaiting its full track (`PreparedTrack::awaits_upgrade`)
never starts, arms or resumes the outro wait: its markers end at the preview's
end, not at the track's outro. After the full track arrives, the outro is the
full track's. As the incoming track, a preview can be mixed in once it holds
more than its whole intro (`auto_entry_ready`); a shorter one delays the
transition until an `Extend` makes it long enough.

After a future-update abort or commit, an active non-head occurrence already in
its outro resumes delayed adoption on the outro bar grid with the remaining
budget. The `future_update_after_outro` regressions cover abort, commit and
last-track append, reduced full plans, and a solo EOF handoff when no fade pair
fits. The delayed wait remains until that occurrence ends.

## Hand-off and preparation slots

```sh
python3 -B verification/check_manual_navigation.py --model hand-off
```

`AutoHandoff.tla` models the outro wait, the future fence, the phase worker and
solo starts. Compare it with `maybe_start_or_update_transition`,
`try_begin_delayed_transition`, `begin_transition`, `start_first`,
`resume_future_adoption`, `kick_phase_align_if_needed`, `poll_phase_align` and
every writer of `awaiting_next_at_outro`, `outro_anchor` and the phase fields.
`PreparationSlots.tla` models permits. Compare it with `push_history`,
`release_outgoing_slot`, `arm_third_permit_if_needed`, `abort_active_transition`,
`push_front_next`, `take_next`, `execute_jump`, `commit_future_update`, the
`Ready` branch of `drain_loader` and every caller of `release_permit`.

`KNOWN_FINDINGS` in the runner lists the rules that the product breaks today.
An expected counterexample there is an open bug, not a pass. When a fix lands,
flip its constant in the committed configuration and remove the entry.
`verification/README.md` owns the bounds, the charts and the excluded behavior.
Keep the native regressions above: the models use bars, not frames or PCM.

## Limits and result record

The numeric proof does not verify floating-point conversion or that its caller
passes the correct musical marker. Those adapters are covered by engine
regressions. First-live readiness, upgrade adoption, preparation identities and
preview wait use the separate bounded model and real-engine regressions above,
outside the integer geometry proofs.
Phase scores, musical bar identity, click freedom, real music,
devices, realtime schedules, OS behavior and the #22 candidate-selection
question remain outside the proof. Run normal workspace checks and real-track
rendering as required by `AGENTS.md`; report unavailable input explicitly.

Record geometry results in `funkot-autodj` Issue #26 and navigation results in
Issue #41 and first-live results in Issue #42, including counterexamples,
mutations, exact source/CI commits and
unproved scope. Keep private paths, raw diagnostics
and per-file hashes in private evidence; link public CI artifacts for shared
logs. After changes that skipped this check, use
`maintain-formal-verification-skill` to classify each result as in sync, updated,
bug or blocked. Verification updates belong in a separate commit from product
fixes.
