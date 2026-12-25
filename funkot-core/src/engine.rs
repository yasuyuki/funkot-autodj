//! Two-deck mixing engine and bar-grid transition scheduler.
//!
//! Pull-based: a loader thread prepares tracks offline; [`Engine::render`] only
//! mixes pre-rendered buffers. It does not block on first-track prepare (silence
//! until Ready). If a head preview is exhausted before Upgrade: offline/tests
//! spin-wait (default); realtime hosts ([`Engine::set_realtime`]) emit silence
//! so the audio callback never sleeps.
//!
//! Transition phase-align runs on a worker thread once the next track is ready,
//! and finished decks / prepared buffers are dropped off-thread, so the live
//! callback does not stall on kick/hat search or multi-megabyte `free` under
//! load. Realtime automatic transitions fall back to the nominal entry when the
//! worker is late (no in-callback align); offline render still computes sync.

#[cfg(test)]
use std::cell::Cell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::warn;
use sha2::{Digest, Sha256};

use crate::analysis::{local_grid_continuous, local_sync_span, refine_groove_phase};
use crate::filter::StereoHighPass;
use crate::first_live::{self, FailedPermit, PreviewWait};
use crate::pcm::{Interleaved, Pcm};
use crate::stretch::{self, position_scale};
use crate::{cache, decode, EngineOptions, Error, Result, BEATS_PER_BAR, MAIN_GAP_BARS};

/// Live skip / rewind request (CLI / host). Multiple presses are coalesced by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NavAction {
    /// Left ×1: transition to the current track's normal entry.
    RestartCurrent,
    /// Left ×2: transition to the previous track's normal entry.
    TransitionToPrev,
    /// Left ×3: jump immediately to the previous track's intro.
    JumpToPrevIntro,
    /// Right ×1: transition to the next track's normal entry.
    TransitionToNext,
    /// Right ×2: jump immediately to the next track's intro.
    JumpToNextIntro,
}

/// Events emitted by the engine (and loader failures).
///
/// `entry_frame_out` is the phase-corrected and clamped start frame actually
/// adopted by the deck in the stretched/output domain. Convert it to seconds
/// with [`EngineOptions::output_sample_rate`].
#[derive(Debug, Clone)]
pub enum EngineEvent {
    TrackStarted {
        index: usize,
        path: PathBuf,
        entry_frame_out: u64,
    },
    /// `navigation` is the request this transition carries out, or `None` when
    /// the engine started it on its own at the outro.
    TransitionStarted {
        from: PathBuf,
        to: PathBuf,
        entry_frame_out: u64,
        navigation: Option<NavAction>,
    },
    TrackFailed {
        index: usize,
        path: PathBuf,
        message: String,
    },
    Finished,
}

/// Most recent replacement of a playing head preview with its full buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PreviewUpgrade {
    pub playlist_index: usize,
    pub playhead: u64,
    pub preview_frames: u64,
    pub render_frame: u64,
    pub evidence: Option<FirstLiveReplayEvidence>,
}

/// Cumulative per-engine diagnostics for first-track preview rendering.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderDiagnostics {
    pub preview_wait_frames: u64,
    pub preview_upgrades: u64,
    pub last_preview_upgrade: Option<PreviewUpgrade>,
}

/// Offline-rendered track ready for the mix bus.
///
/// Samples are interleaved stereo f32 at [`EngineOptions::output_sample_rate`],
/// already time-stretched so intro BPM ≈ [`EngineOptions::target_bpm`].
/// Analysis frame indices are mapped with
/// [`crate::stretch::position_scale`] `(out_frames / in_frames)`.
#[derive(Debug, Clone)]
pub struct PreparedTrack {
    pub path: PathBuf,
    pub playlist_index: usize,
    /// Interleaved stereo, held as 16-bit ([`Pcm`]); shared so render never copies the buffer.
    pub samples: Arc<Pcm>,
    pub frames: u64,
    /// First downbeat in the stretched/output domain.
    pub first_downbeat_out: u64,
    /// Outro start on the intro-propagated bar grid (transition trigger).
    pub outro_start_out: u64,
    /// End-anchored outro (±half-beat refined). May disagree with
    /// [`Self::outro_start_out`] by ~1 beat when intro/outro analysis grids drift;
    /// [`align_next_entry_with_phase_hypotheses`] picks the better sync at mix time.
    pub outro_end_anchored_out: u64,
    pub intro_bars: u32,
    pub outro_bars: u32,
    /// Linear gain from analysis (`10^(gain_db/20)`), or 1.0 when disabled.
    pub gain_linear: f32,
    /// Head-only preview for first live track; full buffer arrives via loader upgrade.
    pub preview: bool,
    /// Labeling mode: only `first_downbeat..+head_secs` was decoded/stretched.
    /// Implies `preview == true`; never receives an Upgrade.
    pub head_only: bool,
}

impl PreparedTrack {
    /// A first-track preview still waiting for its full buffer. Its markers stop at the
    /// preview's end, which is not the track's outro, so it never starts a transition.
    pub(crate) fn awaits_upgrade(&self) -> bool {
        self.preview && !self.head_only
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FirstLiveReplayEvidence {
    pub playlist_index: usize,
    pub build_revision: [u8; 20],
    pub decoded_input_sha256: [u8; 32],
    pub preview_prepared_sha256: [u8; 32],
    pub full_prepared_sha256: [u8; 32],
    pub preparation_sha256: [u8; 32],
    pub preview_used_provisional: bool,
}

impl FirstLiveReplayEvidence {
    pub fn is_comparable(&self) -> bool {
        self.build_revision != [0; 20]
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FirstLiveReplaySchedule {
    pub ready_at_render_frame: u64,
    pub upgrade_at_render_frame: Option<u64>,
    pub upgrade_adoption: Option<FirstLiveReplayUpgradeAdoption>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FirstLiveReplayUpgradeAdoption {
    Queued,
    Active,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FirstLivePreparation {
    intro_bpm_bits: [u8; 8],
    first_downbeat: u64,
    outro_start: u64,
    intro_bars: u32,
    outro_bars: u32,
    gain_db_bits: [u8; 8],
}

impl FirstLivePreparation {
    fn from_analysis(analysis: &crate::TrackAnalysis) -> Self {
        Self {
            intro_bpm_bits: analysis.intro_bpm.to_bits().to_le_bytes(),
            first_downbeat: analysis.first_downbeat,
            outro_start: analysis.outro_start,
            intro_bars: analysis.intro_bars,
            outro_bars: analysis.outro_bars,
            gain_db_bits: analysis.gain_db.to_bits().to_le_bytes(),
        }
    }
    fn intro_bpm(&self) -> f64 {
        f64::from_bits(u64::from_le_bytes(self.intro_bpm_bits))
    }
    fn gain_db(&self) -> f64 {
        f64::from_bits(u64::from_le_bytes(self.gain_db_bits))
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct FirstLiveReplayRecipe {
    occurrence_index: usize,
    decoded_input_sha256: [u8; 32],
    input_sample_rate: u32,
    input_frames: u64,
    preview: FirstLivePreparation,
    full: FirstLivePreparation,
    has_preview: bool,
    preview_used_provisional: bool,
}

#[derive(serde::Deserialize)]
struct FirstLiveReplayRecipeWire {
    occurrence_index: usize,
    decoded_input_sha256: [u8; 32],
    input_sample_rate: u32,
    input_frames: u64,
    preview: FirstLivePreparation,
    full: FirstLivePreparation,
    has_preview: bool,
    preview_used_provisional: bool,
}

impl FirstLiveReplayRecipe {
    /// Whether production emitted a separate head preview before the full track.
    pub fn has_preview(&self) -> bool {
        self.has_preview
    }

    pub fn from_recorded_json(json: &[u8]) -> Result<Self> {
        let wire: FirstLiveReplayRecipeWire = serde_json::from_slice(json)
            .map_err(|e| Error::Engine(format!("invalid first-live recipe: {e}")))?;
        let recipe = Self {
            occurrence_index: wire.occurrence_index,
            decoded_input_sha256: wire.decoded_input_sha256,
            input_sample_rate: wire.input_sample_rate,
            input_frames: wire.input_frames,
            preview: wire.preview,
            full: wire.full,
            has_preview: wire.has_preview,
            preview_used_provisional: wire.preview_used_provisional,
        };
        recipe.validate()?;
        Ok(recipe)
    }

    fn validate(&self) -> Result<()> {
        if self.input_sample_rate == 0 || self.input_frames == 0 {
            return Err(Error::Engine(
                "invalid first-live recipe input geometry".into(),
            ));
        }
        for snapshot in [&self.preview, &self.full] {
            if !snapshot.intro_bpm().is_finite()
                || snapshot.intro_bpm() <= 0.0
                || !snapshot.gain_db().is_finite()
            {
                return Err(Error::Engine("invalid first-live recipe analysis".into()));
            }
        }
        Ok(())
    }
}

pub struct PreparedFirstLive {
    initial: PreparedTrack,
    full: Option<PreparedTrack>,
    evidence: FirstLiveReplayEvidence,
    recipe: Arc<FirstLiveReplayRecipe>,
}

/// Atomic producer-completed observation for capture writers.
#[derive(Clone)]
pub struct FirstLiveReplayObservation {
    pub ready_at_render_frame: u64,
    pub evidence: FirstLiveReplayEvidence,
    pub recipe: Arc<FirstLiveReplayRecipe>,
    /// Actual adoption before first playback, if the full buffer replaced a
    /// queued preview. Active adoption is reported by `PreviewUpgrade`.
    pub queued_upgrade_at_render_frame: Option<u64>,
}

struct FirstLiveProvenance {
    evidence: FirstLiveReplayEvidence,
    recipe: Arc<FirstLiveReplayRecipe>,
}

pub use crate::transition_geometry::{plan_transition, TransitionPlan};

/// Linear fade-in gain over `n` frames at frame index `i` (`i` in `0..n`).
///
/// Uses the full span with bit-exact endpoints: `i == 0` → `0.0`,
/// `i == n - 1` → `1.0`. Denominator is `n - 1` so every frame participates.
/// `n == 0` or `n == 1` → instant full (`1.0`).
#[inline]
pub fn fade_in_gain(i: u64, n: u64) -> f32 {
    if n <= 1 {
        return 1.0;
    }
    if i == 0 {
        return 0.0;
    }
    if i >= n - 1 {
        return 1.0;
    }
    (i as f32) / ((n - 1) as f32)
}

/// Linear fade-out gain over `n` frames at frame index `i` (`i` in `0..n`).
///
/// Uses the full span with bit-exact endpoints: `i == 0` → `1.0`,
/// `i == n - 1` → `0.0`. `n == 0` or `n == 1` → instant silent (`0.0`).
#[inline]
pub fn fade_out_gain(i: u64, n: u64) -> f32 {
    if n <= 1 {
        return 0.0;
    }
    if i == 0 {
        return 1.0;
    }
    if i >= n - 1 {
        return 0.0;
    }
    1.0 - (i as f32) / ((n - 1) as f32)
}

#[inline]
fn bar_to_frames(bars: u32, bar_frames: f64) -> u64 {
    (f64::from(bars) * bar_frames).round() as u64
}

const PHASE_ALIGN_HOP: usize = 256;
pub(crate) const PHASE_ALIGN_BARS: u32 = 8;
const PHASE_ALIGN_HAT_WEIGHT: f64 = 0.40;
const PHASE_ALIGN_FINE_BEATS: f64 = 0.5;
const PHASE_ALIGN_MIN_CORR: f64 = 0.45;
const HEAD_DECLICK_SECS: f64 = 0.010;
const OUTRO_TAIL_ANCHOR_BARS: u32 = 4;

#[cfg(test)]
thread_local! {
    static PHASE_ALIGN_CALLS_ON_THREAD: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
fn reset_phase_align_calls_on_thread() {
    PHASE_ALIGN_CALLS_ON_THREAD.with(|calls| calls.set(0));
}

#[cfg(test)]
fn phase_align_calls_on_thread() -> u64 {
    PHASE_ALIGN_CALLS_ON_THREAD.with(Cell::get)
}

/// Micro-align `next_entry` to the previous outro's kick-band energy phase.
///
/// Only searches within ±[`PHASE_ALIGN_FINE_BEATS`] of the marker-derived
/// entry. Bar identity stays with analysis markers (file-end outro / intro
/// downbeat); kick-energy xcorr cannot resolve mod-4 bar phase on machine
/// rhythm. Rejects edge-clamped adjustments that would slam entry to 0.
pub fn align_next_entry_to_prev(
    prev_interleaved: &[f32],
    prev_start: u64,
    next_interleaved: &[f32],
    next_entry: u64,
    sample_rate: u32,
    beat_frames: f64,
) -> u64 {
    align_next_entry_scored(
        prev_interleaved,
        prev_start,
        next_interleaved,
        next_entry,
        sample_rate,
        beat_frames,
    )
    .0
}

#[derive(Clone, Copy)]
struct PhaseAlignGeometry {
    hops_per_beat: f64,
    max_lag_hops: usize,
    win_hops: usize,
    need_frames: usize,
    need_hops: usize,
}

fn phase_align_geometry(
    prev_frames: usize,
    prev_start: u64,
    next_frames: usize,
    next_entry: u64,
    sample_rate: u32,
    beat_frames: f64,
) -> Option<PhaseAlignGeometry> {
    if sample_rate == 0
        || !(beat_frames.is_finite() && beat_frames > 1.0)
        || prev_frames < PHASE_ALIGN_HOP * 4
        || next_frames < PHASE_ALIGN_HOP * 4
    {
        return None;
    }
    let hops_per_beat = beat_frames / PHASE_ALIGN_HOP as f64;
    if !(hops_per_beat.is_finite() && hops_per_beat > 1.0) {
        return None;
    }
    let max_lag_hops = (PHASE_ALIGN_FINE_BEATS * hops_per_beat).floor() as usize;
    let full_win_hops = ((PHASE_ALIGN_BARS as f64) * f64::from(BEATS_PER_BAR) * hops_per_beat)
        .round()
        .max(16.0) as usize;
    let full_need_frames = (full_win_hops + max_lag_hops) * PHASE_ALIGN_HOP;
    let avail = prev_frames
        .saturating_sub(prev_start as usize)
        .min(next_frames.saturating_sub(next_entry as usize));
    let (win_hops, need_frames) = if avail >= full_need_frames {
        (full_win_hops, full_need_frames)
    } else {
        let min_lag_frames = max_lag_hops * PHASE_ALIGN_HOP;
        let min_win_frames = (2.0 * beat_frames).round() as usize;
        if avail < min_lag_frames + min_win_frames {
            return None;
        }
        let w_hops = ((avail - min_lag_frames) / PHASE_ALIGN_HOP).max(8);
        (w_hops, (w_hops + max_lag_hops) * PHASE_ALIGN_HOP)
    };
    Some(PhaseAlignGeometry {
        hops_per_beat,
        max_lag_hops,
        win_hops,
        need_frames,
        need_hops: need_frames / PHASE_ALIGN_HOP,
    })
}

fn phase_envelopes(mono: &[f32], sample_rate: u32) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let kick = band_energy_envelope(mono, sample_rate, PHASE_ALIGN_HOP, BandKind::Kick);
    let hat = band_energy_envelope(mono, sample_rate, PHASE_ALIGN_HOP, BandKind::Hat);
    let groove = kick
        .iter()
        .zip(&hat)
        .map(|(kick, hat)| kick + PHASE_ALIGN_HAT_WEIGHT * hat)
        .collect();
    (kick, hat, groove)
}

pub(crate) struct PreparedPhaseReference {
    prev_frames: usize,
    prev_start: u64,
    sample_rate: u32,
    beat_frames: f64,
    kick: Vec<f64>,
    hat: Vec<f64>,
    groove: Vec<f64>,
}

impl PreparedPhaseReference {
    pub(crate) fn new(
        prev_interleaved: &(impl Interleaved + ?Sized),
        prev_start: u64,
        sample_rate: u32,
        beat_frames: f64,
    ) -> Option<Self> {
        let prev_frames = prev_interleaved.sample_count() / 2;
        if sample_rate == 0
            || !(beat_frames.is_finite() && beat_frames > 1.0)
            || prev_frames < PHASE_ALIGN_HOP * 4
        {
            return None;
        }
        let hops_per_beat = beat_frames / PHASE_ALIGN_HOP as f64;
        if !(hops_per_beat.is_finite() && hops_per_beat > 1.0) {
            return None;
        }
        let max_lag_hops = (PHASE_ALIGN_FINE_BEATS * hops_per_beat).floor() as usize;
        let win_hops = ((PHASE_ALIGN_BARS as f64) * f64::from(BEATS_PER_BAR) * hops_per_beat)
            .round()
            .max(16.0) as usize;
        let max_frames = (win_hops + max_lag_hops) * PHASE_ALIGN_HOP;
        let cached_frames = prev_frames
            .saturating_sub(prev_start as usize)
            .min(max_frames);
        let mono = mono_slice(prev_interleaved, prev_start as usize, cached_frames);
        let (kick, hat, groove) = phase_envelopes(&mono, sample_rate);
        Some(Self {
            prev_frames,
            prev_start,
            sample_rate,
            beat_frames,
            kick,
            hat,
            groove,
        })
    }

    pub(crate) fn align(
        &self,
        next_interleaved: &(impl Interleaved + ?Sized),
        next_entry: u64,
    ) -> (u64, f64, u64) {
        align_next_entry_with_reference(self, next_interleaved, next_entry)
    }
}

/// Like [`align_next_entry_to_prev`], returning `(entry, score, prev_nudge_frames)`.
///
/// `prev_nudge_frames` is a small forward skip on the previous playhead when the
/// next track cannot move earlier (intro already at the file head). Same relative
/// phase as decreasing entry, without inventing ±1 beat of bar identity.
pub fn align_next_entry_scored(
    prev_interleaved: &(impl Interleaved + ?Sized),
    prev_start: u64,
    next_interleaved: &(impl Interleaved + ?Sized),
    next_entry: u64,
    sample_rate: u32,
    beat_frames: f64,
) -> (u64, f64, u64) {
    let prev_frames = prev_interleaved.sample_count() / 2;
    let next_frames = next_interleaved.sample_count() / 2;
    let Some(geometry) = phase_align_geometry(
        prev_frames,
        prev_start,
        next_frames,
        next_entry,
        sample_rate,
        beat_frames,
    ) else {
        return (next_entry, 0.0, 0);
    };
    let prev_mono = mono_slice(prev_interleaved, prev_start as usize, geometry.need_frames);
    let next_mono = mono_slice(next_interleaved, next_entry as usize, geometry.need_frames);
    if prev_mono.len() < geometry.need_frames || next_mono.len() < geometry.need_frames {
        return (next_entry, 0.0, 0);
    }
    let (prev_kick, prev_hat, prev_groove) = phase_envelopes(&prev_mono, sample_rate);
    let (next_kick, next_hat, next_groove) = phase_envelopes(&next_mono, sample_rate);
    align_next_entry_from_envelopes(
        next_entry,
        prev_frames,
        prev_start,
        next_frames,
        beat_frames,
        geometry,
        &prev_kick,
        &prev_hat,
        &prev_groove,
        &next_kick,
        &next_hat,
        &next_groove,
    )
}

fn align_next_entry_with_reference(
    reference: &PreparedPhaseReference,
    next_interleaved: &(impl Interleaved + ?Sized),
    next_entry: u64,
) -> (u64, f64, u64) {
    let prev_frames = reference.prev_frames;
    let next_frames = next_interleaved.sample_count() / 2;
    let Some(geometry) = phase_align_geometry(
        prev_frames,
        reference.prev_start,
        next_frames,
        next_entry,
        reference.sample_rate,
        reference.beat_frames,
    ) else {
        return (next_entry, 0.0, 0);
    };
    let next_mono = mono_slice(next_interleaved, next_entry as usize, geometry.need_frames);
    if next_mono.len() < geometry.need_frames {
        return (next_entry, 0.0, 0);
    }
    let (next_kick, next_hat, next_groove) = phase_envelopes(&next_mono, reference.sample_rate);
    align_next_entry_from_envelopes(
        next_entry,
        prev_frames,
        reference.prev_start,
        next_frames,
        reference.beat_frames,
        geometry,
        &reference.kick,
        &reference.hat,
        &reference.groove,
        &next_kick,
        &next_hat,
        &next_groove,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "two decks' positions and envelope triples"
)]
fn align_next_entry_from_envelopes(
    next_entry: u64,
    prev_frames: usize,
    prev_start: u64,
    next_frames: usize,
    beat_frames: f64,
    geometry: PhaseAlignGeometry,
    prev_kick: &[f64],
    prev_hat: &[f64],
    prev_groove: &[f64],
    next_kick: &[f64],
    next_hat: &[f64],
    next_groove: &[f64],
) -> (u64, f64, u64) {
    if prev_kick.len() < geometry.need_hops
        || prev_hat.len() < geometry.need_hops
        || prev_groove.len() < geometry.need_hops
        || next_kick.len() < geometry.need_hops
        || next_hat.len() < geometry.need_hops
        || next_groove.len() < geometry.need_hops
    {
        return (next_entry, 0.0, 0);
    }
    let fine_radius = geometry.max_lag_hops as i64;
    let best_lag = |prev_env: &[f64], next_env: &[f64]| {
        let xcorr = |lag: i64| energy_xcorr_at_win(prev_env, next_env, lag, geometry.win_hops);
        let mut lag_hops = 0i64;
        let mut fine_corr = xcorr(0);
        for lag in -fine_radius..=fine_radius {
            let c = xcorr(lag);
            if c > fine_corr {
                fine_corr = c;
                lag_hops = lag;
            }
        }
        (lag_hops, fine_corr)
    };

    let (lag_kick, corr_kick) = best_lag(prev_kick, next_kick);
    let (lag_hat, corr_hat) = best_lag(prev_hat, next_hat);

    let (lag_groove, corr_groove) = best_lag(prev_groove, next_groove);

    let disagree_hops = (0.25 * geometry.hops_per_beat).round().max(1.0) as i64;
    let (lag_hops, fine_corr) = if corr_kick.is_finite()
        && corr_hat.is_finite()
        && corr_kick >= PHASE_ALIGN_MIN_CORR
        && corr_hat >= PHASE_ALIGN_MIN_CORR
        && (lag_kick - lag_hat).abs() > disagree_hops
    {
        (lag_kick, corr_kick)
    } else if corr_groove.is_finite() && corr_groove >= PHASE_ALIGN_MIN_CORR {
        (lag_groove, corr_groove)
    } else if corr_kick.is_finite() && corr_kick >= PHASE_ALIGN_MIN_CORR {
        (lag_kick, corr_kick)
    } else {
        return (next_entry, 0.0, 0);
    };

    let lag_frames = lag_hops.saturating_mul(PHASE_ALIGN_HOP as i64);
    if lag_frames >= 0 {
        let want = lag_frames as u64;
        if want > next_entry {
            let nudge = want
                .min((PHASE_ALIGN_FINE_BEATS * beat_frames).round() as u64)
                .min(prev_frames.saturating_sub(prev_start as usize + geometry.need_frames) as u64);
            return (next_entry, fine_corr, nudge);
        }
        let adjusted = next_entry - want;
        if adjusted == 0 && next_entry > 0 && want > 0 {
            let nudge = want
                .min((PHASE_ALIGN_FINE_BEATS * beat_frames).round() as u64)
                .min(prev_frames.saturating_sub(prev_start as usize + geometry.need_frames) as u64);
            return (next_entry, fine_corr, nudge);
        }
        (adjusted, fine_corr, 0)
    } else {
        let adjusted = next_entry
            .saturating_add((-lag_frames) as u64)
            .min(next_frames.saturating_sub(1) as u64);
        if adjusted + 1 >= next_frames as u64 && next_entry + 1 < next_frames as u64 {
            return (next_entry, fine_corr, 0);
        }
        (adjusted, fine_corr, 0)
    }
}

/// Align next entry: sub-beat phase hypotheses, then mod-4 bar identity.
///
/// Transition still triggers on the intro-grid playhead (`prev_start`). When that
/// grid disagrees with the end-anchored outro by a substantial fraction of a beat,
/// the matching next entry is near `nominal + (grid - end_anchored)`.
///
/// Stage 1 — phase: both hypotheses are micro-aligned (±0.5 beat); end wins only
/// when its kick/groove score is clearly better. Ties keep intro-grid.
///
/// Stage 2 — bar identity: from each phase nominal, try whole-beat offsets
/// `{0,1,2,3}` and re-micro-align. Kick-only coarse ±1/±2 search is not used.
/// Scoring uses the same kick+hat groove as micro-align; a non-zero offset must
/// clearly beat `(grid,0)`.
///
/// Returns `(next_entry, prev_nudge_frames)` — the nudge skips a few frames of
/// the previous deck when next cannot move earlier (intro already at head).
#[allow(
    clippy::too_many_arguments,
    reason = "public signature used by diagnostics"
)]
pub fn align_next_entry_with_phase_hypotheses(
    prev_interleaved: &(impl Interleaved + ?Sized),
    prev_start: u64,
    next_interleaved: &(impl Interleaved + ?Sized),
    nominal_entry: u64,
    outro_intro_grid: u64,
    outro_end_anchored: u64,
    sample_rate: u32,
    beat_frames: f64,
) -> (u64, u64) {
    #[cfg(test)]
    PHASE_ALIGN_CALLS_ON_THREAD.with(|calls| calls.set(calls.get() + 1));
    const SCORE_EPS: f64 = 0.02;

    let next_frames = (next_interleaved.sample_count() / 2) as u64;
    let mut phase_nominals = vec![nominal_entry];
    let delta = outro_intro_grid as i64 - outro_end_anchored as i64;
    if delta.abs() >= 48 {
        let nominal_end = if delta >= 0 {
            nominal_entry.saturating_add(delta as u64)
        } else {
            nominal_entry.saturating_sub((-delta) as u64)
        }
        .min(next_frames.saturating_sub(1));
        if nominal_end != nominal_entry {
            phase_nominals.push(nominal_end);
        }
    }

    let Some(reference) =
        PreparedPhaseReference::new(prev_interleaved, prev_start, sample_rate, beat_frames)
    else {
        return (nominal_entry, 0);
    };

    let (mut best_entry, mut best_score, mut best_nudge) =
        reference.align(next_interleaved, nominal_entry);

    for (hyp_i, &base) in phase_nominals.iter().enumerate() {
        for bar_off in 0u32..BEATS_PER_BAR {
            if hyp_i == 0 && bar_off == 0 {
                continue;
            }
            let cand = base
                .saturating_add(((f64::from(bar_off)) * beat_frames).round() as u64)
                .min(next_frames.saturating_sub(1));
            if cand == base && bar_off > 0 {
                continue;
            }
            let (entry, score, nudge) = reference.align(next_interleaved, cand);
            if score > best_score + SCORE_EPS {
                best_entry = entry;
                best_score = score;
                best_nudge = nudge;
            }
        }
    }

    (best_entry, best_nudge)
}

fn mono_slice(interleaved: &(impl Interleaved + ?Sized), start: usize, n: usize) -> Vec<f32> {
    let frames = interleaved.sample_count() / 2;
    let end = start.saturating_add(n).min(frames);
    if start >= end {
        return Vec::new();
    }
    interleaved
        .window(start * 2..end * 2)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| 0.5 * (s[0] + s[1]))
        .collect()
}

#[derive(Clone, Copy)]
enum BandKind {
    Kick,
    Hat,
}

fn band_energy_envelope(mono: &[f32], sample_rate: u32, hop: usize, kind: BandKind) -> Vec<f64> {
    let filtered = match kind {
        BandKind::Kick => biquad_lowpass_mono(mono, sample_rate, 150.0),
        BandKind::Hat => biquad_highpass_mono(mono, sample_rate, 6000.0),
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i + hop <= filtered.len() {
        let mut e = 0.0f64;
        for v in &filtered[i..i + hop] {
            let x = f64::from(*v);
            e += x * x;
        }
        out.push(e.sqrt());
        i += hop;
    }
    out
}

fn biquad_lowpass_mono(mono: &[f32], sample_rate: u32, cutoff_hz: f32) -> Vec<f32> {
    biquad_mono(mono, sample_rate, cutoff_hz, false)
}

fn biquad_highpass_mono(mono: &[f32], sample_rate: u32, cutoff_hz: f32) -> Vec<f32> {
    biquad_mono(mono, sample_rate, cutoff_hz, true)
}

fn biquad_mono(mono: &[f32], sample_rate: u32, cutoff_hz: f32, highpass: bool) -> Vec<f32> {
    let sr = f64::from(sample_rate).max(1.0);
    let fc = f64::from(cutoff_hz).clamp(1.0, sr * 0.49);
    let w0 = std::f64::consts::TAU * fc / sr;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let alpha = sin_w0 / (2.0 * q);
    let (b0, b1, b2) = if highpass {
        let b0 = (1.0 + cos_w0) * 0.5;
        (b0, -(1.0 + cos_w0), b0)
    } else {
        let b0 = (1.0 - cos_w0) * 0.5;
        (b0, 1.0 - cos_w0, b0)
    };
    let a0 = 1.0 + alpha;
    let b0 = b0 / a0;
    let b1 = b1 / a0;
    let b2 = b2 / a0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha) / a0;
    let mut z1 = 0.0f64;
    let mut z2 = 0.0f64;
    let mut out = Vec::with_capacity(mono.len());
    for &x in mono {
        let x = f64::from(x);
        let y = b0 * x + z1;
        z1 = b1 * x - a1 * y + z2;
        z2 = b2 * x - a2 * y;
        out.push(y as f32);
    }
    out
}

fn energy_xcorr_at_win(a: &[f64], b: &[f64], lag: i64, win: usize) -> f64 {
    if win < 4 {
        return 0.0;
    }
    let (sa, sb) = if lag >= 0 {
        let l = lag as usize;
        if l + win > a.len() || win > b.len() {
            return 0.0;
        }
        (&a[l..l + win], &b[..win])
    } else {
        let l = (-lag) as usize;
        if l + win > b.len() || win > a.len() {
            return 0.0;
        }
        (&a[..win], &b[l..l + win])
    };
    let mut corr = 0.0;
    let mut ea = 0.0;
    let mut eb = 0.0;
    for i in 0..win {
        corr += sa[i] * sb[i];
        ea += sa[i] * sa[i];
        eb += sb[i] * sb[i];
    }
    let denom = (ea * eb).sqrt().max(1e-12);
    corr / denom
}

#[derive(Clone)]
enum FailedAttempt {
    BeforeReady,
    /// Every preview PCM sent for this occurrence: the first preview and, when sent, its bridge.
    AfterPreview(Vec<Weak<Pcm>>),
}

impl FailedAttempt {
    fn permit(&self) -> FailedPermit {
        match self {
            Self::BeforeReady => FailedPermit::Untransferred,
            Self::AfterPreview(_) => FailedPermit::TransferredToPreview,
        }
    }
}

enum LoaderMsg {
    Ready(PreparedTrack, Option<FirstLiveProvenance>),
    Upgrade(PreparedTrack, Option<FirstLiveProvenance>),
    // A path/index can repeat after a revoke or a playlist wrap.
    Extend {
        previous: Weak<Pcm>,
        track: PreparedTrack,
        first: bool,
    },
    Failed {
        index: usize,
        path: PathBuf,
        message: String,
        attempt: FailedAttempt,
    },
    Exhausted,
}

struct Deck {
    track: PreparedTrack,
    playhead: u64,
    highpass_enabled: bool,
    filter: StereoHighPass,
    upgrade_fade: Option<UpgradeFade>,
}

struct UpgradeFade {
    track: PreparedTrack,
    playhead: u64,
    frames_into: u64,
    frames: u64,
}

struct ActiveTransition {
    frames_into: u64,
    fade_in_end: u64,
    handoff_start: u64,
    fade_out_start: u64,
    fade_out_end: u64,
    simple: bool,
}

use crate::manual_navigation::{
    reply_is_current, tick_decision, DeadlineFact, PlanFact, TickDecision,
};
use crate::transition_geometry::admit_frames;

#[derive(Clone)]
enum PendingNav {
    Planned(ManualPlan),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManualKey {
    action: NavAction,
    active_path: PathBuf,
    active_index: usize,
    active_ptr: usize,
    active_frames: u64,
    active_first: u64,
    active_preview: bool,
    target_path: PathBuf,
    target_index: usize,
    target_ptr: usize,
    target_frames: u64,
    target_first: u64,
    target_intro: u32,
    target_preview: bool,
}

#[derive(Debug, Clone)]
struct ManualPlan {
    generation: u64,
    key: ManualKey,
    start: u64,
    entry: u64,
    prev_nudge: u64,
    fade_in_end: u64,
    fade_out_start: u64,
    fade_out_end: u64,
    target_horizon: u64,
    simple: bool,
    reason: &'static str,
}

/// Value-only local-sync decision for host diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ManualPlanDiagnostic {
    pub generation: u64,
    /// Previous deck's scheduled frame, before any fractional phase nudge.
    pub start: u64,
    pub entry: u64,
    pub prev_nudge: u64,
    /// Target main marker relative to its actual corrected entry.
    pub next_main: u64,
    pub fade_in_end: u64,
    pub fade_out_start: u64,
    pub fade_out_end: u64,
    pub simple: bool,
    pub reason: &'static str,
}

/// Lifecycle observation for a navigation action that the engine accepted.
///
/// `render_frame` is the cumulative number of output PCM frames emitted before
/// the observed boundary. It includes loader and preview silence returned by
/// [`Engine::render`]. `generation` identifies one accepted navigation action;
/// a refused or coalesced action has no accepted trace record. A later accepted
/// action can supersede an earlier one, leaving the earlier trace incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NavigationTrace {
    Accepted {
        generation: u64,
        action: NavAction,
        render_frame: u64,
        active_playhead: u64,
        current_index: usize,
        source_generation: u64,
        active_preview: bool,
        active_head_only: bool,
        target_index: usize,
        target_source_generation: u64,
        target_preview: bool,
        target_head_only: bool,
    },
    /// A validated manual plan reached the deck-application boundary.
    PlanApplied {
        generation: u64,
        render_frame: u64,
        target_index: usize,
        target_source_generation: u64,
        plan: ManualPlanDiagnostic,
    },
    /// The first PCM frame of the plan's transition is about to be emitted.
    TransitionStarted {
        generation: u64,
        action: NavAction,
        render_frame: u64,
        previous_playhead: u64,
        current_index: usize,
        source_generation: u64,
        target_index: usize,
        target_source_generation: u64,
    },
    /// The final fade-out frame has been emitted.
    FadeCompleted {
        generation: u64,
        action: NavAction,
        render_frame: u64,
        active_playhead: u64,
        current_index: usize,
        source_generation: u64,
        target_index: usize,
        target_source_generation: u64,
    },
    /// An accepted intro jump installed its target without a transition fade.
    JumpApplied {
        generation: u64,
        action: NavAction,
        render_frame: u64,
        current_index: usize,
        source_generation: u64,
        target_index: usize,
        target_source_generation: u64,
    },
}

#[derive(Clone, Copy)]
struct ActiveNavigationTrace {
    generation: u64,
    action: NavAction,
    target_index: usize,
    target_source_generation: u64,
}

#[derive(Clone, Copy)]
struct PendingNavigationTrace {
    active: ActiveNavigationTrace,
    plan: ManualPlanDiagnostic,
}

struct ManualRequest {
    generation: u64,
    key: ManualKey,
    playhead: u64,
    deadline: u64,
    active: Arc<Pcm>,
    target: Arc<Pcm>,
    bar_frames: f64,
    sample_rate: u32,
    target_bpm: f64,
    fade_bars: u32,
}

#[derive(Clone, Copy)]
struct ManualDemand {
    generation: u64,
    action: NavAction,
}

fn manual_key(action: NavAction, active: &PreparedTrack, target: &PreparedTrack) -> ManualKey {
    ManualKey {
        action,
        active_path: active.path.clone(),
        active_index: active.playlist_index,
        active_ptr: Arc::as_ptr(&active.samples) as usize,
        active_frames: active.frames,
        active_first: active.first_downbeat_out,
        active_preview: active.preview,
        target_path: target.path.clone(),
        target_index: target.playlist_index,
        target_ptr: Arc::as_ptr(&target.samples) as usize,
        target_frames: target.frames,
        target_first: target.first_downbeat_out,
        target_intro: target.intro_bars,
        target_preview: target.preview,
    }
}

fn build_manual_plan(request: ManualRequest) -> ManualPlan {
    let simple_at = |reason, entry: u64| {
        let entry = entry.min(request.key.target_frames.saturating_sub(1));
        let available = request
            .key
            .active_frames
            .saturating_sub(request.playhead)
            .min(request.key.target_frames.saturating_sub(entry));
        let fade = bar_to_frames(request.fade_bars.max(1), request.bar_frames).min(available);
        ManualPlan {
            generation: request.generation,
            key: request.key.clone(),
            start: request.playhead,
            entry,
            prev_nudge: 0,
            fade_in_end: fade,
            fade_out_start: 0,
            fade_out_end: fade,
            target_horizon: fade,
            simple: true,
            reason,
        }
    };
    let simple = |reason| simple_at(reason, request.key.target_first);
    let beat = request.bar_frames / BEATS_PER_BAR as f64;
    if request.key.active_preview
        || request.key.target_preview
        || !(beat.is_finite() && beat > 0.0)
        || request.key.active_first >= request.key.active_frames
        || request.key.target_first >= request.key.target_frames
    {
        return simple("unprepared material");
    }
    let target_main = request
        .key
        .target_first
        .saturating_add(bar_to_frames(request.key.target_intro, request.bar_frames));
    if target_main >= request.key.target_frames {
        return simple("main outside material");
    }
    let anchors = manual_anchor_supported(&request.active, request.key.active_first, beat)
        && manual_anchor_supported(&request.target, request.key.target_first, beat);
    if !anchors {
        return simple("structural marker uncertain");
    }

    let aligned_configuration =
        request.fade_bars.is_multiple_of(4) && request.key.target_intro.is_multiple_of(4);
    let next_marker_boundary = |grid_bars: f64| {
        let relative = request.playhead.saturating_sub(request.key.active_first) as f64;
        let mut bars = (relative / request.bar_frames / grid_bars).floor() * grid_bars;
        let mut start = request
            .key
            .active_first
            .saturating_add((bars * request.bar_frames).round() as u64);
        if start < request.playhead {
            bars += grid_bars;
            start = request
                .key
                .active_first
                .saturating_add((bars * request.bar_frames).round() as u64);
        }
        start
    };
    let (mut start, deadline_limited) = if aligned_configuration {
        let four_bar_start = next_marker_boundary(4.0);
        if four_bar_start <= request.deadline {
            (four_bar_start, false)
        } else {
            let one_bar_start = next_marker_boundary(1.0);
            if one_bar_start <= request.deadline {
                (one_bar_start, true)
            } else {
                return simple("deadline boundary unavailable");
            }
        }
    } else {
        let one_bar_start = next_marker_boundary(1.0);
        if one_bar_start <= request.deadline {
            (one_bar_start, false)
        } else {
            return simple("deadline boundary unavailable");
        }
    };
    let mut searching_later = false;
    let next_candidate = |start: u64, searching_later: bool| {
        let next = if searching_later {
            start.saturating_add(bar_to_frames(1, request.bar_frames))
        } else {
            request.playhead
        };
        (next <= request.deadline).then_some(next)
    };
    'candidate_search: loop {
        let remaining = (request.key.active_frames.saturating_sub(start) as f64
            / request.bar_frames)
            .floor()
            .min(u32::MAX as f64) as u32;
        let mut schedule = plan_transition(request.fade_bars, request.key.target_intro, remaining);
        let mut shortened_for_drift = false;
        let mut shortened_for_target = false;
        let beat_only = searching_later;
        loop {
            if schedule.fadeout_end == 0 || schedule.f_eff > schedule.fadeout_end {
                return simple("insufficient fade material");
            }
            let nominal = request
                .key
                .target_first
                .saturating_add(bar_to_frames(schedule.skip, request.bar_frames));
            let overlap = bar_to_frames(schedule.fadeout_end, request.bar_frames);
            if start.saturating_add(overlap) > request.key.active_frames
                || target_main >= request.key.target_frames
            {
                return simple("insufficient remaining material");
            }

            let active_continuous = !beat_only
                && local_grid_continuous(
                    &request.active,
                    request.key.active_first,
                    start.saturating_add(overlap),
                    request.sample_rate,
                    request.target_bpm,
                );
            if !active_continuous && !beat_only {
                if let Some(next) = next_candidate(start, searching_later) {
                    searching_later = true;
                    start = next;
                    continue 'candidate_search;
                }
                return simple("structural continuity unknown");
            }
            let (entry, score, nudge) = align_next_entry_scored(
                &request.active,
                start,
                &request.target,
                nominal,
                request.sample_rate,
                beat,
            );
            if !score.is_finite()
                || score <= 0.0
                || entry.abs_diff(nominal) as f64 >= beat / 2.0
                || nudge as f64 >= beat / 2.0
            {
                if let Some(next) = next_candidate(start, searching_later) {
                    searching_later = true;
                    start = next;
                    continue 'candidate_search;
                }
                return simple("phase evidence uncertain");
            }

            let prev_start = start.saturating_add(nudge);
            let prev_end = prev_start.saturating_add(overlap);
            let target_end = entry.saturating_add(overlap);
            if prev_end > request.key.active_frames
                || target_end > request.key.target_frames
                || entry >= target_main
            {
                return simple("corrected entry exceeds material");
            }
            let Some((a_lo, a_hi)) = local_sync_span(
                &request.active,
                prev_start,
                prev_end,
                request.sample_rate,
                request.target_bpm,
            ) else {
                if let Some(next) = next_candidate(start, searching_later) {
                    searching_later = true;
                    start = next;
                    continue 'candidate_search;
                }
                return simple_at("previous overlap unsafe", nominal);
            };
            let Some((b_lo, b_hi)) = local_sync_span(
                &request.target,
                entry,
                target_end,
                request.sample_rate,
                request.target_bpm,
            ) else {
                if !shortened_for_target && schedule.f_eff > 1 {
                    schedule = plan_transition(
                        (schedule.f_eff / 2).max(1),
                        request.key.target_intro,
                        remaining,
                    );
                    shortened_for_target = true;
                    continue;
                }
                if let Some(next) = next_candidate(start, searching_later) {
                    searching_later = true;
                    start = next;
                    continue 'candidate_search;
                }
                return simple_at("target overlap unsafe", nominal);
            };
            let delta = (a_hi - b_lo).abs().max((b_hi - a_lo).abs());
            let drift = delta * overlap as f64 / request.sample_rate as f64 / 60.0;
            if drift > 0.125 {
                if !shortened_for_drift {
                    let max_frames = 0.125 * 60.0 / delta * request.sample_rate as f64;
                    let fade_bars = (max_frames / request.bar_frames / 2.0).floor() as u32;
                    if fade_bars > 0 && fade_bars < schedule.f_eff {
                        schedule = plan_transition(fade_bars, request.key.target_intro, remaining);
                        shortened_for_drift = true;
                        continue;
                    }
                }
                if let Some(next) = next_candidate(start, searching_later) {
                    searching_later = true;
                    start = next;
                    continue 'candidate_search;
                }
                return simple("tempo drift");
            }

            let target_structure_known = local_grid_continuous(
                &request.target,
                request.key.target_first,
                nominal.saturating_add(overlap),
                request.sample_rate,
                request.target_bpm,
            );
            let four_bar = aligned_configuration
                && schedule.skip.is_multiple_of(4)
                && schedule.f_eff.is_multiple_of(4)
                && schedule.fadeout_start.is_multiple_of(4)
                && schedule.fadeout_end.is_multiple_of(4)
                && schedule.m.is_multiple_of(4);
            let reason = if beat_only && !target_structure_known {
                "beat sync: both structural identities unknown"
            } else if beat_only {
                "beat sync: structural identity unknown"
            } else if !target_structure_known {
                "beat sync: target structural identity unknown"
            } else if deadline_limited {
                "bar sync: deadline limited"
            } else if four_bar {
                "four-bar sync"
            } else if shortened_for_drift {
                "bar sync: drift shortened"
            } else if schedule.f_eff != request.fade_bars {
                "bar sync: material shortened"
            } else {
                "bar sync: explicit fade or intro"
            };
            return ManualPlan {
                generation: request.generation,
                key: request.key,
                start,
                entry,
                prev_nudge: nudge,
                fade_in_end: bar_to_frames(schedule.f_eff, request.bar_frames),
                fade_out_start: bar_to_frames(schedule.fadeout_start, request.bar_frames),
                fade_out_end: overlap,
                simple: false,
                reason,
                target_horizon: target_main.saturating_sub(entry).saturating_add(1),
            };
        }
    }
}

fn manual_anchor_supported(samples: &(impl Interleaved + ?Sized), anchor: u64, beat: f64) -> bool {
    let frames = (samples.sample_count() / 2) as u64;
    if anchor >= frames || !beat.is_finite() || beat <= 0.0 {
        return false;
    }
    if (anchor as f64) < beat / 2.0 {
        return true;
    }
    let before = anchor.saturating_sub((beat * 4.0).round() as u64);
    let after = anchor
        .saturating_add((beat * 4.0).round() as u64)
        .min(frames);
    let energy = |a: u64, b: u64| {
        let slice = samples.window(a as usize * 2..b as usize * 2);
        slice.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / slice.len().max(1) as f64
    };
    let post = energy(anchor, after);
    post > 1e-12 && energy(before, anchor) < post / 2.0
}

fn retire_deck(deck: Deck) {
    thread::spawn(move || drop(deck));
}

fn retire_prepared(track: PreparedTrack) {
    thread::spawn(move || drop(track));
}

fn deck_track_retiring_upgrade(mut deck: Deck) -> PreparedTrack {
    retire_upgrade_fade(deck.upgrade_fade.take());
    deck.track
}

fn retire_upgrade_fade(fade: Option<UpgradeFade>) {
    if let Some(fade) = fade {
        retire_prepared(fade.track);
    }
}

/// ラベリング中、アクティブデッキの先にいくつ head を用意しておくか。
///
/// Labeling's `⏭ 次の曲` can fire many times faster than a normal transition
/// wait, so a single `next_track` slot is not enough runway — the loader
/// cannot prepare a fresh head between two rapid taps. Kept as a small queue
/// (`Engine::head_queue`) behind `next_track` so a burst of taps always has a
/// ready track to cut to.
///
/// 10連打に2本の余裕。1本あたり 20 秒 head ≈ 7.7 MB（48 kHz ステレオ f32）。
pub const HEAD_ONLY_PREFETCH: usize = 12;

const NAV_QUEUE_CAP: usize = 8 + HEAD_ONLY_PREFETCH;

fn prefetch_depth_for(options: &EngineOptions) -> usize {
    if options.head_only_secs.is_some() {
        HEAD_ONLY_PREFETCH
    } else {
        0
    }
}

/// Why a future-source transaction cannot start without disturbing playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FutureUpdateBusy {
    UpdateInProgress,
    Transition,
    Navigation,
    PreviewUpgrade,
    NoRunway,
    Stopped,
}

/// A fence owned by one engine. Resolve it with commit or abort after host I/O.
/// The occurrence index is authoritative even if TrackStarted is still queued.
#[derive(Debug)]
pub struct FutureUpdate {
    identity: Arc<()>,
    generation: u64,
    current_index: Option<usize>,
}
impl FutureUpdate {
    pub fn current_index(&self) -> Option<usize> {
        self.current_index
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Construct outside the render lock. The parked thread does not call the
/// source until commit, and dropping an unused replacement cancels it.
/// Replacement sources must use occurrence indexes unique across this engine's
/// lifetime. Hosts must reconcile pending old events by index; paths can repeat.
pub struct PreparedSourceReplacement {
    activate: SyncSender<(EngineOptions, bool)>,
    shutdown: Arc<AtomicBool>,
    rx: Receiver<LoaderMsg>,
    permit_tx: SyncSender<()>,
    join: JoinHandle<()>,
}
impl PreparedSourceReplacement {
    pub fn new(source: Box<dyn TrackSource>) -> Result<Self> {
        let (activate, start) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::sync_channel(1);
        let (permit_tx, permit_rx) = mpsc::sync_channel(3 + HEAD_ONLY_PREFETCH);
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let join = thread::Builder::new()
            .name("funkot-replacement".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                if let Ok((options, forward)) = start.recv() {
                    if forward {
                        stream_remaining(&options, source, &tx, &permit_rx, &flag);
                        send_msg(&tx, LoaderMsg::Exhausted, &flag);
                    } else {
                        loader_main_mode(options, source, tx, permit_rx, flag, false);
                    }
                }
            })
            .map_err(|e| Error::Engine(format!("spawn replacement loader: {e}")))?;
        Ok(Self {
            activate,
            shutdown,
            rx,
            permit_tx,
            join,
        })
    }
}

/// Old future buffers and channels. Drop this value OUTSIDE the render lock.
/// The old worker is cancelled and detached, never joined while decoding.
#[must_use = "drop retired future outside the render lock"]
pub struct RetiredFuture {
    _rx: Receiver<LoaderMsg>,
    _next: Option<PreparedTrack>,
    _heads: VecDeque<PreparedTrack>,
    _join: Option<JoinHandle<()>>,
}

/// Pull-based auto-DJ engine.
pub struct Engine {
    options: EngineOptions,
    future_fence: Option<Arc<()>>,
    source_generation: u64,
    replacement_current_slot_reserved: bool,
    bar_frames: f64,
    shutdown: Arc<AtomicBool>,
    loader_rx: Receiver<LoaderMsg>,
    permit_tx: Option<SyncSender<()>>,
    loader_join: Option<JoinHandle<()>>,
    next_track: Option<PreparedTrack>,
    head_queue: VecDeque<PreparedTrack>,
    last_track: Option<PreparedTrack>,
    retain_history: bool,
    active: Option<Deck>,
    prev: Option<Deck>,
    transition: Option<ActiveTransition>,
    awaiting_next_at_outro: bool,
    outro_anchor: u64,
    pending_events: Vec<EngineEvent>,
    finished: bool,
    finished_emitted: bool,
    resume_fade: Option<(u64, u64)>,
    stopped: bool,
    third_permit_armed: bool,
    loader_exhausted: bool,
    block_on_preview_upgrade: bool,
    failed_preview: Vec<Weak<Pcm>>,
    render_diagnostics: RenderDiagnostics,
    first_live_ready_frame: Option<u64>,
    first_live_full_adopted: bool,
    first_live_evidence: Option<FirstLiveReplayEvidence>,
    first_live_recipe: Option<Arc<FirstLiveReplayRecipe>>,
    pending_first_live_provenance: Option<FirstLiveProvenance>,
    scheduled_first_live_upgrade: Option<(
        u64,
        FirstLiveReplayUpgradeAdoption,
        PreparedTrack,
        FirstLiveProvenance,
    )>,
    replay_initial_track: Option<PreparedTrack>,
    replay_ready_at: Option<u64>,
    replay_upgrade_pending: bool,
    queued_first_live_upgrade_frame: Option<u64>,
    phase_align_ready: Option<(u64, u64, u64)>,
    phase_align_rx: Option<Receiver<(u64, u64, u64)>>,
    nav_tx: SyncSender<NavAction>,
    nav_rx: Receiver<NavAction>,
    deferred_nav: VecDeque<NavAction>,
    pending_nav: Option<PendingNav>,
    nav_gen: u64,
    render_frame: u64,
    navigation_trace_tx: Option<SyncSender<NavigationTrace>>,
    navigation_trace_dropped: AtomicUsize,
    active_navigation_trace: Option<ActiveNavigationTrace>,
    manual_tx: SyncSender<ManualRequest>,
    manual_rx: Receiver<ManualPlan>,
    manual_pending: Option<ManualDemand>,
    manual_in_flight: bool,
    manual_deadline: Option<u64>,
    manual_action: Option<NavAction>,
    last_manual_plan: Option<ManualPlan>,
}

impl Engine {
    pub fn new(options: EngineOptions, playlist: Vec<PathBuf>) -> Result<Self> {
        let source: Box<dyn TrackSource> = Box::new(PlaylistSource::new(
            playlist,
            options.random,
            options.loop_playlist,
        ));
        Self::new_with_source(options, source)
    }

    /// Same as [`Self::new`], but the loader asks `source` for each track to
    /// prepare instead of owning a fixed `Vec<PathBuf>`. Lets a host manage an
    /// editable queue (append/reorder/remove) without restarting the engine.
    pub fn new_with_source(options: EngineOptions, source: Box<dyn TrackSource>) -> Result<Self> {
        Self::with_source_history(options, source, true)
    }

    /// Prepare the next track during fades, but discard outgoing PCM afterwards.
    /// Previous-track navigation is unavailable on this engine.
    pub fn new_forward_only(options: EngineOptions, source: Box<dyn TrackSource>) -> Result<Self> {
        Self::with_source_history(options, source, false)
    }

    fn with_source_history(
        options: EngineOptions,
        source: Box<dyn TrackSource>,
        retain_history: bool,
    ) -> Result<Self> {
        if options.output_sample_rate == 0 {
            return Err(Error::Engine("output_sample_rate must be > 0".into()));
        }
        if !(options.rate.is_finite() && options.rate > 0.0) {
            return Err(Error::Engine(format!("invalid rate: {}", options.rate)));
        }

        let bar_frames = options.bar_frames();
        if !(bar_frames.is_finite() && bar_frames >= 1.0) {
            return Err(Error::Engine(
                "a bar must span at least one finite output frame".into(),
            ));
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        let (msg_tx, msg_rx) = mpsc::sync_channel::<LoaderMsg>(1);
        let prefetch = prefetch_depth_for(&options);
        let (permit_tx, permit_rx) = mpsc::sync_channel::<()>(3 + prefetch);
        for _ in 0..(2 + prefetch) {
            let _ = permit_tx.try_send(());
        }
        let (nav_tx, nav_rx) = mpsc::sync_channel::<NavAction>(NAV_QUEUE_CAP);

        let opts = options.clone();
        let shutdown_flag = Arc::clone(&shutdown);
        // Rust's default spawned-thread stack (2 MiB) overflowed on long m4a decode/stretch prepares.
        let join = thread::Builder::new()
            .name("funkot-loader".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                if stream_forward(&opts, retain_history) {
                    forward_loader(opts, source, msg_tx, permit_rx, shutdown_flag);
                } else {
                    loader_main(opts, source, msg_tx, permit_rx, shutdown_flag);
                }
            })
            .map_err(|e| Error::Engine(format!("spawn loader: {e}")))?;

        let (manual_tx, manual_work_rx) = mpsc::sync_channel(1);
        let (manual_result_tx, manual_rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("funkot-local-sync".into())
            .spawn(move || {
                while let Ok(request) = manual_work_rx.recv() {
                    if manual_result_tx.send(build_manual_plan(request)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| Error::Engine(format!("spawn local sync worker: {e}")))?;
        Ok(Self {
            options,
            future_fence: None,
            source_generation: 0,
            replacement_current_slot_reserved: false,
            bar_frames,
            shutdown,
            loader_rx: msg_rx,
            permit_tx: Some(permit_tx),
            loader_join: Some(join),
            next_track: None,
            head_queue: VecDeque::new(),
            last_track: None,
            retain_history,
            active: None,
            prev: None,
            transition: None,
            awaiting_next_at_outro: false,
            outro_anchor: 0,
            pending_events: Vec::new(),
            finished: false,
            finished_emitted: false,
            resume_fade: None,
            stopped: false,
            third_permit_armed: false,
            loader_exhausted: false,
            block_on_preview_upgrade: true,
            failed_preview: Vec::new(),
            render_diagnostics: RenderDiagnostics::default(),
            first_live_ready_frame: None,
            first_live_full_adopted: false,
            first_live_evidence: None,
            first_live_recipe: None,
            pending_first_live_provenance: None,
            scheduled_first_live_upgrade: None,
            replay_initial_track: None,
            replay_ready_at: None,
            replay_upgrade_pending: false,
            queued_first_live_upgrade_frame: None,
            phase_align_ready: None,
            phase_align_rx: None,
            nav_tx,
            nav_rx,
            deferred_nav: VecDeque::new(),
            pending_nav: None,
            nav_gen: 0,
            render_frame: 0,
            navigation_trace_tx: None,
            navigation_trace_dropped: AtomicUsize::new(0),
            active_navigation_trace: None,
            manual_tx,
            manual_rx,
            manual_pending: None,
            manual_in_flight: false,
            manual_deadline: None,
            manual_action: None,
            last_manual_plan: None,
        })
    }

    /// Offline engine fed by already-prepared tracks (no background decode/stretch).
    ///
    /// Used by CI/`--jobs` renders after [`prepare_tracks_parallel`]. Mix math is
    /// identical to [`Self::new`]; only preparation scheduling differs.
    ///
    /// The first two tracks are installed synchronously. A `sync_channel(1)` loader
    /// alone is unsafe for CPU-speed pullers: `send_msg` sleeps 50ms when the
    /// channel is full, and release-mode render can burn past outro before the
    /// next `Ready` is delivered.
    pub fn from_prepared(options: EngineOptions, tracks: Vec<PreparedTrack>) -> Result<Self> {
        if options.output_sample_rate == 0 {
            return Err(Error::Engine("output_sample_rate must be > 0".into()));
        }
        if !(options.rate.is_finite() && options.rate > 0.0) {
            return Err(Error::Engine(format!("invalid rate: {}", options.rate)));
        }
        for track in &tracks {
            if track.samples.is_empty()
                || !track.samples.len().is_multiple_of(2)
                || track.frames != (track.samples.len() / 2) as u64
            {
                return Err(Error::Engine(format!(
                    "prepared track '{}' has invalid PCM frame count",
                    track.path.display()
                )));
            }
        }

        let bar_frames = options.bar_frames();
        if !(bar_frames.is_finite() && bar_frames >= 1.0) {
            return Err(Error::Engine(
                "a bar must span at least one finite output frame".into(),
            ));
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        let (msg_tx, msg_rx) = mpsc::sync_channel::<LoaderMsg>(1);
        let prefetch = prefetch_depth_for(&options);
        let (permit_tx, permit_rx) = mpsc::sync_channel::<()>(3 + prefetch);
        let (nav_tx, nav_rx) = mpsc::sync_channel::<NavAction>(NAV_QUEUE_CAP);

        let mut tracks = tracks;
        let first = (!tracks.is_empty()).then(|| tracks.remove(0));
        let second = (!tracks.is_empty()).then(|| tracks.remove(0));
        let rest = tracks;
        let rest_empty = rest.is_empty();

        let initial_permits = (2 + prefetch)
            .saturating_sub(usize::from(first.is_some()))
            .saturating_sub(usize::from(second.is_some()));
        for _ in 0..initial_permits {
            let _ = permit_tx.try_send(());
        }

        let shutdown_flag = Arc::clone(&shutdown);
        let join = thread::Builder::new()
            .name("funkot-prepared".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || prepared_loader_main(rest, msg_tx, permit_rx, shutdown_flag))
            .map_err(|e| Error::Engine(format!("spawn prepared loader: {e}")))?;

        let (manual_tx, manual_work_rx) = mpsc::sync_channel(1);
        let (manual_result_tx, manual_rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("funkot-local-sync".into())
            .spawn(move || {
                while let Ok(request) = manual_work_rx.recv() {
                    if manual_result_tx.send(build_manual_plan(request)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| Error::Engine(format!("spawn local sync worker: {e}")))?;
        let mut engine = Self {
            options,
            future_fence: None,
            source_generation: 0,
            replacement_current_slot_reserved: false,
            bar_frames,
            shutdown,
            loader_rx: msg_rx,
            permit_tx: Some(permit_tx),
            loader_join: Some(join),
            next_track: second,
            head_queue: VecDeque::new(),
            last_track: None,
            retain_history: true,
            active: None,
            prev: None,
            transition: None,
            awaiting_next_at_outro: false,
            outro_anchor: 0,
            pending_events: Vec::new(),
            finished: false,
            finished_emitted: false,
            resume_fade: None,
            stopped: false,
            third_permit_armed: false,
            loader_exhausted: rest_empty,
            block_on_preview_upgrade: true,
            failed_preview: Vec::new(),
            render_diagnostics: RenderDiagnostics::default(),
            first_live_ready_frame: None,
            first_live_full_adopted: false,
            first_live_evidence: None,
            first_live_recipe: None,
            pending_first_live_provenance: None,
            scheduled_first_live_upgrade: None,
            replay_initial_track: None,
            replay_ready_at: None,
            replay_upgrade_pending: false,
            queued_first_live_upgrade_frame: None,
            phase_align_ready: None,
            phase_align_rx: None,
            nav_tx,
            nav_rx,
            deferred_nav: VecDeque::new(),
            pending_nav: None,
            nav_gen: 0,
            render_frame: 0,
            navigation_trace_tx: None,
            navigation_trace_dropped: AtomicUsize::new(0),
            active_navigation_trace: None,
            manual_tx,
            manual_rx,
            manual_pending: None,
            manual_in_flight: false,
            manual_deadline: None,
            manual_action: None,
            last_manual_plan: None,
        };
        if let Some(track) = first {
            engine.start_first(track);
        } else {
            engine.loader_exhausted = true;
        }
        engine.kick_phase_align_if_needed();
        Ok(engine)
    }

    /// Offline replay that preserves the production first-live staging boundary.
    /// A staged track without an upgrade waits nonblockingly for a full buffer;
    /// its caller bounds rendering and stops the engine when no upgrade arrives.
    pub fn from_prepared_first_live(
        options: EngineOptions,
        first: PreparedFirstLive,
        later: Vec<PreparedTrack>,
        schedule: FirstLiveReplaySchedule,
    ) -> Result<Self> {
        match (
            &first.full,
            schedule.upgrade_at_render_frame,
            schedule.upgrade_adoption,
        ) {
            (None, Some(_), _) | (None, None, Some(_)) => {
                return Err(Error::Engine(
                    "single first-live preparation cannot schedule an upgrade".into(),
                ))
            }
            (Some(_), Some(frame), Some(FirstLiveReplayUpgradeAdoption::Active))
                if frame < schedule.ready_at_render_frame =>
            {
                return Err(Error::Engine(
                    "active first-live upgrade precedes source readiness".into(),
                ));
            }
            (Some(_), Some(frame), Some(FirstLiveReplayUpgradeAdoption::Queued))
                if frame != schedule.ready_at_render_frame =>
            {
                return Err(Error::Engine(
                    "queued first-live upgrade must coincide with source readiness".into(),
                ));
            }
            (Some(_), Some(_), None) | (Some(_), None, Some(_)) => {
                return Err(Error::Engine(
                    "first-live upgrade frame and adoption mode must both be present".into(),
                ));
            }
            _ => {}
        }
        let mut tracks = Vec::with_capacity(later.len() + 1);
        tracks.push(first.initial);
        tracks.extend(later);
        let mut engine = Self::from_prepared(options, tracks)?;
        let initial = engine.active.take().expect("first prepared track").track;
        engine.pending_events.clear();
        engine.clear_phase_align();
        engine.replay_initial_track = Some(initial);
        engine.first_live_ready_frame = None;
        engine.first_live_full_adopted = false;
        engine.replay_ready_at = Some(schedule.ready_at_render_frame);
        if let Some(full) = first.full {
            engine.replay_upgrade_pending = true;
            if let (Some(frame), Some(adoption)) =
                (schedule.upgrade_at_render_frame, schedule.upgrade_adoption)
            {
                engine.scheduled_first_live_upgrade = Some((
                    frame,
                    adoption,
                    full,
                    FirstLiveProvenance {
                        evidence: first.evidence,
                        recipe: first.recipe,
                    },
                ));
            }
        } else {
            engine.first_live_evidence = Some(first.evidence);
            engine.first_live_recipe = Some(first.recipe);
        }
        Ok(engine)
    }

    /// Currently committed occurrence, independent of event polling latency.
    pub fn current_index(&self) -> Option<usize> {
        self.active.as_ref().map(|d| d.track.playlist_index)
    }

    /// Authoritative end state, independent of queued Finished events.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Startup ends on full first-track adoption or a fully prepared successor after a skip.
    pub fn is_first_live_full_ready(&self) -> bool {
        self.first_live_full_adopted
    }

    /// Generation of the currently installed source (incremented at commit).
    pub fn source_generation(&self) -> u64 {
        self.source_generation
    }

    /// Freeze future adoption during host persistence. Refusal changes nothing.
    /// The current audio advances; if it ends before resolution it stays silent
    /// at its end rather than consuming the old future.
    pub fn begin_future_update(&mut self) -> std::result::Result<FutureUpdate, FutureUpdateBusy> {
        if self.future_fence.is_none() {
            self.defer_nav_commands();
        }
        let busy = if self.future_fence.is_some() {
            Some(FutureUpdateBusy::UpdateInProgress)
        } else if self.stopped {
            Some(FutureUpdateBusy::Stopped)
        } else if self.transition.is_some() {
            Some(FutureUpdateBusy::Transition)
        } else if self.pending_nav.is_some()
            || self.manual_action.is_some()
            || !self.deferred_nav.is_empty()
        {
            Some(FutureUpdateBusy::Navigation)
        } else if self
            .active
            .as_ref()
            .is_some_and(|d| d.track.preview && !d.track.head_only)
        {
            Some(FutureUpdateBusy::PreviewUpgrade)
        } else if self
            .active
            .as_ref()
            .is_some_and(|d| !d.track.head_only && d.playhead >= d.track.outro_start_out)
            && !(self.loader_exhausted && self.ready_ahead() == 0)
        {
            Some(FutureUpdateBusy::NoRunway)
        } else {
            None
        };
        if let Some(reason) = busy {
            return Err(reason);
        }
        let identity = Arc::new(());
        self.future_fence = Some(identity.clone());
        Ok(FutureUpdate {
            identity,
            generation: self.source_generation,
            current_index: self.current_index(),
        })
    }

    fn check_future_token(&self, token: &FutureUpdate) {
        assert!(
            self.future_fence
                .as_ref()
                .is_some_and(|id| Arc::ptr_eq(id, &token.identity)),
            "future update token belongs to another engine or resolved transaction"
        );
    }

    pub fn abort_future_update(&mut self, token: FutureUpdate) {
        self.check_future_token(&token);
        self.resume_future_adoption();
    }

    fn resume_future_adoption(&mut self) {
        self.future_fence = None;
        if let Some(active) = self.active.as_ref().filter(|d| {
            !d.track.head_only && !d.track.awaits_upgrade() && d.playhead >= d.track.outro_start_out
        }) {
            self.awaiting_next_at_outro = true;
            self.outro_anchor = active.track.outro_start_out;
        }
    }

    /// Infallible for this engine's live token. No filesystem work, thread
    /// creation, or decoder join occurs here. Old worker results and permits
    /// belong to disconnected channels and can never affect this generation.
    pub fn commit_future_update(
        &mut self,
        token: FutureUpdate,
        replacement: PreparedSourceReplacement,
    ) -> RetiredFuture {
        self.check_future_token(&token);
        self.deferred_nav.clear();
        while self.nav_rx.try_recv().is_ok() {}
        let PreparedSourceReplacement {
            activate,
            shutdown,
            rx,
            permit_tx,
            join,
        } = replacement;
        self.shutdown.store(true, Ordering::SeqCst);
        let retired = RetiredFuture {
            _rx: std::mem::replace(&mut self.loader_rx, rx),
            _next: self.next_track.take(),
            _heads: std::mem::take(&mut self.head_queue),
            _join: self.loader_join.replace(join),
        };
        self.shutdown = shutdown;
        self.permit_tx = Some(permit_tx);
        self.loader_exhausted = false;
        self.source_generation = self.source_generation.wrapping_add(1);
        self.resume_future_adoption();
        self.clear_phase_align();
        self.cancel_pending_nav();
        self.third_permit_armed = self.last_track.is_some();
        self.replacement_current_slot_reserved = self.active.is_none();
        let occupied = 1 + usize::from(self.last_track.is_some());
        for _ in 0..(2 + self.prefetch_depth() + usize::from(self.third_permit_armed))
            .saturating_sub(occupied)
        {
            self.release_permit();
        }
        let _ = activate.try_send((
            self.options.clone(),
            stream_forward(&self.options, self.retain_history),
        ));
        retired
    }

    /// Restart a naturally finished finite source after a committed update.
    /// Source replacement itself never restarts finished playback. stop() is terminal.
    pub fn resume(&mut self) -> bool {
        if self.stopped || self.future_fence.is_some() {
            return false;
        }
        if self.finished {
            self.resume_fade = Some((0, declick_frames(self.options.output_sample_rate)));
        }
        self.finished = false;
        self.finished_emitted = false;
        true
    }

    /// Realtime hosts (cpal / FFI audio callbacks): never sleep inside [`Self::render`].
    ///
    /// When the first-track head preview ends before Upgrade, emit silence until
    /// the full buffer arrives instead of spin-waiting. Offline/`--render` and
    /// CPU-speed tests leave the default (blocking) so WAV/output has no gap.
    pub fn set_realtime(&mut self, realtime: bool) {
        self.block_on_preview_upgrade = !realtime;
    }

    /// Cumulative per-engine observations; reading it does not change PCM timing.
    pub fn render_diagnostics(&self) -> RenderDiagnostics {
        self.render_diagnostics
    }

    /// Returns only after the loader has supplied both the recipe and evidence.
    pub fn first_live_replay_observation(&self) -> Option<FirstLiveReplayObservation> {
        Some(FirstLiveReplayObservation {
            ready_at_render_frame: self.first_live_ready_frame?,
            evidence: self.first_live_evidence?,
            recipe: self.first_live_recipe.clone()?,
            queued_upgrade_at_render_frame: self.queued_first_live_upgrade_frame,
        })
    }

    /// Cumulative output PCM frames returned by [`Self::render`].
    ///
    /// The count advances for silence returned while waiting for preparation or
    /// a realtime preview upgrade. It does not advance after `render` returns
    /// zero.
    pub fn render_frame(&self) -> u64 {
        self.render_frame
    }

    /// Enable a bounded, value-only navigation trace and return its receiver.
    ///
    /// The render thread uses `try_send`; a full or disconnected receiver never
    /// blocks rendering. Query [`Self::navigation_trace_dropped`] to distinguish
    /// an incomplete trace from an action that was never accepted.
    pub fn enable_navigation_trace(&mut self, capacity: usize) -> Receiver<NavigationTrace> {
        let (tx, rx) = mpsc::sync_channel(capacity);
        self.navigation_trace_tx = Some(tx);
        rx
    }

    /// Cumulative number of trace records not delivered by this engine.
    pub fn navigation_trace_dropped(&self) -> usize {
        self.navigation_trace_dropped.load(Ordering::Relaxed)
    }

    /// Fill `out` (interleaved stereo at `options.output_sample_rate`).
    /// Returns frames written; 0 means playback finished.
    /// Outputs silence while the first track is being prepared. If a head
    /// preview runs out before Upgrade, waits for the full buffer when
    /// [`Self::set_realtime`] is off (see module docs); realtime hosts get
    /// silence until Upgrade instead of blocking the audio callback.
    pub fn render(&mut self, out: &mut [f32]) -> usize {
        if !out.len().is_multiple_of(2) {
            return 0;
        }
        let want_frames = out.len() / 2;
        if want_frames == 0 {
            return 0;
        }

        if self.stopped || self.finished {
            return 0;
        }

        if let Some(ready_at) = self.replay_ready_at {
            if self.render_frame < ready_at {
                let frames = (ready_at - self.render_frame).min(want_frames as u64) as usize;
                out[..frames * 2].fill(0.0);
                self.render_frame = self.render_frame.saturating_add(frames as u64);
                if frames == want_frames {
                    return frames;
                }
                return frames + self.render(&mut out[frames * 2..]);
            }
            self.replay_ready_at = None;
        }

        if self.replay_initial_track.is_some() {
            self.drain_loader();
            if let Some(track) = self.replay_initial_track.take() {
                self.start_first(track);
            }
        }

        self.drain_loader();

        if self.active.is_none() && self.prev.is_none() {
            if self.future_fence.is_some() {
                out.fill(0.0);
                self.render_frame = self.render_frame.saturating_add(want_frames as u64);
                return want_frames;
            }
            self.drain_loader();
            if let Some(track) = self.take_next() {
                self.start_first(track);
            } else if self.loader_exhausted {
                self.mark_finished();
                return 0;
            } else {
                if let Some((frame, _)) = self.resume_fade.as_mut() {
                    *frame = 0;
                }
                for s in out.iter_mut() {
                    *s = 0.0;
                }
                self.render_frame = self.render_frame.saturating_add(want_frames as u64);
                return want_frames;
            }
        }

        let mut frames_done = 0usize;
        while frames_done < want_frames {
            if self.stopped || self.finished {
                for s in out[frames_done * 2..].iter_mut() {
                    *s = 0.0;
                }
                break;
            }

            self.drain_loader();
            self.drain_nav_commands();
            self.poll_nav_tempo();
            self.poll_phase_align();
            self.kick_phase_align_if_needed();
            self.tick_head_only();
            self.await_preview_upgrade();
            self.tick_pending_nav();
            self.maybe_start_or_update_transition();

            if self.active.is_none() && self.prev.is_none() {
                if self.loader_exhausted && self.ready_ahead() == 0 {
                    self.mark_finished();
                }
                if let Some((frame, _)) = self.resume_fade.as_mut() {
                    *frame = 0;
                }
                let waiting =
                    first_live::waiting_output_frames(want_frames - frames_done, self.finished);
                for s in out[frames_done * 2..].iter_mut() {
                    *s = 0.0;
                }
                self.render_frame = self.render_frame.saturating_add(waiting as u64);
                frames_done += waiting;
                break;
            }

            if (!self.block_on_preview_upgrade || self.replay_upgrade_pending)
                && self.preview_exhausted_awaiting_upgrade()
            {
                self.render_diagnostics.preview_wait_frames = self
                    .render_diagnostics
                    .preview_wait_frames
                    .saturating_add(1);
            }
            let block = self.steady_active_block_frames(want_frames - frames_done);
            if block > 0 {
                let deck = self.active.as_mut().expect("steady active deck");
                let start = deck.playhead as usize * 2;
                let end = start + block * 2;
                let gain = deck.track.gain_linear;
                let dst = &mut out[frames_done * 2..frames_done * 2 + block * 2];
                debug_assert_eq!(end - start, dst.len());
                deck.track.samples.read_into(start, dst, gain);
                deck.playhead += block as u64;
                frames_done += block;
                self.render_frame = self.render_frame.saturating_add(block as u64);
                continue;
            }
            let (l, r) = self.render_one_frame();
            out[frames_done * 2] = l;
            out[frames_done * 2 + 1] = r;
            frames_done += 1;
            self.render_frame = self.render_frame.saturating_add(1);
        }

        frames_done
    }

    pub fn poll_events(&mut self) -> Vec<EngineEvent> {
        self.drain_loader();
        std::mem::take(&mut self.pending_events)
    }

    /// Frames elapsed in the current transition, if any (`0` on the first
    /// mixed transition frame). Used by tests to recover sample-accurate
    /// transition start from a multi-frame render chunk.
    pub fn transition_frames_into(&self) -> Option<u64> {
        self.transition.as_ref().map(|t| t.frames_into)
    }

    /// Most recently adopted local plan, without retaining audio ownership.
    pub fn last_manual_plan_diagnostic(&self) -> Option<ManualPlanDiagnostic> {
        self.last_manual_plan
            .as_ref()
            .map(|p| self.manual_plan_diagnostic(p))
    }

    /// Path of the track prepared to follow the active one, if any.
    ///
    /// `None` covers two distinct situations a host can't tell apart from this
    /// call alone: the loader hasn't finished preparing a replacement yet, or
    /// the prepared track has already been consumed by a transition. Use
    /// [`Self::frames_until_transition`] alongside this if the distinction
    /// matters (e.g. `Some(0)` with `next_track_path() == None` means "already
    /// mixing in").
    pub fn next_track_path(&self) -> Option<&Path> {
        self.next_track.as_ref().map(|t| t.path.as_path())
    }

    /// Frames remaining on the active deck before it reaches its own outro
    /// (i.e. before a transition to `next_track` may begin).
    ///
    /// `Some(0)` means "no more runway": a transition is already in progress,
    /// or the active deck is past its outro start and just waiting on a
    /// prepared next track. A plain `None` means "unknown" (no active deck at
    /// all) — hosts should not treat it the same as `Some(0)`.
    pub fn frames_until_transition(&self) -> Option<u64> {
        let active = self.active.as_ref()?;
        if self.transition.is_some() || self.awaiting_next_at_outro {
            return Some(0);
        }
        Some(active.track.outro_start_out.saturating_sub(active.playhead))
    }

    /// Discard the prepared `next_track` and hand its path back to the caller.
    ///
    /// Lets a host reorder its own queue (e.g. the user picked a different
    /// track to play next) without waiting for the current transition trigger.
    /// Releases the loader permit the discarded track was holding, so the
    /// loader should ask [`TrackSource::next`] for a replacement right away —
    /// callers must not sit on the returned path expecting the slot to stay
    /// empty. Also drops any in-flight phase-align result: that computation is
    /// keyed to the (active, next_track) pair, and applying it to whatever
    /// track fills the slot next would sync against the wrong track.
    ///
    /// Returns `None` when there is nothing to revoke — either the loader
    /// hasn't prepared a next track yet, or one was already taken into a
    /// transition. Either way there is nothing for the host to hand back to
    /// its queue.
    pub fn revoke_next(&mut self) -> Option<PathBuf> {
        if self.future_fence.is_some() {
            return None;
        }
        let track = self.take_next()?;
        let path = track.path.clone();
        self.cancel_pending_nav();
        self.clear_phase_align();
        retire_prepared(track);
        self.release_permit();
        Some(path)
    }

    /// Cloneable sender for live hosts (audio callback owns the engine).
    pub fn nav_sender(&self) -> SyncSender<NavAction> {
        self.nav_tx.clone()
    }

    /// Queue a skip/rewind action (replaces any not-yet-executed nav). Safe from
    /// the render thread; live hosts should prefer [`Self::nav_sender`].
    pub fn request_nav(&mut self, action: NavAction) {
        self.begin_nav(action);
    }

    pub fn stop(&mut self) {
        self.cancel_pending_nav();
        self.stopped = true;
        self.resume_fade = None;
        self.shutdown.store(true, Ordering::SeqCst);
        while let Ok(msg) = self.loader_rx.try_recv() {
            if let LoaderMsg::Failed {
                index,
                path,
                message,
                ..
            } = msg
            {
                self.pending_events.push(EngineEvent::TrackFailed {
                    index,
                    path,
                    message,
                });
            }
        }
        drop(self.permit_tx.take());
        drop(self.loader_join.take());
        self.finished = true;
    }

    fn release_permit(&self) {
        if let Some(tx) = &self.permit_tx {
            let _ = tx.try_send(());
        }
    }

    fn steady_active_block_frames(&self, remaining: usize) -> usize {
        const MAX_STEADY_BLOCK: usize = 256;
        if remaining == 0
            || self.stopped
            || self.finished
            || self.prev.is_some()
            || self.transition.is_some()
            || self.resume_fade.is_some()
            || self.pending_nav.is_some()
            || self.scheduled_first_live_upgrade.is_some()
            || self.replay_upgrade_pending
            || self.awaiting_next_at_outro
            || self.options.head_only_secs.is_some()
        {
            return 0;
        }
        let Some(deck) = self.active.as_ref() else {
            return 0;
        };
        let sample_frames = (deck.track.samples.len() / 2) as u64;
        if deck.highpass_enabled
            || deck.track.preview
            || deck.track.head_only
            || deck.upgrade_fade.is_some()
            || deck.playhead + 1 >= deck.track.frames
            || deck.playhead + 1 >= deck.track.outro_start_out
            || deck.playhead + 1 >= sample_frames
        {
            return 0;
        }
        let until_end = (deck.track.frames - deck.playhead - 1) as usize;
        let until_outro = (deck.track.outro_start_out - deck.playhead - 1) as usize;
        let until_samples = (sample_frames - deck.playhead - 1) as usize;
        remaining
            .min(until_end)
            .min(until_outro)
            .min(until_samples)
            .min(MAX_STEADY_BLOCK)
    }

    fn prefetch_depth(&self) -> usize {
        prefetch_depth_for(&self.options)
    }

    fn take_next(&mut self) -> Option<PreparedTrack> {
        let track = self.next_track.take()?;
        self.next_track = self.head_queue.pop_front();
        Some(track)
    }

    fn push_front_next(&mut self, track: PreparedTrack) {
        if let Some(displaced) = self.next_track.replace(track) {
            self.head_queue.push_front(displaced);
        }
    }

    /// 用意済みの本数（`next_track` を含む）。ホストとテストが先読みの深さを
    /// 観測する唯一の窓。
    pub fn ready_ahead(&self) -> usize {
        debug_assert!(
            self.next_track.is_some() || self.head_queue.is_empty(),
            "head_queue must never hold tracks while the next slot is empty"
        );
        usize::from(self.next_track.is_some()) + self.head_queue.len()
    }

    fn arm_third_permit_if_needed(&mut self) {
        if self.third_permit_armed {
            return;
        }
        let distinct_prev = self.prev.as_ref().is_some_and(|p| {
            !self.active.as_ref().is_some_and(|a| {
                a.track.playlist_index == p.track.playlist_index && a.track.path == p.track.path
            })
        });
        if self.last_track.is_none() && !distinct_prev {
            return;
        }
        self.third_permit_armed = true;
        self.release_permit();
    }

    fn drop_prev(&mut self) {
        if let Some(deck) = self.prev.take() {
            let same = self.active.as_ref().is_some_and(|a| {
                a.track.playlist_index == deck.track.playlist_index
                    && a.track.path == deck.track.path
            });
            if same {
                retire_upgrade_fade(deck.upgrade_fade);
                return;
            }
            self.push_history(deck_track_retiring_upgrade(deck));
        }
    }

    fn release_outgoing_slot(&mut self) {
        // A fade already granted the loader a temporary third slot. A hard
        // jump without a fade still owes the loader one regular slot.
        if !self.retain_history && self.third_permit_armed {
            self.third_permit_armed = false;
        } else {
            self.release_permit();
        }
    }

    fn push_history(&mut self, track: PreparedTrack) {
        if !self.retain_history {
            self.release_outgoing_slot();
            retire_prepared(track);
            return;
        }
        if self.manual_action == Some(NavAction::TransitionToPrev) {
            self.cancel_pending_nav();
        }
        if let Some(old) = self.last_track.replace(track) {
            self.release_permit();
            retire_prepared(old);
        } else {
            self.arm_third_permit_if_needed();
        }
    }

    fn retire_active(&mut self) {
        if let Some(deck) = self.active.take() {
            self.push_history(deck_track_retiring_upgrade(deck));
        }
    }

    fn clear_phase_align(&mut self) {
        self.phase_align_ready = None;
        self.phase_align_rx = None;
    }

    fn defer_nav_commands(&mut self) {
        while let Ok(action) = self.nav_rx.try_recv() {
            self.deferred_nav.push_back(action);
        }
    }

    fn drain_nav_commands(&mut self) {
        if self.future_fence.is_some() {
            return;
        }
        self.defer_nav_commands();
        if self.prefetch_depth() == 0 {
            let last = self.deferred_nav.pop_back();
            self.deferred_nav.clear();
            if let Some(action) = last {
                self.begin_nav(action);
            }
            return;
        }
        while let Some(action) = self.deferred_nav.pop_front() {
            self.begin_nav(action);
        }
    }

    fn begin_nav(&mut self, action: NavAction) {
        if self.future_fence.is_some() {
            self.defer_nav_commands();
            self.deferred_nav.push_back(action);
            return;
        }
        let action = match self.active.as_ref() {
            Some(active) if active.track.head_only => match action {
                NavAction::TransitionToNext => NavAction::JumpToNextIntro,
                NavAction::TransitionToPrev => NavAction::JumpToPrevIntro,
                other => other,
            },
            _ => action,
        };
        if self.active.is_none() {
            return;
        }
        match action {
            NavAction::TransitionToPrev | NavAction::JumpToPrevIntro
                if self.last_track.is_none() =>
            {
                return;
            }
            NavAction::TransitionToNext | NavAction::JumpToNextIntro
                if self.next_track.is_none() =>
            {
                return;
            }
            _ => {}
        }

        if action == NavAction::TransitionToNext && self.manual_action == Some(action) {
            return;
        }

        let target_index = match action {
            NavAction::RestartCurrent => {
                self.active
                    .as_ref()
                    .expect("checked active")
                    .track
                    .playlist_index
            }
            NavAction::TransitionToPrev | NavAction::JumpToPrevIntro => {
                self.last_track
                    .as_ref()
                    .expect("checked previous")
                    .playlist_index
            }
            NavAction::TransitionToNext | NavAction::JumpToNextIntro => {
                self.next_track
                    .as_ref()
                    .expect("checked next")
                    .playlist_index
            }
        };

        if matches!(
            action,
            NavAction::JumpToPrevIntro | NavAction::JumpToNextIntro
        ) {
            self.cancel_pending_nav();
            let trace = self.accept_navigation_trace(action, target_index);
            self.execute_jump(action, Some(trace));
            return;
        }

        self.cancel_pending_nav();
        self.nav_gen = self.nav_gen.wrapping_add(1);
        self.accept_navigation_trace(action, target_index);
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let simple_fade = bar_to_frames(self.options.fade_bars.max(1), self.bar_frames);
        let material_end = active.track.frames.saturating_sub(simple_fade);
        let natural_end = if active.track.outro_start_out > active.playhead {
            active.track.outro_start_out
        } else {
            material_end
        };
        self.manual_deadline = Some(
            active
                .playhead
                .saturating_add(bar_to_frames(24, self.bar_frames))
                .min(natural_end)
                .min(material_end),
        );
        self.manual_action = Some(action);
        self.manual_pending = Some(ManualDemand {
            generation: self.nav_gen,
            action,
        });
        self.kick_manual_plan_if_idle();
    }

    /// A plan built from the replaced samples is stale, but the request that
    /// produced it is not: accept it again against the new material, or a
    /// host waiting for that request to resolve waits for the track to end.
    fn replan_pending_nav(&mut self) {
        let action = self.manual_action;
        self.cancel_pending_nav();
        if let Some(action) = action {
            self.begin_nav(action);
        }
    }

    fn cancel_pending_nav(&mut self) {
        self.pending_nav = None;
        self.manual_pending = None;
        self.manual_deadline = None;
        self.manual_action = None;
        self.nav_gen = self.nav_gen.wrapping_add(1);
    }

    fn accept_navigation_trace(
        &mut self,
        action: NavAction,
        target_index: usize,
    ) -> ActiveNavigationTrace {
        let (
            active_playhead,
            current_index,
            active_preview,
            active_head_only,
            target_preview,
            target_head_only,
        ) = {
            let active = self
                .active
                .as_ref()
                .expect("accepted navigation has active deck");
            let target = match action {
                NavAction::RestartCurrent => &active.track,
                NavAction::TransitionToPrev | NavAction::JumpToPrevIntro => {
                    self.last_track.as_ref().expect("accepted previous target")
                }
                NavAction::TransitionToNext | NavAction::JumpToNextIntro => {
                    self.next_track.as_ref().expect("accepted next target")
                }
            };
            (
                active.playhead,
                active.track.playlist_index,
                active.track.preview,
                active.track.head_only,
                target.preview,
                target.head_only,
            )
        };
        let trace = ActiveNavigationTrace {
            generation: self.nav_gen,
            action,
            target_index,
            target_source_generation: self.source_generation,
        };
        self.emit_navigation_trace(NavigationTrace::Accepted {
            generation: trace.generation,
            action,
            render_frame: self.render_frame,
            active_playhead,
            current_index,
            source_generation: self.source_generation,
            active_preview,
            active_head_only,
            target_index,
            target_source_generation: trace.target_source_generation,
            target_preview,
            target_head_only,
        });
        trace
    }

    fn emit_navigation_trace(&self, trace: NavigationTrace) {
        if self
            .navigation_trace_tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(trace).is_err())
        {
            self.navigation_trace_dropped
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn manual_plan_diagnostic(&self, plan: &ManualPlan) -> ManualPlanDiagnostic {
        ManualPlanDiagnostic {
            generation: plan.generation,
            start: plan.start,
            entry: plan.entry,
            prev_nudge: plan.prev_nudge,
            next_main: plan
                .key
                .target_first
                .saturating_add(bar_to_frames(plan.key.target_intro, self.bar_frames))
                .saturating_sub(plan.entry),
            fade_in_end: plan.fade_in_end,
            fade_out_start: plan.fade_out_start,
            fade_out_end: plan.fade_out_end,
            simple: plan.simple,
            reason: plan.reason,
        }
    }

    fn poll_nav_tempo(&mut self) {
        loop {
            match self.manual_rx.try_recv() {
                Ok(plan) => {
                    self.manual_in_flight = false;
                    if reply_is_current(
                        plan.generation,
                        self.nav_gen,
                        self.manual_plan_matches(&plan),
                    ) {
                        self.pending_nav = Some(PendingNav::Planned(plan));
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.manual_in_flight = false;
                    self.manual_pending = None;
                    break;
                }
            }
        }
        self.kick_manual_plan_if_idle();
    }

    fn tick_pending_nav(&mut self) {
        let plan_fact = self.pending_nav.as_ref().map(|pending| match pending {
            PendingNav::Planned(plan) => PlanFact {
                generation: plan.generation,
                start: plan.start,
                identity_matches: self.manual_plan_matches(plan),
            },
        });
        let plan_action = self.pending_nav.as_ref().map(|pending| match pending {
            PendingNav::Planned(plan) => plan.key.action,
        });
        let active_playhead = self.active.as_ref().map(|active| active.playhead);
        let deadline = self.manual_deadline.map(|frame| DeadlineFact {
            frame,
            fallback_available: self.manual_action.is_some(),
        });

        match tick_decision(self.nav_gen, active_playhead, plan_fact, deadline) {
            TickDecision::Wait => {}
            TickDecision::Drop => {
                self.pending_nav = None;
            }
            TickDecision::Apply => {
                let Some(PendingNav::Planned(plan)) = self.pending_nav.take() else {
                    return;
                };
                self.manual_deadline = None;
                self.manual_action = None;
                self.commit_manual_plan(plan);
            }
            TickDecision::Replan => {
                let Some(action) = plan_action else {
                    return;
                };
                self.pending_nav = None;
                self.manual_pending = Some(ManualDemand {
                    generation: self.nav_gen,
                    action,
                });
                self.kick_manual_plan_if_idle();
            }
            TickDecision::DeadlineFallback => {
                let Some(action) = self.manual_action else {
                    return;
                };
                self.manual_deadline = None;
                self.manual_action = None;
                self.manual_pending = None;
                self.pending_nav = None;
                let accepted_generation = self.nav_gen;
                self.nav_gen = self.nav_gen.wrapping_add(1);
                if let Some(mut plan) = self.manual_simple_plan(action, "deadline fallback") {
                    plan.generation = accepted_generation;
                    self.commit_manual_plan(plan);
                }
            }
            TickDecision::LateFallback => {
                let Some(action) = plan_action else {
                    return;
                };
                self.pending_nav = None;
                self.manual_deadline = None;
                self.manual_action = None;
                if let Some(plan) = self.manual_simple_plan(action, "late preparation fallback") {
                    self.commit_manual_plan(plan);
                }
            }
        }
    }

    fn manual_plan_matches(&self, plan: &ManualPlan) -> bool {
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        let target = match plan.key.action {
            NavAction::RestartCurrent => &active.track,
            NavAction::TransitionToPrev => match self.last_track.as_ref() {
                Some(t) => t,
                None => return false,
            },
            NavAction::TransitionToNext => match self.next_track.as_ref() {
                Some(t) => t,
                None => return false,
            },
            _ => return false,
        };
        let key = &plan.key;
        key.active_path == active.track.path
            && key.active_index == active.track.playlist_index
            && key.active_ptr == Arc::as_ptr(&active.track.samples) as usize
            && key.active_frames == active.track.frames
            && key.active_first == active.track.first_downbeat_out
            && key.active_preview == active.track.preview
            && key.target_path == target.path
            && key.target_index == target.playlist_index
            && key.target_ptr == Arc::as_ptr(&target.samples) as usize
            && key.target_frames == target.frames
            && key.target_first == target.first_downbeat_out
            && key.target_intro == target.intro_bars
            && key.target_preview == target.preview
    }

    fn kick_manual_plan_if_idle(&mut self) {
        if self.manual_in_flight {
            return;
        }
        let Some(demand) = self.manual_pending.take() else {
            return;
        };
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let target = match demand.action {
            NavAction::RestartCurrent => &active.track,
            NavAction::TransitionToPrev => match self.last_track.as_ref() {
                Some(t) => t,
                None => return,
            },
            NavAction::TransitionToNext => match self.next_track.as_ref() {
                Some(t) => t,
                None => return,
            },
            _ => return,
        };
        if !reply_is_current(demand.generation, self.nav_gen, true) {
            return;
        }
        let request = ManualRequest {
            generation: demand.generation,
            key: manual_key(demand.action, &active.track, target),
            playhead: active
                .playhead
                .saturating_add(bar_to_frames(1, self.bar_frames))
                .min(active.track.frames),
            deadline: self.manual_deadline.unwrap_or(u64::MAX),
            active: Arc::clone(&active.track.samples),
            target: Arc::clone(&target.samples),
            bar_frames: self.bar_frames,
            sample_rate: self.options.output_sample_rate,
            target_bpm: self.options.target_bpm(),
            fade_bars: self.options.fade_bars,
        };
        if self.block_on_preview_upgrade {
            let plan = build_manual_plan(request);
            if reply_is_current(
                plan.generation,
                self.nav_gen,
                self.manual_plan_matches(&plan),
            ) {
                self.pending_nav = Some(PendingNav::Planned(plan));
            }
            return;
        }
        match self.manual_tx.try_send(request) {
            Ok(()) => self.manual_in_flight = true,
            Err(TrySendError::Full(_)) => {
                self.manual_pending = Some(demand);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    fn commit_manual_plan(&mut self, plan: ManualPlan) {
        if !self.manual_plan_matches(&plan) {
            return;
        }
        let admission = {
            let active = self.active.as_ref().expect("matched active");
            let target = match plan.key.action {
                NavAction::RestartCurrent => &active.track,
                NavAction::TransitionToPrev => self.last_track.as_ref().expect("matched previous"),
                NavAction::TransitionToNext => self.next_track.as_ref().expect("matched next"),
                _ => return,
            };
            admit_frames(
                active.track.frames,
                target.frames,
                plan.start.saturating_add(plan.prev_nudge),
                plan.entry,
                plan.fade_in_end,
                plan.fade_out_start,
                plan.fade_out_end,
                plan.target_horizon,
                plan.simple,
            )
        };
        let Some(admission) = admission else {
            self.cancel_pending_nav();
            return;
        };
        let action = plan.key.action;
        let target = match action {
            NavAction::RestartCurrent => match self.active.as_ref() {
                Some(d) => d.track.clone(),
                None => return,
            },
            NavAction::TransitionToPrev => match self.last_track.take() {
                Some(t) => t,
                None => return,
            },
            NavAction::TransitionToNext => match self.take_next() {
                Some(t) => t,
                None => return,
            },
            _ => return,
        };
        let mut plan = plan;
        plan.entry = admission.entry;
        plan.fade_in_end = admission.fade_in_end;
        plan.fade_out_start = admission.fade_out_start;
        plan.fade_out_end = admission.fade_out_end;
        self.last_manual_plan = Some(plan.clone());
        let trace = PendingNavigationTrace {
            active: ActiveNavigationTrace {
                generation: plan.generation,
                action,
                target_index: plan.key.target_index,
                target_source_generation: self.source_generation,
            },
            plan: self.manual_plan_diagnostic(&plan),
        };
        self.begin_transition_to(
            target,
            plan,
            matches!(action, NavAction::RestartCurrent),
            Some(trace),
        );
    }

    fn manual_simple_plan(&self, action: NavAction, reason: &'static str) -> Option<ManualPlan> {
        let active = self.active.as_ref()?;
        let target = match action {
            NavAction::RestartCurrent => &active.track,
            NavAction::TransitionToPrev => self.last_track.as_ref()?,
            NavAction::TransitionToNext => self.next_track.as_ref()?,
            _ => return None,
        };
        let entry = target
            .first_downbeat_out
            .min(target.frames.saturating_sub(1));
        let available = active
            .track
            .frames
            .saturating_sub(active.playhead)
            .min(target.frames.saturating_sub(entry));
        let fade = bar_to_frames(self.options.fade_bars.max(1), self.bar_frames).min(available);
        Some(ManualPlan {
            generation: self.nav_gen,
            key: manual_key(action, &active.track, target),
            start: active.playhead,
            entry,
            prev_nudge: 0,
            fade_in_end: fade,
            fade_out_start: 0,
            fade_out_end: fade,
            target_horizon: fade,
            simple: true,
            reason,
        })
    }

    fn abort_active_transition(&mut self) {
        self.active_navigation_trace = None;
        self.transition = None;
        self.awaiting_next_at_outro = false;
        if let Some(deck) = self.prev.take() {
            let shared = self.active.as_ref().is_some_and(|active| {
                active.track.playlist_index == deck.track.playlist_index
                    && active.track.path == deck.track.path
            });
            if !shared {
                self.release_outgoing_slot();
            }
            retire_deck(deck);
        }
        self.clear_phase_align();
    }

    fn execute_jump(&mut self, action: NavAction, trace: Option<ActiveNavigationTrace>) {
        match action {
            NavAction::JumpToPrevIntro => {
                let Some(prev) = self.last_track.take() else {
                    return;
                };
                self.abort_active_transition();
                if let Some(cur) = self.active.take() {
                    self.push_front_next(deck_track_retiring_upgrade(cur));
                }
                self.start_first(prev);
                if let Some(trace) = trace {
                    self.emit_navigation_trace(NavigationTrace::JumpApplied {
                        generation: trace.generation,
                        action: trace.action,
                        render_frame: self.render_frame,
                        current_index: self.current_index().expect("started previous"),
                        source_generation: self.source_generation,
                        target_index: trace.target_index,
                        target_source_generation: trace.target_source_generation,
                    });
                }
            }
            NavAction::JumpToNextIntro => {
                let Some(next) = self.take_next() else {
                    return;
                };
                self.abort_active_transition();
                if let Some(cur) = self.active.take() {
                    self.push_history(deck_track_retiring_upgrade(cur));
                }
                self.start_first(next);
                if let Some(trace) = trace {
                    self.emit_navigation_trace(NavigationTrace::JumpApplied {
                        generation: trace.generation,
                        action: trace.action,
                        render_frame: self.render_frame,
                        current_index: self.current_index().expect("started next"),
                        source_generation: self.source_generation,
                        target_index: trace.target_index,
                        target_source_generation: trace.target_source_generation,
                    });
                }
            }
            _ => {}
        }
    }

    fn begin_transition_to(
        &mut self,
        next: PreparedTrack,
        plan: ManualPlan,
        restart_same: bool,
        trace: Option<PendingNavigationTrace>,
    ) {
        self.abort_active_transition();
        self.cancel_pending_nav();
        let Some(active) = self.active.take() else {
            if !restart_same {
                self.push_front_next(next);
            }
            return;
        };

        let entry = plan.entry;
        let prev_nudge = plan.prev_nudge;

        let from_path = active.track.path.clone();
        let to_path = next.path.clone();
        let next_index = next.playlist_index;
        let same_track = restart_same
            || (active.track.playlist_index == next.playlist_index
                && active.track.path == next.path);

        let next_deck = Deck {
            track: next,
            playhead: entry,
            highpass_enabled: !plan.simple,
            filter: StereoHighPass::new(self.options.output_sample_rate, self.options.highpass_hz),
            upgrade_fade: None,
        };

        let mut prev_deck = active;
        prev_deck.highpass_enabled = false;
        if prev_nudge > 0 {
            let max_ph = prev_deck.track.frames.saturating_sub(1);
            prev_deck.playhead = prev_deck.playhead.saturating_add(prev_nudge).min(max_ph);
        }

        let (fade_in_end, fade_out_start, fade_out_end) =
            (plan.fade_in_end, plan.fade_out_start, plan.fade_out_end);
        let handoff_start = hpf_handoff_start(fade_in_end, self.bar_frames);

        self.pending_events.push(EngineEvent::TransitionStarted {
            from: from_path,
            to: to_path.clone(),
            entry_frame_out: entry,
            navigation: trace.as_ref().map(|trace| trace.active.action),
        });
        if !same_track {
            self.pending_events.push(EngineEvent::TrackStarted {
                index: next_index,
                path: to_path,
                entry_frame_out: entry,
            });
        }

        self.prev = Some(prev_deck);
        self.first_live_full_adopted |= !next_deck.track.preview;
        self.active = Some(next_deck);
        self.transition = Some(ActiveTransition {
            frames_into: 0,
            fade_in_end,
            handoff_start,
            fade_out_start,
            fade_out_end,
            simple: plan.simple,
        });
        self.awaiting_next_at_outro = false;
        self.arm_third_permit_if_needed();

        if let Some(trace) = trace {
            self.emit_navigation_trace(NavigationTrace::PlanApplied {
                generation: trace.active.generation,
                render_frame: self.render_frame,
                target_index: trace.active.target_index,
                target_source_generation: trace.active.target_source_generation,
                plan: trace.plan,
            });
            self.emit_navigation_trace(NavigationTrace::TransitionStarted {
                generation: trace.active.generation,
                action: trace.active.action,
                render_frame: self.render_frame,
                previous_playhead: self.prev.as_ref().expect("transition previous").playhead,
                current_index: self.current_index().expect("transition active"),
                source_generation: self.source_generation,
                target_index: trace.active.target_index,
                target_source_generation: trace.active.target_source_generation,
            });
            self.active_navigation_trace = Some(trace.active);
        }

        let _ = same_track;
    }

    fn poll_phase_align(&mut self) {
        let Some(rx) = self.phase_align_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.phase_align_ready = Some(result);
                self.phase_align_rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.phase_align_rx = None;
            }
        }
    }

    fn kick_phase_align_if_needed(&mut self) {
        if self.active.as_ref().is_some_and(|a| a.track.head_only)
            || self.next_track.as_ref().is_some_and(|t| t.head_only)
        {
            return;
        }
        if self.phase_align_rx.is_some() || self.phase_align_ready.is_some() {
            return;
        }
        if self.transition.is_some() {
            return;
        }
        let (Some(active), Some(next)) = (self.active.as_ref(), self.next_track.as_ref()) else {
            return;
        };

        let prev_start = active.track.outro_start_out;
        let prev_samples = Arc::clone(&active.track.samples);
        let next_samples = Arc::clone(&next.samples);
        let nominal = next.first_downbeat_out.saturating_add(bar_to_frames(
            plan_transition(
                self.options.fade_bars,
                next.intro_bars,
                active.track.outro_bars,
            )
            .skip,
            self.bar_frames,
        ));
        let outro_intro_grid = active.track.outro_start_out;
        let outro_end_anchored = active.track.outro_end_anchored_out;
        let sample_rate = self.options.output_sample_rate;
        let beat_frames = self.bar_frames / f64::from(BEATS_PER_BAR);

        let (tx, rx) = mpsc::sync_channel(1);
        self.phase_align_rx = Some(rx);
        if thread::Builder::new()
            .name("funkot-phase-align".into())
            .spawn(move || {
                let (entry, nudge) = align_next_entry_with_phase_hypotheses(
                    &prev_samples,
                    prev_start,
                    &next_samples,
                    nominal,
                    outro_intro_grid,
                    outro_end_anchored,
                    sample_rate,
                    beat_frames,
                );
                let _ = tx.send((prev_start, entry, nudge));
            })
            .is_err()
        {
            self.phase_align_rx = None;
        }
    }

    fn mark_finished(&mut self) {
        self.resume_fade = None;
        self.finished = true;
        if !self.finished_emitted {
            self.finished_emitted = true;
            self.pending_events.push(EngineEvent::Finished);
        }
    }

    fn drain_loader(&mut self) {
        if self.future_fence.is_some() {
            return;
        }
        if self
            .scheduled_first_live_upgrade
            .as_ref()
            .is_some_and(|(at, adoption, _, _)| {
                *at == self.render_frame
                    && (*adoption == FirstLiveReplayUpgradeAdoption::Queued
                        || self.replay_initial_track.is_none())
            })
        {
            let (_, adoption, track, provenance) = self
                .scheduled_first_live_upgrade
                .take()
                .expect("scheduled upgrade");
            if adoption == FirstLiveReplayUpgradeAdoption::Queued {
                self.apply_queued_first_live_upgrade(track, provenance);
            } else {
                self.apply_upgrade(track, Some(provenance));
            }
        }
        loop {
            match self.loader_rx.try_recv() {
                Ok(LoaderMsg::Ready(track, provenance)) => {
                    if provenance.is_some() && self.first_live_ready_frame.is_none() {
                        self.pending_first_live_provenance = provenance;
                    }
                    if self.next_track.is_none() {
                        self.next_track = Some(track);
                        self.kick_phase_align_if_needed();
                    } else {
                        // Permits bound this queue. While history is empty, its
                        // permit can deliver one track more than `prefetch_depth`.
                        self.head_queue.push_back(track);
                    }
                }
                Ok(LoaderMsg::Extend {
                    previous,
                    track,
                    first,
                }) => {
                    self.apply_matching_upgrade(track, None, Some(previous), first);
                }
                Ok(LoaderMsg::Upgrade(track, provenance)) => {
                    self.apply_upgrade(track, provenance);
                }
                Ok(LoaderMsg::Failed {
                    index,
                    path,
                    message,
                    attempt,
                }) => {
                    let permit = attempt.permit();
                    if let FailedAttempt::AfterPreview(preview) = attempt {
                        self.failed_preview.retain(|pcm| pcm.strong_count() != 0);
                        self.failed_preview
                            .extend(preview.into_iter().filter(|pcm| pcm.strong_count() != 0));
                    }
                    self.pending_events.push(EngineEvent::TrackFailed {
                        index,
                        path,
                        message,
                    });
                    if first_live::release_failed_permit(permit) {
                        self.release_permit();
                    }
                }
                Ok(LoaderMsg::Exhausted) => {
                    self.loader_exhausted = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.loader_exhausted = true;
                    break;
                }
            }
        }
    }

    fn target_failed(&self, samples: &Arc<Pcm>) -> bool {
        self.failed_preview
            .iter()
            .any(|failed| std::ptr::eq(failed.as_ptr(), Arc::as_ptr(samples)))
    }

    fn apply_upgrade(&mut self, track: PreparedTrack, provenance: Option<FirstLiveProvenance>) {
        self.apply_matching_upgrade(track, provenance, None, true);
    }

    fn apply_matching_upgrade(
        &mut self,
        track: PreparedTrack,
        provenance: Option<FirstLiveProvenance>,
        previous: Option<Weak<Pcm>>,
        first: bool,
    ) {
        let matches = |candidate: &PreparedTrack| {
            previous
                .as_ref()
                .is_none_or(|pcm| std::ptr::eq(pcm.as_ptr(), Arc::as_ptr(&candidate.samples)))
                && candidate.path == track.path
                && candidate.playlist_index == track.playlist_index
        };
        let active_allowed = self.active.as_ref().is_some_and(|deck| {
            first_live::upgrade_allowed(
                matches(&deck.track),
                deck.track.preview,
                deck.track.head_only,
                self.target_failed(&deck.track.samples),
                track.preview,
                !track.head_only && track.frames > deck.track.frames,
            )
        });
        if active_allowed {
            let deck = self.active.as_mut().expect("allowed active deck");
            let old_playhead = deck.playhead;
            let preview_frames = deck.track.frames;
            let playlist_index = deck.track.playlist_index;
            let playhead = old_playhead.min(track.frames);
            let full = !track.preview;
            let old = std::mem::replace(&mut deck.track, track);
            self.render_diagnostics.preview_upgrades =
                self.render_diagnostics.preview_upgrades.saturating_add(1);
            self.render_diagnostics.last_preview_upgrade = Some(PreviewUpgrade {
                playlist_index,
                playhead: old_playhead,
                preview_frames,
                render_frame: self.render_frame,
                evidence: provenance.as_ref().map(|p| p.evidence),
            });
            if let Some(provenance) = provenance {
                self.first_live_evidence = Some(provenance.evidence);
                self.first_live_recipe = Some(provenance.recipe);
            }
            if full {
                self.first_live_full_adopted = true;
                self.replay_upgrade_pending = false;
            }
            deck.playhead = playhead;
            // A preview has no outro, so playback can already be inside the full
            // track's. Hand over on its next bar line; at the outro start itself the
            // ordinary transition is on time (#103).
            if full && playhead > deck.track.outro_start_out {
                self.awaiting_next_at_outro = true;
                self.outro_anchor = deck.track.outro_start_out;
            }
            deck.upgrade_fade = Some(UpgradeFade {
                track: old,
                playhead: old_playhead,
                frames_into: 0,
                frames: declick_frames(self.options.output_sample_rate),
            });
            self.clear_phase_align();
            self.replan_pending_nav();
            self.kick_phase_align_if_needed();
            return;
        }

        let mut queued = self.next_track.iter().chain(&self.head_queue);
        let queued_target = queued.position(|next| {
            first_live::upgrade_allowed(
                matches(next),
                next.preview,
                next.head_only,
                self.target_failed(&next.samples),
                track.preview,
                !track.head_only && track.frames > next.frames,
            )
        });
        if let Some(position) = queued_target {
            let mut queued = self.next_track.iter_mut().chain(&mut self.head_queue);
            let next = queued.nth(position).expect("allowed queued track");
            let full = !track.preview;
            let old = std::mem::replace(next, track);
            if let Some(provenance) = provenance {
                self.pending_first_live_provenance = Some(provenance);
                self.queued_first_live_upgrade_frame = Some(self.render_frame);
            }
            if full && first {
                self.first_live_full_adopted = true;
                self.replay_upgrade_pending = false;
            }
            retire_prepared(old);
            self.clear_phase_align();
            self.replan_pending_nav();
            self.kick_phase_align_if_needed();
            return;
        }

        retire_prepared(track);
    }

    fn apply_queued_first_live_upgrade(
        &mut self,
        track: PreparedTrack,
        provenance: FirstLiveProvenance,
    ) {
        let Some(initial) = self.replay_initial_track.as_ref() else {
            self.apply_upgrade(track, Some(provenance));
            return;
        };
        if !first_live::upgrade_allowed(
            initial.path == track.path && initial.playlist_index == track.playlist_index,
            initial.preview,
            initial.head_only,
            self.target_failed(&initial.samples),
            track.preview,
            !track.head_only && track.frames > initial.frames,
        ) {
            retire_prepared(track);
            return;
        }
        let initial = self.replay_initial_track.as_mut().expect("replay initial");
        let old = std::mem::replace(initial, track);
        retire_prepared(old);
        self.pending_first_live_provenance = Some(provenance);
        self.queued_first_live_upgrade_frame = Some(self.render_frame);
        self.replay_upgrade_pending = false;
    }

    fn preview_exhausted_awaiting_upgrade(&self) -> bool {
        self.active
            .as_ref()
            .map(|d| d.track.awaits_upgrade() && d.playhead >= d.track.frames)
            .unwrap_or(false)
    }

    fn tick_head_only(&mut self) {
        if self.future_fence.is_some() {
            return;
        }
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if !active.track.head_only {
            return;
        }
        if active.playhead < active.track.frames {
            return;
        }

        if self.loader_exhausted && self.ready_ahead() == 0 {
            self.retire_active();
            self.drop_prev();
            self.mark_finished();
            return;
        }
        if let Some(next) = self.next_track.as_ref() {
            if !next.head_only {
                self.execute_jump(NavAction::JumpToNextIntro, None);
                return;
            }
        }
        if let Some(active) = self.active.as_mut() {
            active.playhead = active
                .track
                .first_downbeat_out
                .min(active.track.frames.saturating_sub(1));
        }
    }

    fn end_failed_preview(&mut self) {
        self.retire_active();
        self.drop_prev();
        if let Some(next) = self.take_next() {
            self.start_first(next);
        } else if self.loader_exhausted {
            self.mark_finished();
        }
    }

    fn await_preview_upgrade(&mut self) {
        loop {
            let awaiting = self.preview_exhausted_awaiting_upgrade();
            let failed = self
                .active
                .as_ref()
                .is_some_and(|deck| self.target_failed(&deck.track.samples));
            match first_live::preview_wait(
                awaiting,
                self.stopped,
                self.finished,
                failed,
                self.loader_exhausted,
                self.replay_upgrade_pending,
                self.block_on_preview_upgrade,
            ) {
                PreviewWait::Idle | PreviewWait::Yield => return,
                PreviewWait::EndDeck => {
                    self.end_failed_preview();
                    return;
                }
                PreviewWait::Poll => {
                    self.drain_loader();
                    let awaiting = self.preview_exhausted_awaiting_upgrade();
                    let failed = self
                        .active
                        .as_ref()
                        .is_some_and(|deck| self.target_failed(&deck.track.samples));
                    if matches!(
                        first_live::preview_wait(
                            awaiting,
                            self.stopped,
                            self.finished,
                            failed,
                            self.loader_exhausted,
                            self.replay_upgrade_pending,
                            self.block_on_preview_upgrade,
                        ),
                        PreviewWait::Poll
                    ) {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    }

    fn start_first(&mut self, track: PreparedTrack) {
        if self.replacement_current_slot_reserved {
            self.replacement_current_slot_reserved = false;
            self.release_permit();
        }
        self.awaiting_next_at_outro = false;
        self.outro_anchor = 0;
        self.clear_phase_align();
        self.cancel_pending_nav();
        let path = track.path.clone();
        let index = track.playlist_index;
        if self.first_live_ready_frame.is_none() {
            self.first_live_ready_frame = Some(self.render_frame);
            if let Some(provenance) = self.pending_first_live_provenance.take() {
                if provenance.evidence.playlist_index == index {
                    self.first_live_evidence = Some(provenance.evidence);
                    self.first_live_recipe = Some(provenance.recipe);
                }
            }
        }
        if !track.preview {
            self.first_live_full_adopted = true;
        }
        let playhead = track.first_downbeat_out.min(track.frames.saturating_sub(1));
        let filter = StereoHighPass::new(self.options.output_sample_rate, self.options.highpass_hz);
        self.active = Some(Deck {
            track,
            playhead,
            highpass_enabled: false,
            filter,
            upgrade_fade: None,
        });
        self.pending_events.push(EngineEvent::TrackStarted {
            index,
            path,
            entry_frame_out: playhead,
        });
        self.kick_phase_align_if_needed();
    }

    fn maybe_start_or_update_transition(&mut self) {
        if self.future_fence.is_some() {
            return;
        }
        if self.transition.is_some() || self.pending_nav.is_some() {
            return;
        }

        let Some(active) = self.active.as_ref() else {
            return;
        };

        if self.awaiting_next_at_outro {
            self.try_begin_delayed_transition();
            return;
        }

        if active.track.awaits_upgrade() || active.playhead < active.track.outro_start_out {
            return;
        }

        if self.auto_entry_ready() {
            self.begin_transition(0);
        } else if self.loader_exhausted {
        } else {
            self.awaiting_next_at_outro = true;
            self.outro_anchor = active.track.outro_start_out;
        }
    }

    fn auto_entry_ready(&self) -> bool {
        self.next_track.as_ref().is_some_and(|next| {
            !next.awaits_upgrade()
                || next.frames
                    > next
                        .first_downbeat_out
                        .saturating_add(bar_to_frames(next.intro_bars, self.bar_frames))
        })
    }

    fn try_begin_delayed_transition(&mut self) {
        if !self.auto_entry_ready() {
            return;
        }
        let Some(active) = self.active.as_ref() else {
            return;
        };

        let frames_past = active.playhead.saturating_sub(self.outro_anchor);
        let bars_past = (frames_past as f64 / self.bar_frames).floor() as u32;
        let next_boundary = self.outro_anchor + bar_to_frames(bars_past + 1, self.bar_frames);
        let this_boundary = self.outro_anchor + bar_to_frames(bars_past, self.bar_frames);
        if active.playhead != this_boundary && active.playhead < next_boundary {
            return;
        }

        let bars_into = if active.playhead >= next_boundary {
            bars_past + 1
        } else {
            bars_past
        };

        let o_remaining = active.track.outro_bars.saturating_sub(bars_into);
        let next_intro = self.next_track.as_ref().map(|t| t.intro_bars).unwrap_or(0);
        let f_eff = {
            let from_intro = next_intro.saturating_sub(MAIN_GAP_BARS) / 2;
            let from_outro = o_remaining / 2;
            self.options
                .fade_bars
                .min(from_intro)
                .min(from_outro)
                .max(1)
        };
        if o_remaining < 2 * f_eff {
            return;
        }

        self.awaiting_next_at_outro = false;
        self.begin_transition(bars_into);
    }

    fn begin_transition(&mut self, bars_already_into_outro: u32) {
        self.cancel_pending_nav();
        self.poll_phase_align();
        let phase_align = self.phase_align_ready.take();
        self.clear_phase_align();
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let Some(next) = self.next_track.as_ref() else {
            return;
        };
        let o = active
            .track
            .outro_bars
            .saturating_sub(bars_already_into_outro);
        let plan = plan_transition(self.options.fade_bars, next.intro_bars, o);
        let nominal = next
            .first_downbeat_out
            .saturating_add(bar_to_frames(plan.skip, self.bar_frames));
        let beat_frames = self.bar_frames / f64::from(BEATS_PER_BAR);
        let (entry, prev_nudge) = match phase_align {
            Some((prev_start, entry, nudge)) if prev_start == active.playhead => (entry, nudge),
            _ if self.block_on_preview_upgrade => align_next_entry_with_phase_hypotheses(
                &active.track.samples,
                active.playhead,
                &next.samples,
                nominal,
                active.track.outro_start_out,
                active.track.outro_end_anchored_out,
                self.options.output_sample_rate,
                beat_frames,
            ),
            _ => (nominal, 0),
        };
        let entry = if next.head_only {
            next.first_downbeat_out
        } else {
            entry
        };
        let fade_in_end = bar_to_frames(plan.f_eff, self.bar_frames);
        let fade_out_start = bar_to_frames(plan.fadeout_start, self.bar_frames);
        let fade_out_end = bar_to_frames(plan.fadeout_end, self.bar_frames);
        let target_main = next
            .first_downbeat_out
            .saturating_add(bar_to_frames(next.intro_bars, self.bar_frames));
        let full_at = |entry, prev_start| {
            if plan.f_eff == 0 || entry >= target_main {
                return None;
            }
            admit_frames(
                active.track.frames,
                next.frames,
                prev_start,
                entry,
                fade_in_end,
                fade_out_start,
                fade_out_end,
                target_main.saturating_sub(entry).saturating_add(1),
                false,
            )
        };
        let full = full_at(entry, active.playhead.saturating_add(prev_nudge))
            .or_else(|| full_at(nominal, active.playhead));
        let entry = nominal.min(next.frames.saturating_sub(1));
        let simple_fade = if plan.fadeout_end == 0 {
            0
        } else {
            bar_to_frames(self.options.fade_bars.max(1), self.bar_frames)
        };
        let admission = full.or_else(|| {
            admit_frames(
                active.track.frames,
                next.frames,
                active.playhead,
                entry,
                simple_fade,
                0,
                simple_fade,
                0,
                true,
            )
        });
        let Some(admission) = admission else { return };

        let active = self.active.take().expect("admitted active");
        let next = self.take_next().expect("admitted next");

        let from_path = active.track.path.clone();
        let to_path = next.path.clone();
        let next_index = next.playlist_index;

        let next_deck = Deck {
            track: next,
            playhead: admission.entry,
            highpass_enabled: full.is_some(),
            filter: StereoHighPass::new(self.options.output_sample_rate, self.options.highpass_hz),
            upgrade_fade: None,
        };

        let mut prev_deck = active;
        prev_deck.highpass_enabled = false;
        prev_deck.playhead = admission.prev_start;

        self.pending_events.push(EngineEvent::TransitionStarted {
            from: from_path,
            to: to_path.clone(),
            entry_frame_out: admission.entry,
            navigation: None,
        });
        self.pending_events.push(EngineEvent::TrackStarted {
            index: next_index,
            path: to_path,
            entry_frame_out: admission.entry,
        });

        self.prev = Some(prev_deck);
        self.first_live_full_adopted |= !next_deck.track.preview;
        self.active = Some(next_deck);
        let handoff_start = hpf_handoff_start(admission.fade_in_end, self.bar_frames);
        self.transition = Some(ActiveTransition {
            frames_into: 0,
            fade_in_end: admission.fade_in_end,
            handoff_start,
            fade_out_start: admission.fade_out_start,
            fade_out_end: admission.fade_out_end,
            simple: full.is_none(),
        });
        self.arm_third_permit_if_needed();
    }

    fn render_one_frame(&mut self) -> (f32, f32) {
        let past_fade_out = self
            .transition
            .as_ref()
            .is_some_and(|t| t.frames_into >= t.fade_out_end);
        if past_fade_out || (self.transition.is_none() && self.prev.is_some()) {
            self.drop_prev();
            if past_fade_out {
                self.transition = None;
                if let Some(trace) = self.active_navigation_trace.take() {
                    self.emit_navigation_trace(NavigationTrace::FadeCompleted {
                        generation: trace.generation,
                        action: trace.action,
                        render_frame: self.render_frame,
                        active_playhead: self.active.as_ref().map_or(0, |deck| deck.playhead),
                        current_index: self.current_index().unwrap_or(trace.target_index),
                        source_generation: self.source_generation,
                        target_index: trace.target_index,
                        target_source_generation: trace.target_source_generation,
                    });
                }
            }
        }

        let (
            in_trans,
            frames_into,
            fade_in_end,
            handoff_start,
            fade_out_start,
            fade_out_end,
            simple,
        ) = if let Some(t) = self.transition.as_ref() {
            (
                true,
                t.frames_into,
                t.fade_in_end,
                t.handoff_start,
                t.fade_out_start,
                t.fade_out_end,
                t.simple,
            )
        } else {
            (false, 0, 0, 0, 0, 0, false)
        };

        let mut mix_l = 0.0f32;
        let mut mix_r = 0.0f32;
        let handoff_weight =
            if in_trans && !simple && frames_into >= handoff_start && frames_into < fade_in_end {
                Some(fade_in_gain(
                    frames_into - handoff_start,
                    fade_in_end - handoff_start,
                ))
            } else {
                None
            };

        if let Some(deck) = self.prev.as_mut() {
            let gain_env = if frames_into >= fade_out_start {
                let span = fade_out_end.saturating_sub(fade_out_start);
                fade_out_gain(frames_into - fade_out_start, span)
            } else {
                1.0
            };
            if !simple {
                deck.highpass_enabled = frames_into >= fade_in_end;
            } else {
                deck.highpass_enabled = false;
            }

            if deck.playhead < deck.track.frames || deck.upgrade_fade.is_some() {
                let (mut l, mut r) = read_deck_frame(deck);
                let mut fl = l;
                let mut fr = r;
                if !simple {
                    deck.filter.process_frame(&mut fl, &mut fr);
                }
                if gain_env > 0.0 {
                    if let Some(w) = handoff_weight {
                        l = l * (1.0 - w) + fl * w;
                        r = r * (1.0 - w) + fr * w;
                    } else if deck.highpass_enabled {
                        l = fl;
                        r = fr;
                    }
                    let g = gain_env * deck.track.gain_linear;
                    mix_l += l * g;
                    mix_r += r * g;
                }
                if deck.playhead < deck.track.frames {
                    deck.playhead += 1;
                }
            }
        }

        if let Some(deck) = self.active.as_mut() {
            let gain_env = if in_trans && frames_into < fade_in_end {
                fade_in_gain(frames_into, fade_in_end)
            } else {
                1.0
            };
            if in_trans {
                deck.highpass_enabled = !simple && frames_into < fade_in_end;
            }

            if deck.playhead < deck.track.frames || deck.upgrade_fade.is_some() {
                let (mut l, mut r) = read_deck_frame(deck);
                let raw_l = l;
                let raw_r = r;
                if deck.highpass_enabled {
                    deck.filter.process_frame(&mut l, &mut r);
                }
                if gain_env > 0.0 {
                    if let Some(w) = handoff_weight {
                        l = l * (1.0 - w) + raw_l * w;
                        r = r * (1.0 - w) + raw_r * w;
                    }
                    let g = gain_env * deck.track.gain_linear;
                    mix_l += l * g;
                    mix_r += r * g;
                }
                if deck.playhead < deck.track.frames {
                    deck.playhead += 1;
                }
            }
        }

        if in_trans {
            let should_drop = if let Some(t) = self.transition.as_mut() {
                t.frames_into += 1;
                t.frames_into >= t.fade_out_end
            } else {
                false
            };
            if should_drop {
                self.drop_prev();
                self.transition = None;
                if let Some(trace) = self.active_navigation_trace.take() {
                    self.emit_navigation_trace(NavigationTrace::FadeCompleted {
                        generation: trace.generation,
                        action: trace.action,
                        render_frame: self.render_frame.saturating_add(1),
                        active_playhead: self.active.as_ref().map_or(0, |deck| deck.playhead),
                        current_index: self.current_index().unwrap_or(trace.target_index),
                        source_generation: self.source_generation,
                        target_index: trace.target_index,
                        target_source_generation: trace.target_source_generation,
                    });
                }
            }
        }

        if let Some((frame, span)) = self.resume_fade {
            let gain = fade_in_gain(frame, span);
            mix_l *= gain;
            mix_r *= gain;
            self.resume_fade = (frame + 1 < span).then_some((frame + 1, span));
        }

        let active_done = self
            .active
            .as_ref()
            .map(|d| d.playhead >= d.track.frames && !d.track.preview && d.upgrade_fade.is_none())
            .unwrap_or(true);
        if active_done && self.transition.is_none() && self.future_fence.is_none() {
            if self.active.is_some() {
                self.retire_active();
            }
            self.drop_prev();
            self.drain_loader();
            if let Some(track) = self.take_next() {
                self.start_first(track);
            } else if self.loader_exhausted {
                self.mark_finished();
            }
        }

        (mix_l, mix_r)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        drop(self.permit_tx.take());
        while self.loader_rx.try_recv().is_ok() {}
        drop(self.loader_join.take());
    }
}

fn read_track_frame(track: &PreparedTrack, playhead: u64) -> (f32, f32) {
    let i = playhead as usize * 2;
    let s = &track.samples;
    if i + 1 < s.len() {
        (s.at(i), s.at(i + 1))
    } else {
        (0.0, 0.0)
    }
}

fn read_deck_frame(deck: &mut Deck) -> (f32, f32) {
    let i = deck.playhead as usize * 2;
    if deck.upgrade_fade.is_none() {
        let s = &deck.track.samples;
        return if i + 1 < s.len() {
            (s.at(i), s.at(i + 1))
        } else {
            (0.0, 0.0)
        };
    }
    let (new_l, new_r) = read_track_frame(&deck.track, deck.playhead);
    let (old_l, old_r, old_gain, frame, span) = {
        let fade = deck.upgrade_fade.as_mut().expect("checked above");
        let old = read_track_frame(&fade.track, fade.playhead);
        fade.playhead = fade.playhead.saturating_add(1);
        let frame = fade.frames_into.min(fade.frames.saturating_sub(1));
        fade.frames_into = fade.frames_into.saturating_add(1);
        (old.0, old.1, fade.track.gain_linear, frame, fade.frames)
    };
    let new_gain = deck.track.gain_linear;
    let old_scale = if new_gain.is_finite() && new_gain.abs() > f32::MIN_POSITIVE {
        old_gain / new_gain
    } else {
        0.0
    };
    let old_weight = fade_out_gain(frame, span);
    let new_weight = fade_in_gain(frame, span);
    let out = (
        old_l * old_scale * old_weight + new_l * new_weight,
        old_r * old_scale * old_weight + new_r * new_weight,
    );
    if deck
        .upgrade_fade
        .as_ref()
        .is_some_and(|fade| fade.frames_into >= fade.frames)
    {
        retire_upgrade_fade(deck.upgrade_fade.take());
    }
    out
}

fn prepared_loader_main(
    tracks: Vec<PreparedTrack>,
    tx: SyncSender<LoaderMsg>,
    permit_rx: Receiver<()>,
    shutdown: Arc<AtomicBool>,
) {
    for track in tracks {
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        if !wait_permit(&permit_rx, &shutdown) {
            return;
        }
        if !send_msg(&tx, LoaderMsg::Ready(track, None), &shutdown) {
            return;
        }
    }
    let _ = send_msg(&tx, LoaderMsg::Exhausted, &shutdown);
}

/// What to prepare next. `next` is polled once per loader iteration, so a
/// host-owned queue (append/reorder/remove) can change between calls without
/// restarting the engine. Returning `None` signals the playlist is exhausted.
pub trait TrackSource: Send {
    /// Next track to prepare, as `(playlist_index, path)`. `playlist_index` is
    /// surfaced verbatim in [`EngineEvent::TrackStarted`] / [`PreparedTrack`].
    /// `None` ends the playlist.
    fn next(&mut self) -> Option<(usize, PathBuf)>;

    /// Transfer PCM decoded during admission only with the selected occurrence.
    fn next_with_audio(&mut self) -> Option<(usize, PathBuf, Option<decode::AudioBuffer>)> {
        self.next().map(|(index, path)| (index, path, None))
    }
}

struct PlaylistSource {
    playlist: Vec<PathBuf>,
    random: bool,
    loop_playlist: bool,
    rng: Rng,
    order: Vec<usize>,
    pos: usize,
    started: bool,
}

impl PlaylistSource {
    fn new(playlist: Vec<PathBuf>, random: bool, loop_playlist: bool) -> Self {
        Self {
            playlist,
            random,
            loop_playlist,
            rng: Rng::from_time(),
            order: Vec::new(),
            pos: 0,
            started: false,
        }
    }
}

impl TrackSource for PlaylistSource {
    fn next(&mut self) -> Option<(usize, PathBuf)> {
        if self.playlist.is_empty() {
            return None;
        }
        if self.pos >= self.order.len() {
            if self.started && !self.loop_playlist {
                return None;
            }
            self.started = true;
            self.order = (0..self.playlist.len()).collect();
            if self.random {
                fisher_yates(&mut self.order, &mut self.rng);
            }
            self.pos = 0;
        }
        let idx = self.order[self.pos];
        self.pos += 1;
        Some((idx, self.playlist[idx].clone()))
    }
}

fn stream_forward(options: &EngineOptions, retain_history: bool) -> bool {
    !retain_history
        && !options.capture_first_live_provenance
        && options.head_only_secs.is_none()
        && matches!(options.pitch_mode, crate::PitchMode::Preserve)
}

// Only the first occurrence needs a second worker. The source stays on
// the loader thread and cannot advance until the first publication succeeds.
// Scoped joining also fences Exhausted behind the final first-track upgrade.
fn forward_loader(
    options: EngineOptions,
    mut source: Box<dyn TrackSource>,
    tx: SyncSender<LoaderMsg>,
    permits: Receiver<()>,
    shutdown: Arc<AtomicBool>,
) {
    if !wait_permit(&permits, &shutdown) {
        return;
    }
    let Some((index, path, decoded)) = source.next_with_audio() else {
        send_msg(&tx, LoaderMsg::Exhausted, &shutdown);
        return;
    };
    thread::scope(|scope| {
        let (gate, ready) = mpsc::sync_channel(1);
        let (input, receive) = mpsc::sync_channel(1);
        let path = &path;
        let (opts, out, stop) = (&options, &tx, &shutdown);
        let worker = thread::Builder::new()
            .name("funkot-first".into())
            .stack_size(8 * 1024 * 1024)
            .spawn_scoped(scope, move || {
                let Ok(decoded) = receive.recv() else {
                    return false;
                };
                let mut gate = Some(gate);
                let mut last = None;
                prepare_live(opts, path, index, stop, decoded, |msg| {
                    let msg = match msg {
                        LoaderMsg::Ready(track, None) => {
                            last = Some(Arc::downgrade(&track.samples));
                            LoaderMsg::Ready(track, None)
                        }
                        LoaderMsg::Upgrade(track, None) => {
                            let previous = last
                                .replace(Arc::downgrade(&track.samples))
                                .expect("published preview");
                            LoaderMsg::Extend {
                                previous,
                                track,
                                first: true,
                            }
                        }
                        other => other,
                    };
                    if !send_msg(out, msg, stop) {
                        return false;
                    }
                    if let Some(signal) = gate.take() {
                        let _ = signal.send(());
                    }
                    true
                })
            });
        if let Err(err) = worker {
            warn!("preparing first track serially: {err}");
            if !prepare_first_live(opts, path, index, out, stop, decoded) {
                return;
            }
        } else if input.send(decoded).is_err() || ready.recv().is_err() {
            return;
        }
        stream_remaining(opts, source, out, &permits, stop);
    });
    send_msg(&tx, LoaderMsg::Exhausted, &shutdown);
}

fn stream_remaining(
    options: &EngineOptions,
    mut source: Box<dyn TrackSource>,
    tx: &SyncSender<LoaderMsg>,
    permits: &Receiver<()>,
    shutdown: &AtomicBool,
) {
    while wait_permit(permits, shutdown) {
        let Some((index, path, decoded)) = source.next_with_audio() else {
            break;
        };
        if !stream_next(options, &path, index, tx, shutdown, decoded) {
            return;
        }
    }
}

// Render once on the full track grid. A manual fade only needs the entry,
// while automatic mixing can skip bars and needs the complete intro.
fn stream_next(
    options: &EngineOptions,
    path: &Path,
    index: usize,
    tx: &SyncSender<LoaderMsg>,
    shutdown: &AtomicBool,
    decoded: Option<decode::AudioBuffer>,
) -> bool {
    let mut sent: Vec<Weak<Pcm>> = Vec::new();
    let result = (|| -> Result<PreparedTrack> {
        let buffer = match decoded {
            Some(pcm) => pcm,
            None => decode::decode_file_bounded(path, None, Some(shutdown))?,
        };
        let analysis = cache::get_or_analyze(path, &options.cache_dir, &buffer)?;
        let initial = FirstLivePreparation::from_analysis(&analysis);
        let (rate, frames) = (buffer.sample_rate, buffer.frames);
        let hz = options.output_sample_rate;
        // One more bar covers the phase search on either side of the downbeat
        // and keeps the tail fade outside the material used for entry.
        let bars = options
            .fade_bars
            .max(crate::analysis::GROOVE_REFINE_BARS)
            .saturating_add(1);
        let mut runway = bar_to_frames(bars, options.bar_frames()).max(declick_frames(hz));
        let intro = bar_to_frames(
            initial.intro_bars.saturating_add(bars),
            options.bar_frames(),
        );
        let start = std::time::Instant::now();
        let mut progress = |samples: &[f32], total: usize| {
            if shutdown.load(Ordering::Relaxed)
                || sent.last().is_some_and(|pcm| pcm.strong_count() == 0)
            {
                return Err(Error::Engine("cancelled".into()));
            }
            let first = (initial.first_downbeat as f64 * position_scale(frames, total as u64))
                .round() as u64;
            let ready = (samples.len() / 2) as u64;
            if ready < first.saturating_add(runway) {
                return Ok(());
            }
            let mut preview = pack_rendered(
                options,
                path,
                index,
                &initial,
                rate,
                frames,
                initial.intro_bpm(),
                true,
                false,
                samples.to_vec(),
                total as u64,
            )?;
            // Use the same kick/hat refinement as the completed track before
            // publishing the intro as a transition target.
            preview.first_downbeat_out = refine_output_downbeat(
                samples,
                hz,
                first,
                options.bar_frames() / f64::from(BEATS_PER_BAR),
            )
            .min(ready - 1);
            let weak = Arc::downgrade(&preview.samples);
            let msg = match sent.last() {
                Some(previous) => LoaderMsg::Extend {
                    previous: previous.clone(),
                    track: preview,
                    first: false,
                },
                None => LoaderMsg::Ready(preview, None),
            };
            if !send_msg(tx, msg, shutdown) {
                return Err(Error::Engine("cancelled".into()));
            }
            sent.push(weak);
            let estimated = start.elapsed().as_secs_f64() * total as f64 / ready as f64;
            let buffered = ready - first;
            let enough =
                buffered as f64 > estimated * f64::from(hz) * FIRST_LIVE_BRIDGE_TIME_MARGIN;
            runway = if enough {
                if buffered >= intro {
                    u64::MAX
                } else {
                    intro
                }
            } else {
                runway.saturating_mul(2)
            };
            Ok(())
        };
        prepare_with_progress(
            options,
            path,
            index,
            buffer,
            &initial,
            false,
            false,
            Some(&mut progress),
        )
    })();
    let msg = match result {
        Ok(track) => match sent.pop() {
            Some(previous) => LoaderMsg::Extend {
                previous,
                track,
                first: false,
            },
            None => LoaderMsg::Ready(track, None),
        },
        Err(_) if sent.last().is_some_and(|pcm| pcm.strong_count() == 0) => return true,
        Err(err) => LoaderMsg::Failed {
            index,
            path: path.to_owned(),
            message: err.to_string(),
            attempt: preview_failure(sent),
        },
    };
    send_msg(tx, msg, shutdown)
}

fn loader_main(
    options: EngineOptions,
    source: Box<dyn TrackSource>,
    tx: SyncSender<LoaderMsg>,
    permit_rx: Receiver<()>,
    shutdown: Arc<AtomicBool>,
) {
    loader_main_mode(options, source, tx, permit_rx, shutdown, true);
}

fn loader_main_mode(
    options: EngineOptions,
    mut source: Box<dyn TrackSource>,
    tx: SyncSender<LoaderMsg>,
    permit_rx: Receiver<()>,
    shutdown: Arc<AtomicBool>,
    mut first_live: bool,
) {
    let head_secs = options.head_only_secs;

    loop {
        if shutdown.load(Ordering::SeqCst) {
            return;
        }

        if !wait_permit(&permit_rx, &shutdown) {
            return;
        }

        let (idx, path, decoded) = match source.next_with_audio() {
            Some(v) => v,
            None => {
                let _ = send_msg(&tx, LoaderMsg::Exhausted, &shutdown);
                return;
            }
        };

        let is_first = first_live;
        first_live = false;
        if is_first && head_secs.is_none() {
            if !prepare_first_live(&options, &path, idx, &tx, &shutdown, decoded) {
                return;
            }
        } else {
            match prepare_one_with_shutdown(&options, &path, idx, head_secs, &shutdown, decoded) {
                Ok(track) => {
                    if !send_msg(&tx, LoaderMsg::Ready(track, None), &shutdown) {
                        return;
                    }
                }
                Err(e) => {
                    let msg = LoaderMsg::Failed {
                        index: idx,
                        path: path.clone(),
                        message: e.to_string(),
                        attempt: FailedAttempt::BeforeReady,
                    };
                    if !send_msg(&tx, msg, &shutdown) {
                        return;
                    }
                }
            }
        }
    }
}

fn wait_permit(permit_rx: &Receiver<()>, shutdown: &AtomicBool) -> bool {
    if shutdown.load(Ordering::SeqCst) {
        return false;
    }
    match permit_rx.recv() {
        Ok(()) => !shutdown.load(Ordering::SeqCst),
        Err(_) => false,
    }
}

fn send_msg(tx: &SyncSender<LoaderMsg>, msg: LoaderMsg, shutdown: &AtomicBool) -> bool {
    let mut pending = Some(msg);
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return false;
        }
        let msg = match pending.take() {
            Some(m) => m,
            None => return true,
        };
        match tx.try_send(msg) {
            Ok(()) => return true,
            Err(TrySendError::Full(m)) => {
                pending = Some(m);
                thread::sleep(Duration::from_millis(50));
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn prepare_one_with_shutdown(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
    head_secs: Option<f64>,
    shutdown: &AtomicBool,
    decoded: Option<decode::AudioBuffer>,
) -> Result<PreparedTrack> {
    match head_secs {
        Some(secs) => prepare_track_head_only_with_shutdown(
            options,
            path,
            index,
            secs,
            Some(shutdown),
            decoded,
        ),
        None => prepare_track_with_shutdown(options, path, index, Some(shutdown), decoded),
    }
}

/// Decode + head-only stretch for labeling mode: cheap enough to run for
/// every track, unlike `prepare_track`'s full-track stretch. Never sends an
/// Upgrade — the caller gets one Ready-equivalent PreparedTrack and that's it.
pub fn prepare_track_head_only(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
    head_secs: f64,
) -> Result<PreparedTrack> {
    prepare_track_head_only_with_shutdown(options, path, index, head_secs, None, None)
}

fn prepare_track_head_only_with_shutdown(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
    head_secs: f64,
    shutdown: Option<&AtomicBool>,
    decoded: Option<decode::AudioBuffer>,
) -> Result<PreparedTrack> {
    let cached = cache::content_hash(path)
        .ok()
        .and_then(|hash| cache::load(&options.cache_dir, &hash))
        .filter(|entry| !entry.needs_reanalysis);
    let limit = match &cached {
        Some(entry) if entry.sample_rate > 0 => {
            let head_frames = ((head_secs * f64::from(entry.sample_rate)).round() as u64).max(1);
            Some(decode::DecodeLimit::Frames(
                entry.first_downbeat.saturating_add(head_frames),
            ))
        }
        _ => Some(decode::DecodeLimit::Secs(head_secs)),
    };
    let buffer = match decoded {
        Some(mut buffer) => {
            let frames = match limit {
                Some(decode::DecodeLimit::Frames(n)) => n,
                _ => (head_secs * f64::from(buffer.sample_rate)).round() as u64,
            };
            buffer.frames = buffer.frames.min(frames.max(1));
            buffer.samples.truncate(buffer.frames as usize * 2);
            buffer
        }
        None => decode::decode_file_bounded(path, limit, shutdown)?,
    };
    if shutdown.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(Error::Engine("cancelled".into()));
    }
    if buffer.frames == 0 {
        return Err(Error::Engine("empty audio buffer".into()));
    }
    let analysis = match cached {
        Some(entry) => entry,
        None => {
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown");
            cache::provisional(&buffer, file_name)
        }
    };

    let head_frames = ((head_secs * f64::from(buffer.sample_rate)).round() as u64).max(1);
    let start = analysis.first_downbeat.min(buffer.frames - 1);
    let end = start.saturating_add(head_frames).min(buffer.frames);
    let head = decode::AudioBuffer {
        sample_rate: buffer.sample_rate,
        frames: end - start,
        samples: buffer.samples[start as usize * 2..end as usize * 2].to_vec(),
    };

    let mut head_analysis = FirstLivePreparation::from_analysis(&analysis);
    head_analysis.first_downbeat = 0;

    let track = finish_prepare(options, path, index, head, &head_analysis, true, true)?;
    if track.frames == 0 {
        return Err(Error::Engine("empty head window".into()));
    }
    Ok(track)
}

const FIRST_LIVE_HEAD_SECS: f64 = 20.0;

/// How many times the measured preparation rate the bridge allows for. The rate comes from one
/// short preview, and the full preparation shares the device with playback and other work.
const FIRST_LIVE_BRIDGE_TIME_MARGIN: f64 = 2.0;

/// Input frames of a bridge preview that keeps the first track audible until its full buffer is
/// ready, or `None` when the first preview already lasts long enough or no bridge can help.
///
/// Preparation time grows with input length at the rate measured for the first preview. The
/// first preview plays while the full track prepares; a bridge plays while the bridge and then
/// the full track prepare, so it must last for both.
fn first_live_bridge_frames(
    head_frames: u64,
    total_frames: u64,
    head_output_secs: f64,
    head_prepare_secs: f64,
) -> Option<u64> {
    if head_frames == 0 || head_frames >= total_frames {
        return None;
    }
    let prepare_per_frame = FIRST_LIVE_BRIDGE_TIME_MARGIN * head_prepare_secs / head_frames as f64;
    let output_per_frame = head_output_secs / head_frames as f64;
    if !(prepare_per_frame.is_finite() && output_per_frame.is_finite()) || prepare_per_frame < 0.0 {
        return None;
    }
    if prepare_per_frame * total_frames as f64 <= output_per_frame * head_frames as f64 {
        return None;
    }
    if output_per_frame <= prepare_per_frame {
        return None;
    }
    let bridge =
        (prepare_per_frame * total_frames as f64 / (output_per_frame - prepare_per_frame)).ceil();
    (bridge < total_frames as f64).then(|| (bridge as u64).max(head_frames + 1))
}

fn preview_failure(previews: Vec<Weak<Pcm>>) -> FailedAttempt {
    if previews.is_empty() {
        FailedAttempt::BeforeReady
    } else {
        FailedAttempt::AfterPreview(previews)
    }
}

fn prepare_first_live(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
    tx: &SyncSender<LoaderMsg>,
    shutdown: &AtomicBool,
    decoded: Option<decode::AudioBuffer>,
) -> bool {
    prepare_live(options, path, index, shutdown, decoded, |msg| {
        send_msg(tx, msg, shutdown)
    })
}

fn prepare_live(
    options: &EngineOptions,
    path: &Path,
    index: usize,
    shutdown: &AtomicBool,
    decoded: Option<decode::AudioBuffer>,
    mut send: impl FnMut(LoaderMsg) -> bool,
) -> bool {
    let capture_provenance = options.capture_first_live_provenance;
    let mut preview_prepared_sha256 = None;
    let mut early = None;
    let mut previews = Vec::new();
    let mut publish = |head: decode::AudioBuffer, whole: Option<&decode::AudioBuffer>| {
        let (analysis, provisional) =
            cache::get_cached_or_provisional(path, &options.cache_dir, whole.unwrap_or(&head))?;
        let initial = FirstLivePreparation::from_analysis(&analysis);
        let started = std::time::Instant::now();
        let (rate, frames) = (head.sample_rate, head.frames);
        let mut emit = |samples: &[f32], total: usize| {
            if shutdown.load(Ordering::Relaxed) {
                return Err(Error::Engine("cancelled".into()));
            }
            if !previews.is_empty() {
                return Ok(());
            }
            // Start at exactly the same downbeat as the complete preview. Buffer
            // enough beyond it to finish rendering at the measured throughput.
            let first = if initial.first_downbeat < frames {
                (initial.first_downbeat as f64 * position_scale(frames, total as u64)).round()
            } else {
                0.0
            };
            let ready = (samples.len() / 2) as f64;
            let remaining = started.elapsed().as_secs_f64() * (total as f64 - ready) / ready;
            let hz = options.output_sample_rate;
            if ready - first
                <= remaining * FIRST_LIVE_BRIDGE_TIME_MARGIN * f64::from(hz)
                    + declick_frames(hz) as f64
            {
                return Ok(());
            }
            let track = pack_rendered(
                options,
                path,
                index,
                &initial,
                rate,
                frames,
                initial.intro_bpm(),
                true,
                false,
                samples.to_vec(),
                total as u64,
            )?;
            let weak = Arc::downgrade(&track.samples);
            if !send(LoaderMsg::Ready(track, None)) {
                return Err(Error::Engine("cancelled".into()));
            }
            previews.push(weak);
            Ok(())
        };
        let preview = prepare_with_progress(
            options,
            path,
            index,
            head,
            &initial,
            true,
            false,
            if capture_provenance {
                None
            } else {
                Some(&mut emit)
            },
        )?;
        let prepare_secs = started.elapsed().as_secs_f64();
        let output_secs = preview.frames as f64 / f64::from(options.output_sample_rate);
        if capture_provenance {
            preview_prepared_sha256 = Some(hash_track(&preview));
        }
        let pcm = Arc::downgrade(&preview.samples);
        let msg = if previews.is_empty() {
            LoaderMsg::Ready(preview, None)
        } else {
            LoaderMsg::Upgrade(preview, None)
        };
        if !send(msg) {
            return Err(Error::Engine("cancelled".into()));
        }
        previews.push(pcm);
        early = Some((analysis, provisional, prepare_secs, output_secs));
        Ok(())
    };
    let mut published = false;
    let result = match decoded {
        Some(buffer) => Ok(buffer),
        None if capture_provenance => decode::decode_file_bounded(path, None, Some(shutdown)),
        None => decode::decode_with_head(path, shutdown, FIRST_LIVE_HEAD_SECS, &mut |head| {
            publish(head, None)?;
            published = true;
            Ok(())
        }),
    };
    let buffer = match result {
        Ok(b) => b,
        Err(e) => {
            if shutdown.load(Ordering::SeqCst) {
                return false;
            }
            return send(LoaderMsg::Failed {
                index,
                path: path.to_path_buf(),
                message: e.to_string(),
                attempt: preview_failure(previews),
            });
        }
    };
    if shutdown.load(Ordering::SeqCst) {
        return false;
    }
    let decoded_input_sha256 = capture_provenance.then(|| hash_audio(&buffer));
    let input_sample_rate = buffer.sample_rate;
    let input_frames = buffer.frames;
    let head_frames = ((FIRST_LIVE_HEAD_SECS * f64::from(buffer.sample_rate)).round() as u64)
        .min(buffer.frames)
        .max(1);
    let has_preview = head_frames < buffer.frames;
    if has_preview && !published {
        let head = decode::AudioBuffer {
            sample_rate: buffer.sample_rate,
            frames: head_frames,
            samples: buffer.samples[..head_frames as usize * 2].to_vec(),
        };
        if let Err(e) = publish(head, Some(&buffer)) {
            return send(LoaderMsg::Failed {
                index,
                path: path.to_path_buf(),
                message: e.to_string(),
                attempt: preview_failure(previews),
            });
        }
    }
    let mut post_preview_failure = None;
    let (analysis, used_provisional) =
        if let Some((analysis, provisional, prepare_secs, output_secs)) = early {
            let initial_analysis = FirstLivePreparation::from_analysis(&analysis);

            // A recorded replay regenerates exactly the preview and the full track, so a
            // capture keeps those two stages.
            let bridge_frames = (!capture_provenance)
                .then(|| {
                    first_live_bridge_frames(head_frames, buffer.frames, output_secs, prepare_secs)
                })
                .flatten();
            if let Some(bridge_frames) = bridge_frames {
                if shutdown.load(Ordering::SeqCst) {
                    return false;
                }
                let bridge = decode::AudioBuffer {
                    sample_rate: buffer.sample_rate,
                    frames: bridge_frames,
                    samples: buffer.samples[..bridge_frames as usize * 2].to_vec(),
                };
                match finish_prepare(options, path, index, bridge, &initial_analysis, true, false) {
                    Ok(bridge) => {
                        previews.push(Arc::downgrade(&bridge.samples));
                        if !send(LoaderMsg::Upgrade(bridge, None)) {
                            return false;
                        }
                    }
                    Err(e) => warn!("first-live bridge for '{}' failed: {e}", path.display()),
                }
            }
            post_preview_failure = Some(preview_failure(previews));
            (analysis, provisional)
        } else {
            match cache::get_cached_or_provisional(path, &options.cache_dir, &buffer) {
                Ok(value) => value,
                Err(e) => {
                    return send(LoaderMsg::Failed {
                        index,
                        path: path.to_path_buf(),
                        message: e.to_string(),
                        attempt: FailedAttempt::BeforeReady,
                    })
                }
            }
        };
    let initial_analysis = FirstLivePreparation::from_analysis(&analysis);

    if shutdown.load(Ordering::SeqCst) {
        return false;
    }

    let analysis = if used_provisional {
        match cache::get_or_analyze(path, &options.cache_dir, &buffer) {
            Ok(a) => a,
            Err(e) => {
                return send(LoaderMsg::Failed {
                    index,
                    path: path.to_path_buf(),
                    message: e.to_string(),
                    attempt: post_preview_failure
                        .clone()
                        .unwrap_or(FailedAttempt::BeforeReady),
                });
            }
        }
    } else {
        analysis
    };

    if shutdown.load(Ordering::SeqCst) {
        return false;
    }

    let total_frames = buffer.frames;
    let full_analysis = FirstLivePreparation::from_analysis(&analysis);
    let mut check = |_: &[f32], _: usize| {
        if shutdown.load(Ordering::Relaxed) {
            Err(Error::Engine("cancelled".into()))
        } else {
            Ok(())
        }
    };
    let full = match prepare_with_progress(
        options,
        path,
        index,
        buffer,
        &full_analysis,
        false,
        false,
        if capture_provenance {
            None
        } else {
            Some(&mut check)
        },
    ) {
        Ok(t) => t,
        Err(e) => {
            return send(LoaderMsg::Failed {
                index,
                path: path.to_path_buf(),
                message: e.to_string(),
                attempt: post_preview_failure
                    .clone()
                    .unwrap_or(FailedAttempt::BeforeReady),
            });
        }
    };

    let provenance = if let Some(decoded_input_sha256) = decoded_input_sha256 {
        let full_prepared_sha256 = hash_track(&full);
        let recipe = Arc::new(FirstLiveReplayRecipe {
            occurrence_index: index,
            decoded_input_sha256,
            input_sample_rate,
            input_frames,
            preview: initial_analysis,
            full: full_analysis,
            has_preview,
            preview_used_provisional: used_provisional,
        });
        let evidence = FirstLiveReplayEvidence {
            playlist_index: index,
            build_revision: build_revision(),
            decoded_input_sha256,
            preview_prepared_sha256: preview_prepared_sha256.unwrap_or(full_prepared_sha256),
            full_prepared_sha256,
            preparation_sha256: hash_recipe(&recipe),
            preview_used_provisional: used_provisional,
        };
        Some(FirstLiveProvenance { evidence, recipe })
    } else {
        None
    };

    let msg = if head_frames < total_frames {
        LoaderMsg::Upgrade(full, provenance)
    } else {
        LoaderMsg::Ready(full, provenance)
    };
    send(msg)
}

fn hash_f32_samples(hash: &mut Sha256, samples: &[f32]) {
    let mut buf = [0u8; 16384];
    let mut pos = 0usize;
    for &sample in samples {
        buf[pos..pos + 4].copy_from_slice(&sample.to_bits().to_le_bytes());
        pos += 4;
        if pos == buf.len() {
            hash.update(&buf[..]);
            pos = 0;
        }
    }
    if pos > 0 {
        hash.update(&buf[..pos]);
    }
}

fn hash_audio(buffer: &decode::AudioBuffer) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(buffer.sample_rate.to_le_bytes());
    hash.update(buffer.frames.to_le_bytes());
    hash_f32_samples(&mut hash, &buffer.samples);
    hash.finalize().into()
}

fn hash_track(track: &PreparedTrack) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(track.frames.to_le_bytes());
    hash.update(track.first_downbeat_out.to_le_bytes());
    hash.update(track.outro_start_out.to_le_bytes());
    hash.update(track.outro_end_anchored_out.to_le_bytes());
    hash.update(track.intro_bars.to_le_bytes());
    hash.update(track.outro_bars.to_le_bytes());
    hash.update(track.gain_linear.to_bits().to_le_bytes());
    let (pcm, step) = track.samples.raw();
    hash.update(step.to_bits().to_le_bytes());
    let mut buf = Vec::with_capacity(16384);
    for chunk in pcm.chunks(8192) {
        buf.clear();
        buf.extend(chunk.iter().flat_map(|s| s.to_le_bytes()));
        hash.update(&buf);
    }
    hash.finalize().into()
}

fn build_revision() -> [u8; 20] {
    let revision = env!("FUNKOT_REPLAY_BUILD_REVISION");
    if revision.len() != 40 {
        return [0; 20];
    }
    let mut bytes = [0; 20];
    for (i, pair) in revision.as_bytes().chunks(2).enumerate() {
        let Ok(pair) = std::str::from_utf8(pair) else {
            return [0; 20];
        };
        let Ok(value) = u8::from_str_radix(pair, 16) else {
            return [0; 20];
        };
        bytes[i] = value;
    }
    bytes
}

fn hash_recipe(recipe: &FirstLiveReplayRecipe) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(recipe.occurrence_index.to_le_bytes());
    hash.update(recipe.decoded_input_sha256);
    hash.update(recipe.input_sample_rate.to_le_bytes());
    hash.update(recipe.input_frames.to_le_bytes());
    hash.update([
        recipe.has_preview as u8,
        recipe.preview_used_provisional as u8,
    ]);
    for snapshot in [&recipe.preview, &recipe.full] {
        hash.update(snapshot.intro_bpm_bits);
        hash.update(snapshot.first_downbeat.to_le_bytes());
        hash.update(snapshot.outro_start.to_le_bytes());
        hash.update(snapshot.intro_bars.to_le_bytes());
        hash.update(snapshot.outro_bars.to_le_bytes());
        hash.update(snapshot.gain_db_bits);
    }
    hash.finalize().into()
}

fn prepare_first_live_with_analyses(
    options: &EngineOptions,
    path: &Path,
    index: usize,
    buffer: decode::AudioBuffer,
    initial: FirstLivePreparation,
    full_analysis: FirstLivePreparation,
    used_provisional: bool,
) -> Result<PreparedFirstLive> {
    let decoded_input_sha256 = hash_audio(&buffer);
    let input_sample_rate = buffer.sample_rate;
    let input_frames = buffer.frames;
    let head_frames = ((FIRST_LIVE_HEAD_SECS * f64::from(buffer.sample_rate)).round() as u64)
        .min(buffer.frames)
        .max(1);
    let preview = if head_frames < buffer.frames {
        let head = decode::AudioBuffer {
            sample_rate: buffer.sample_rate,
            frames: head_frames,
            samples: buffer.samples[..head_frames as usize * 2].to_vec(),
        };
        Some(finish_prepare(
            options, path, index, head, &initial, true, false,
        )?)
    } else {
        None
    };
    let full = finish_prepare(options, path, index, buffer, &full_analysis, false, false)?;
    let has_preview = preview.is_some();
    let initial_track = preview.unwrap_or_else(|| full.clone());
    let recipe = Arc::new(FirstLiveReplayRecipe {
        occurrence_index: index,
        decoded_input_sha256,
        input_sample_rate,
        input_frames,
        preview: initial,
        full: full_analysis,
        has_preview,
        preview_used_provisional: used_provisional,
    });
    let evidence = FirstLiveReplayEvidence {
        playlist_index: index,
        build_revision: build_revision(),
        decoded_input_sha256,
        preview_prepared_sha256: hash_track(&initial_track),
        full_prepared_sha256: hash_track(&full),
        preparation_sha256: hash_recipe(&recipe),
        preview_used_provisional: used_provisional,
    };
    Ok(PreparedFirstLive {
        initial: initial_track,
        full: has_preview.then_some(full),
        evidence,
        recipe,
    })
}

/// Prepare exactly the staged first-live buffers from the current cache state.
pub fn prepare_first_live_replay(
    options: &EngineOptions,
    path: &Path,
    index: usize,
) -> Result<PreparedFirstLive> {
    let buffer = decode::decode_file(path)?;
    let (analysis, used_provisional) =
        cache::get_cached_or_provisional(path, &options.cache_dir, &buffer)?;
    let initial = FirstLivePreparation::from_analysis(&analysis);
    let full = if used_provisional {
        FirstLivePreparation::from_analysis(&cache::get_or_analyze(
            path,
            &options.cache_dir,
            &buffer,
        )?)
    } else {
        initial.clone()
    };
    prepare_first_live_with_analyses(
        options,
        path,
        index,
        buffer,
        initial,
        full,
        used_provisional,
    )
}

/// Regenerate from an untrusted recorded recipe and require the captured evidence.
pub fn prepare_first_live_replay_from_recorded(
    options: &EngineOptions,
    path: &Path,
    index: usize,
    recipe: &FirstLiveReplayRecipe,
    expected: FirstLiveReplayEvidence,
) -> Result<PreparedFirstLive> {
    if !expected.is_comparable() || expected.build_revision != build_revision() {
        return Err(Error::Engine(
            "first-live replay producer build revision is unavailable or different".into(),
        ));
    }
    recipe.validate()?;
    if recipe.occurrence_index != index || expected.playlist_index != index {
        return Err(Error::Engine(
            "first-live replay occurrence mismatch".into(),
        ));
    }
    let buffer = decode::decode_file(path)?;
    if buffer.sample_rate != recipe.input_sample_rate
        || buffer.frames != recipe.input_frames
        || hash_audio(&buffer) != recipe.decoded_input_sha256
        || recipe.decoded_input_sha256 != expected.decoded_input_sha256
    {
        return Err(Error::Engine("first-live replay input mismatch".into()));
    }
    let prepared = prepare_first_live_with_analyses(
        options,
        path,
        index,
        buffer,
        recipe.preview.clone(),
        recipe.full.clone(),
        recipe.preview_used_provisional,
    )?;
    if prepared.evidence != expected {
        return Err(Error::Engine("first-live replay evidence mismatch".into()));
    }
    Ok(prepared)
}

/// Decode, analyze (cached), stretch, and map markers for one playlist entry.
///
/// Deterministic for a given file + options; safe to call from a thread pool.
pub fn prepare_track(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
) -> Result<PreparedTrack> {
    prepare_track_with_shutdown(options, path, index, None, None)
}

fn prepare_track_with_shutdown(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
    shutdown: Option<&AtomicBool>,
    decoded: Option<decode::AudioBuffer>,
) -> Result<PreparedTrack> {
    let buffer = match decoded {
        Some(buffer) => buffer,
        None => decode::decode_file_bounded(path, None, shutdown)?,
    };
    if shutdown.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(Error::Engine("cancelled".into()));
    }
    let analysis = cache::get_or_analyze(path, &options.cache_dir, &buffer)?;
    if shutdown.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(Error::Engine("cancelled".into()));
    }
    finish_prepare(
        options,
        path,
        index,
        buffer,
        &FirstLivePreparation::from_analysis(&analysis),
        false,
        false,
    )
}

fn finish_prepare(
    options: &EngineOptions,
    path: &std::path::Path,
    index: usize,
    buffer: decode::AudioBuffer,
    analysis: &FirstLivePreparation,
    preview: bool,
    head_only: bool,
) -> Result<PreparedTrack> {
    prepare_with_progress(
        options, path, index, buffer, analysis, preview, head_only, None,
    )
}

type RenderProgress<'a> = &'a mut dyn FnMut(&[f32], usize) -> Result<()>;

#[allow(clippy::too_many_arguments)]
fn prepare_with_progress(
    options: &EngineOptions,
    path: &Path,
    index: usize,
    buffer: decode::AudioBuffer,
    analysis: &FirstLivePreparation,
    preview: bool,
    head_only: bool,
    progress: Option<RenderProgress<'_>>,
) -> Result<PreparedTrack> {
    let intro_bpm = if analysis.intro_bpm().is_finite() && analysis.intro_bpm() > 0.0 {
        analysis.intro_bpm()
    } else {
        crate::NOMINAL_BPM
    };
    let speed = options.target_bpm() / intro_bpm;

    let sample_rate = buffer.sample_rate;
    let in_frames = buffer.frames;

    let rendered = match (options.pitch_mode, progress) {
        (crate::PitchMode::Preserve, Some(progress)) => stretch::stream::render(
            buffer.samples,
            sample_rate,
            options.output_sample_rate,
            speed,
            progress,
        )?,
        _ => stretch::render_track_owned(
            buffer.samples,
            sample_rate,
            options.output_sample_rate,
            speed,
            options.pitch_mode,
        )?,
    };
    let total = (rendered.len() / 2) as u64;
    pack_rendered(
        options,
        path,
        index,
        analysis,
        sample_rate,
        in_frames,
        intro_bpm,
        preview,
        head_only,
        rendered,
        total,
    )
}

#[allow(clippy::too_many_arguments)]
fn pack_rendered(
    options: &EngineOptions,
    path: &Path,
    index: usize,
    analysis: &FirstLivePreparation,
    sample_rate: u32,
    in_frames: u64,
    intro_bpm: f64,
    preview: bool,
    head_only: bool,
    mut rendered: Vec<f32>,
    total: u64,
) -> Result<PreparedTrack> {
    if preview {
        fade_out_tail(
            &mut rendered,
            declick_frames(options.output_sample_rate) as usize,
        );
    }

    let out_frames = (rendered.len() / 2) as u64;
    if out_frames == 0 {
        return Err(Error::Engine("empty prepared audio buffer".into()));
    }
    let scale = position_scale(in_frames, total);
    let bar_frames = options.bar_frames();

    let mapped_fd = if preview && analysis.first_downbeat >= in_frames {
        0
    } else {
        (analysis.first_downbeat as f64 * scale).round() as u64
    };
    let mapped_outro = (analysis.outro_start as f64 * scale).round() as u64;

    let (first_downbeat_out, outro_start_out, outro_end_anchored_out) = if preview {
        let fd = mapped_fd.min(out_frames.saturating_sub(1));
        (fd, out_frames, out_frames)
    } else {
        prepare_output_markers(
            &rendered,
            options.output_sample_rate,
            out_frames,
            analysis.first_downbeat,
            analysis.outro_start,
            intro_bpm,
            sample_rate,
            mapped_fd,
            mapped_outro,
            analysis.outro_bars,
            bar_frames,
        )
    };

    let gain_linear = if options.gain_normalize {
        let g = (10.0f64).powf(analysis.gain_db() / 20.0) as f32;
        if g.is_finite() && g > 0.0 {
            g
        } else {
            1.0
        }
    } else {
        1.0
    };

    Ok(PreparedTrack {
        path: path.to_path_buf(),
        playlist_index: index,
        samples: Arc::new(Pcm::from_f32(&rendered)),
        frames: out_frames,
        first_downbeat_out: first_downbeat_out.min(out_frames.saturating_sub(1)),
        outro_start_out,
        outro_end_anchored_out,
        intro_bars: analysis.intro_bars,
        outro_bars: analysis.outro_bars,
        gain_linear,
        preview,
        head_only,
    })
}

fn fade_out_tail(samples: &mut [f32], tail_frames: usize) {
    let total_frames = samples.len() / 2;
    let tail_frames = tail_frames.min(total_frames);
    let start_frame = total_frames - tail_frames;
    for i in 0..tail_frames {
        let gain = 1.0 - (i as f32 + 1.0) / tail_frames as f32;
        let idx = (start_frame + i) * 2;
        samples[idx] *= gain;
        samples[idx + 1] *= gain;
    }
}

fn declick_frames(sample_rate: u32) -> u64 {
    (HEAD_DECLICK_SECS * f64::from(sample_rate))
        .round()
        .max(2.0) as u64
}

#[inline]
fn hpf_handoff_start(fade_in_end: u64, bar_frames: f64) -> u64 {
    let beat = (bar_frames / f64::from(BEATS_PER_BAR)).round().max(1.0) as u64;
    fade_in_end.saturating_sub(beat.min(fade_in_end))
}

/// Prepare every playlist path, optionally in parallel.
///
/// `jobs == 0` uses the host CPU count. Does not change decode/analysis/stretch
/// results versus sequential [`prepare_track`] — only wall-clock time.
pub fn prepare_tracks_parallel(
    options: &EngineOptions,
    paths: &[PathBuf],
    jobs: usize,
) -> Result<Vec<PreparedTrack>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let jobs = if jobs == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    } else {
        jobs.max(1)
    };
    let jobs = jobs.min(paths.len());
    if jobs == 1 {
        return paths
            .iter()
            .enumerate()
            .map(|(i, p)| prepare_track(options, p, i))
            .collect();
    }

    let results = std::sync::Mutex::new(
        (0..paths.len())
            .map(|_| None::<Result<PreparedTrack>>)
            .collect::<Vec<_>>(),
    );
    let next = AtomicUsize::new(0);
    let opts = options.clone();
    let paths_owned = paths.to_vec();
    thread::scope(|scope| {
        for _ in 0..jobs {
            let opts = &opts;
            let paths = &paths_owned;
            let results = &results;
            let next = &next;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= paths.len() {
                    break;
                }
                let prepared = prepare_track(opts, &paths[i], i);
                if let Some(slot) = results.lock().expect("results").get_mut(i) {
                    *slot = Some(prepared);
                }
            });
        }
    });

    let locked = results
        .into_inner()
        .map_err(|_| Error::Engine("prepare results poisoned".into()))?;
    locked
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| {
                Err(Error::Engine(format!(
                    "missing prepare result for index {i}"
                )))
            })
        })
        .collect()
}

fn phase_search_radius_ms(beat_frames: f64, sample_rate: u32) -> f64 {
    if !(beat_frames.is_finite() && beat_frames > 0.0) || sample_rate == 0 {
        return 45.0;
    }
    let half_beat_ms = beat_frames * 1000.0 / f64::from(sample_rate) * 0.45;
    half_beat_ms.clamp(40.0, 120.0)
}

/// Refine a downbeat on offline-stretched interleaved stereo via kick+hat
/// groove scoring over the sparse intro/outro edge bars around `approx_frame`.
pub fn refine_output_downbeat(
    interleaved_stereo: &[f32],
    sample_rate: u32,
    approx_frame: u64,
    beat_frames: f64,
) -> u64 {
    let radius_ms = phase_search_radius_ms(beat_frames, sample_rate);
    refine_groove_phase(
        interleaved_stereo,
        sample_rate,
        approx_frame,
        beat_frames,
        radius_ms,
    )
}

/// Map analysis markers to the stretched output domain.
///
/// Returns `(first_downbeat_out, outro_intro_grid, outro_end_anchored)`:
/// - Intro downbeat: scaled analysis `first_downbeat`, ±half-beat kick+hat refine
///   on the sparse intro head.
/// - Intro-grid outro: bar count from intro (`legacy_intro_propagated_outro`) —
///   used as the transition trigger so scheduling stays on one bar grid.
/// - End-anchored outro: phase locked on the sparse **outro tail**, then walked
///   back `outro_bars`. May differ from the intro grid by ~0.5–1 beat;
///   [`align_next_entry_with_phase_hypotheses`] selects the better sync.
#[allow(
    clippy::too_many_arguments,
    reason = "public signature used by diagnostics"
)]
pub fn prepare_output_markers(
    interleaved_stereo: &[f32],
    sample_rate: u32,
    out_frames: u64,
    first_downbeat_in: u64,
    outro_start_in: u64,
    intro_bpm: f64,
    sample_rate_in: u32,
    mapped_first_downbeat: u64,
    mapped_outro: u64,
    outro_bars: u32,
    bar_frames: f64,
) -> (u64, u64, u64) {
    let beat_frames = bar_frames / f64::from(BEATS_PER_BAR);
    let first_downbeat_out = refine_output_downbeat(
        interleaved_stereo,
        sample_rate,
        mapped_first_downbeat,
        beat_frames,
    )
    .min(out_frames.saturating_sub(1));

    let end_anchored = derive_outro_start_out(
        interleaved_stereo,
        sample_rate,
        out_frames,
        mapped_outro,
        outro_bars,
        bar_frames,
    )
    .min(out_frames.saturating_sub(1));

    let outro_intro_grid = if outro_start_in > 0 {
        legacy_intro_propagated_outro(
            first_downbeat_in,
            outro_start_in,
            intro_bpm,
            sample_rate_in,
            first_downbeat_out,
            bar_frames,
        )
        .min(out_frames.saturating_sub(1))
    } else {
        end_anchored
    };

    (first_downbeat_out, outro_intro_grid, end_anchored)
}

/// Outro start from the sparse outro-tail phase, walked back `outro_bars`.
///
/// Production ends on a bar. Kick+hat refine runs near the file end (thin
/// arrangement), then the marker is stepped back by the outro length so the
/// transition still triggers at outro start. Falls back to `mapped_outro` when
/// the tail window is unavailable.
pub fn derive_outro_start_out(
    interleaved_stereo: &[f32],
    sample_rate: u32,
    out_frames: u64,
    mapped_outro: u64,
    outro_bars: u32,
    bar_frames: f64,
) -> u64 {
    if out_frames == 0 || !(bar_frames.is_finite() && bar_frames > 0.0) {
        return 0;
    }
    let beat_frames = bar_frames / f64::from(BEATS_PER_BAR);
    let outro_len = bar_to_frames(outro_bars, bar_frames);
    let rough = if mapped_outro > 0 {
        mapped_outro
    } else {
        out_frames.saturating_sub(outro_len)
    };

    let anchor_bars = OUTRO_TAIL_ANCHOR_BARS.min(outro_bars.max(1));
    let anchor_len = bar_to_frames(anchor_bars, bar_frames);
    let bars_to_anchor = outro_bars.saturating_sub(anchor_bars);
    let rough_tail = rough
        .saturating_add(bar_to_frames(bars_to_anchor, bar_frames))
        .min(out_frames.saturating_sub(anchor_len.max(1)));
    let refined_tail =
        refine_output_downbeat(interleaved_stereo, sample_rate, rough_tail, beat_frames)
            .min(out_frames.saturating_sub(1));

    refined_tail
        .saturating_sub(bar_to_frames(bars_to_anchor, bar_frames))
        .min(out_frames.saturating_sub(1))
}

/// Intro-propagated outro on the output bar grid (coarse bar identity).
///
/// Counts bars from analysis `first_downbeat` → `outro_start` at source BPM,
/// then snaps onto `first_downbeat_out` + N target-tempo bars. Used in production
/// so outro transitions share the intro downbeat's bar grid.
pub fn legacy_intro_propagated_outro(
    first_downbeat_in: u64,
    outro_start_in: u64,
    intro_bpm: f64,
    sample_rate_in: u32,
    first_downbeat_out: u64,
    bar_frames: f64,
) -> u64 {
    let bars = bars_between_markers(first_downbeat_in, outro_start_in, intro_bpm, sample_rate_in);
    let grid = first_downbeat_out.saturating_add(bar_to_frames(bars, bar_frames));
    snap_to_bar_grid(first_downbeat_out, grid, bar_frames)
}

fn bars_between_markers(
    first_downbeat: u64,
    outro_start: u64,
    intro_bpm: f64,
    sample_rate: u32,
) -> u32 {
    if outro_start <= first_downbeat
        || !(intro_bpm.is_finite() && intro_bpm > 0.0)
        || sample_rate == 0
    {
        return 0;
    }
    let bar_len = (60.0 / intro_bpm * f64::from(sample_rate) * f64::from(BEATS_PER_BAR)).max(1.0);
    let bars = (outro_start - first_downbeat) as f64 / bar_len;
    if !bars.is_finite() {
        return 0;
    }
    bars.round().clamp(0.0, f64::from(u32::MAX)) as u32
}

fn snap_to_bar_grid(anchor: u64, target: u64, bar_frames: f64) -> u64 {
    if !(bar_frames.is_finite() && bar_frames > 0.0) || target <= anchor {
        return target;
    }
    let delta = target - anchor;
    let bars = (delta as f64 / bar_frames).round().max(0.0);
    anchor.saturating_add((bars * bar_frames).round() as u64)
}

struct Rng {
    state: u64,
}

impl Rng {
    fn from_time() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0xA5A5_A5A5_A5A5_A5A5);
        Self { state: nanos | 1 }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn gen_index(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }
}

fn fisher_yates(order: &mut [usize], rng: &mut Rng) {
    if order.len() < 2 {
        return;
    }
    for i in (1..order.len()).rev() {
        let j = rng.gen_index(i + 1);
        order.swap(i, j);
    }
}

#[cfg(test)]
#[path = "manual_plan_tests.rs"]
mod manual_plan_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::refine_periodic_phase;
    use crate::testutil::synth_track;
    use crate::PitchMode;
    use std::f32::consts::PI;

    fn future_track(index: usize) -> PreparedTrack {
        let mut track = upgrade_test_track("same.wav", 64, 0.25 + index as f32 / 100.0, 1.0, false);
        track.playlist_index = index;
        track
    }

    fn future_engine(indices: &[usize]) -> Engine {
        let mut engine = Engine::from_prepared(
            EngineOptions::default(),
            indices.iter().map(|i| future_track(*i)).collect(),
        )
        .unwrap();
        engine.set_realtime(true);
        engine
    }

    #[test]
    fn realtime_auto_transition_reports_the_final_clamped_entry() {
        let mut active = future_track(0);
        active.frames = 8;
        active.samples = Arc::new(Pcm::from(vec![0.25; 16]));
        active.first_downbeat_out = 0;
        active.outro_start_out = 0;
        active.outro_end_anchored_out = 0;
        active.outro_bars = 0;

        let mut next = future_track(1);
        next.frames = 8;
        next.samples = Arc::new(Pcm::from(vec![0.5; 16]));
        next.first_downbeat_out = 7;
        next.intro_bars = 0;

        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![active, next]).unwrap();
        engine.set_realtime(true);
        let mut audio = [0.0; 2];
        for _ in 0..8 {
            engine.render(&mut audio);
            if engine.poll_events().iter().any(|event| {
                matches!(
                    event,
                    EngineEvent::TransitionStarted {
                        entry_frame_out: 7,
                        ..
                    }
                )
            }) {
                return;
            }
        }
        panic!("realtime transition did not report the final clamped entry");
    }

    #[test]
    fn auto_corrected_entry_requires_a_real_frame_at_the_absolute_main() {
        for frames in [128, 129] {
            let mut engine = phase_test_engine(true, 8, 44_100);
            engine.bar_frames = 2.0;
            let active = engine.active.as_mut().unwrap();
            active.track.frames = 512;
            active.track.samples = Arc::new(Pcm::from(vec![0.25; 1024]));
            active.track.outro_bars = 16;
            active.playhead = 16;
            let next = engine.next_track.as_mut().unwrap();
            next.frames = frames;
            next.samples = Arc::new(Pcm::from(vec![0.5; frames as usize * 2]));
            next.first_downbeat_out = 0;
            next.intro_bars = 64;
            engine.phase_align_ready = Some((16, 95, 0));
            engine.phase_align_rx = None;

            engine.begin_transition(0);

            assert_eq!(engine.transition.as_ref().unwrap().simple, frames == 128);
            assert_eq!(
                engine.active.as_ref().unwrap().playhead,
                if frames == 128 { 96 } else { 95 }
            );
        }
    }

    #[test]
    fn auto_nominal_fallback_discards_the_rejected_nudge() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        engine.bar_frames = 2.0;
        let active = engine.active.as_mut().unwrap();
        active.track.frames = 512;
        active.track.samples = Arc::new(Pcm::from(vec![0.25; 1024]));
        active.track.outro_bars = 8;
        active.playhead = 496;
        let next = engine.next_track.as_mut().unwrap();
        next.frames = 512;
        next.samples = Arc::new(Pcm::from(vec![0.5; 1024]));
        next.first_downbeat_out = 0;
        next.intro_bars = 16;
        engine.phase_align_ready = Some((496, 511, 1));
        engine.phase_align_rx = None;

        engine.begin_transition(0);

        let transition = engine.transition.as_ref().unwrap();
        assert!(!transition.simple);
        assert_eq!(transition.fade_out_end, 16);
        assert_eq!(engine.prev.as_ref().unwrap().playhead, 496);
        assert_eq!(engine.active.as_ref().unwrap().playhead, 0);
    }

    #[test]
    fn first_track_end_marker_still_starts_on_a_real_frame() {
        let mut first = future_track(0);
        first.frames = 8;
        first.samples = Arc::new(Pcm::from(vec![0.5; 16]));
        first.first_downbeat_out = u64::MAX;
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![first]).unwrap();
        assert_eq!(engine.active.as_ref().unwrap().playhead, 7);
        assert!(engine.poll_events().iter().any(|event| matches!(
            event,
            EngineEvent::TrackStarted {
                entry_frame_out: 7,
                ..
            }
        )));
        assert_eq!(engine.render_one_frame(), (0.5, 0.5));
    }

    #[test]
    fn auto_near_end_correction_uses_a_one_frame_simple_fallback() {
        let mut active = future_track(0);
        active.frames = 16;
        active.samples = Arc::new(Pcm::from(vec![0.25; 32]));
        active.first_downbeat_out = 0;
        active.outro_start_out = 0;
        active.outro_end_anchored_out = 0;
        active.outro_bars = 8;

        let mut next = future_track(1);
        next.frames = 8;
        next.samples = Arc::new(Pcm::from(vec![0.5; 16]));
        next.first_downbeat_out = 7;
        next.intro_bars = 16;

        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![active, next]).unwrap();
        engine.active.as_mut().unwrap().playhead = 15;
        engine.phase_align_ready = Some((15, 7, 1));
        engine.phase_align_rx = None;
        engine.poll_events();

        engine.begin_transition(0);

        let transition = engine
            .transition
            .as_ref()
            .expect("simple fallback transition");
        assert!(transition.simple);
        assert_eq!(transition.fade_in_end, 1);
        assert_eq!(transition.fade_out_end, 1);
        assert_eq!(engine.active.as_ref().unwrap().playhead, 7);
        assert_eq!(engine.prev.as_ref().unwrap().playhead, 15);
        assert_eq!(engine.render_one_frame(), (0.5, 0.5));
    }

    #[test]
    fn invalid_manual_correction_keeps_decks_queues_and_events_unchanged() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let active = engine.active.as_mut().unwrap();
        active.track.frames = 16;
        active.track.samples = Arc::new(Pcm::from(vec![0.25; 32]));
        active.playhead = 14;
        let next = engine.next_track.as_mut().unwrap();
        next.frames = 16;
        next.samples = Arc::new(Pcm::from(vec![0.5; 32]));
        next.first_downbeat_out = 0;
        engine.poll_events();

        let mut plan = controlled_manual_plan(&engine, NavAction::TransitionToNext, 14, 0);
        plan.simple = false;
        plan.prev_nudge = 1;
        plan.fade_in_end = 2;
        plan.fade_out_end = 2;
        plan.target_horizon = 2;
        engine.commit_manual_plan(plan);

        assert_eq!(engine.current_index(), Some(0));
        assert_eq!(engine.active.as_ref().unwrap().playhead, 14);
        assert_eq!(engine.next_track.as_ref().unwrap().playlist_index, 1);
        assert!(engine.prev.is_none());
        assert!(engine.transition.is_none());
        assert!(engine.poll_events().is_empty());
    }

    #[test]
    fn manual_simple_plan_clamps_an_end_marker_to_audible_material() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let active = engine.active.as_mut().unwrap();
        active.track.frames = 16;
        active.track.samples = Arc::new(Pcm::from(vec![0.25; 32]));
        active.playhead = 15;
        let next = engine.next_track.as_mut().unwrap();
        next.frames = 8;
        next.samples = Arc::new(Pcm::from(vec![0.5; 16]));
        next.first_downbeat_out = 8;
        engine.poll_events();

        let plan = engine
            .manual_simple_plan(NavAction::TransitionToNext, "end marker")
            .unwrap();
        assert!(plan.simple);
        assert_eq!(plan.entry, 7);
        engine.commit_manual_plan(plan);

        assert!(engine.transition.as_ref().unwrap().simple);
        assert_eq!(engine.render_one_frame(), (0.5, 0.5));
    }

    #[test]
    fn unrepresentable_bar_frame_geometry_is_rejected_at_ingress() {
        for (rate, sample_rate) in [(f64::MAX, 44_100), (f64::MIN_POSITIVE, 44_100), (30.0, 1)] {
            let options = EngineOptions {
                rate,
                output_sample_rate: sample_rate,
                ..EngineOptions::default()
            };
            assert!(Engine::new(options.clone(), Vec::new()).is_err());
            assert!(Engine::from_prepared(options, vec![future_track(0)]).is_err());
        }
    }

    #[test]
    fn from_prepared_rejects_empty_or_mismatched_pcm_before_starting() {
        let mut empty = future_track(0);
        empty.frames = 0;
        empty.samples = Arc::new(Pcm::from(Vec::<f32>::new()));
        assert!(Engine::from_prepared(EngineOptions::default(), vec![empty]).is_err());

        let mut mismatched = future_track(0);
        mismatched.frames = 8;
        mismatched.samples = Arc::new(Pcm::from(vec![0.25; 14]));
        assert!(Engine::from_prepared(EngineOptions::default(), vec![mismatched]).is_err());
    }

    fn future_replacement(tracks: Vec<PreparedTrack>) -> PreparedSourceReplacement {
        let (activate, start) = mpsc::sync_channel::<(EngineOptions, bool)>(1);
        let (tx, rx) = mpsc::sync_channel(1);
        let (permit_tx, permit_rx) = mpsc::sync_channel(3 + HEAD_ONLY_PREFETCH);
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let join = thread::spawn(move || {
            if start.recv().is_ok() {
                prepared_loader_main(tracks, tx, permit_rx, flag);
            }
        });
        PreparedSourceReplacement {
            activate,
            shutdown,
            rx,
            permit_tx,
            join,
        }
    }

    fn wait_future(engine: &mut Engine) {
        for _ in 0..200 {
            engine.drain_loader();
            if engine.ready_ahead() > 0 {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("replacement not delivered");
    }

    #[test]
    fn future_append_after_exhaustion_preserves_audio_and_playhead() {
        let mut engine = future_engine(&[1]);
        engine.render(&mut [0.0; 20]);
        let samples = engine.active.as_ref().unwrap().track.samples.clone();
        let token = engine.begin_future_update().unwrap();
        assert_eq!(token.current_index(), Some(1));
        assert_eq!(token.generation(), 0);
        let retired = engine.commit_future_update(token, future_replacement(vec![future_track(2)]));
        drop(retired);
        assert_eq!(engine.active.as_ref().unwrap().playhead, 10);
        assert!(Arc::ptr_eq(
            &samples,
            &engine.active.as_ref().unwrap().track.samples
        ));
        wait_future(&mut engine);
        engine.render(&mut [0.0; 110]);
        assert_eq!(engine.current_index(), Some(2));
        assert!(engine
            .poll_events()
            .iter()
            .any(|e| matches!(e, EngineEvent::TrackStarted { index: 2, .. })));
    }

    #[test]
    fn future_finished_requires_explicit_resume() {
        let mut engine = future_engine(&[1]);
        engine.render(&mut [0.0; 128]);
        assert!(engine.finished);
        let token = engine.begin_future_update().unwrap();
        drop(engine.commit_future_update(
            token,
            future_replacement(vec![future_track(2), future_track(3)]),
        ));
        wait_future(&mut engine);
        for _ in 0..10 {
            engine.poll_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(engine.render(&mut [0.0; 2]), 0);
        assert_eq!(engine.current_index(), None);
        assert!(engine.resume());
        let mut audio = [0.0; 2];
        assert_eq!(engine.render(&mut audio), 1);
        assert_eq!(audio, [0.0; 2]);
        assert_eq!(engine.current_index(), Some(2));
        wait_future(&mut engine);
        assert_eq!(engine.next_track.as_ref().unwrap().playlist_index, 3);
    }

    #[test]
    fn finished_resume_declick_waits_for_audio_and_preserves_time_and_chunks() {
        for sample_rate in [44_100, 48_000] {
            let span = declick_frames(sample_rate) as usize;
            let frames = span + 19;
            let mut track = upgrade_test_track("resume.wav", frames + 3, 0.0, 0.75, false);
            track.playlist_index = 2;
            track.first_downbeat_out = 3;
            track.samples = Arc::new(
                (0..frames + 3)
                    .flat_map(|i| {
                        let phase = i as f32 * 0.03;
                        [0.4 + 0.1 * phase.sin(), -0.3 + 0.1 * phase.cos()]
                    })
                    .collect(),
            );
            let reference: Vec<_> = track.samples.to_vec()[6..]
                .iter()
                .map(|x| x * track.gain_linear)
                .collect();
            let options = EngineOptions {
                output_sample_rate: sample_rate,
                ..EngineOptions::default()
            };
            let mut fresh = Engine::from_prepared(options.clone(), vec![track.clone()]).unwrap();
            assert!(fresh.resume());
            let mut first = [0.0; 2];
            assert_eq!(fresh.render(&mut first), 1);
            assert_eq!(first.as_slice(), &reference[..2]);

            let mut outputs = Vec::new();
            for chunk in [1, 17, 4096] {
                let mut engine =
                    Engine::from_prepared(options.clone(), vec![future_track(1)]).unwrap();
                engine.render(&mut [0.0; 128]);
                assert!(engine.finished);
                engine.poll_events();
                let (ready, rx) = mpsc::sync_channel(1);
                engine.loader_rx = rx;
                engine.loader_exhausted = false;
                assert!(engine.resume());
                for _ in 0..3 {
                    let mut silence = [1.0; 32];
                    assert_eq!(engine.render(&mut silence), 16);
                    assert_eq!(silence, [0.0; 32]);
                }
                ready.send(LoaderMsg::Ready(track.clone(), None)).unwrap();
                let mut output = Vec::new();
                while output.len() < reference.len() {
                    assert!(engine.resume());
                    let want = chunk.min((reference.len() - output.len()) / 2);
                    let mut audio = vec![0.0; want * 2];
                    assert_eq!(engine.render(&mut audio), want);
                    output.extend(audio);
                }
                let starts: Vec<_> = engine
                    .poll_events()
                    .into_iter()
                    .filter_map(|e| {
                        if let EngineEvent::TrackStarted { index, .. } = e {
                            Some(index)
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(starts, vec![2]);
                assert_eq!(&output[..2], &[0.0; 2]);
                assert_eq!(&output[(span - 1) * 2..], &reference[(span - 1) * 2..]);
                for channel in 0..2 {
                    let raw_step = reference
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|f| f[channel])
                        .collect::<Vec<_>>()
                        .windows(2)
                        .map(|w| (w[1] - w[0]).abs())
                        .fold(0.0f32, f32::max);
                    let peak = reference.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
                    let bound = raw_step + peak / (span - 1) as f32;
                    let step = output
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|f| f[channel])
                        .collect::<Vec<_>>()
                        .windows(2)
                        .map(|w| (w[1] - w[0]).abs())
                        .fold(0.0f32, f32::max);
                    assert!(step <= bound + f32::EPSILON);
                    assert!(reference[channel].abs() > bound);
                }
                outputs.push(output);
            }
            assert!(outputs.windows(2).all(|w| w[0] == w[1]));
        }
    }

    #[test]
    fn finished_resume_short_track_wait_and_final_frame_keep_the_ramp() {
        let mut engine = future_engine(&[1]);
        engine.render(&mut [0.0; 128]);
        let (ready, rx) = mpsc::sync_channel(1);
        engine.loader_rx = rx;
        engine.loader_exhausted = false;
        let short = upgrade_test_track("short.wav", 4, 0.5, 1.0, false);
        ready.send(LoaderMsg::Ready(short.clone(), None)).unwrap();
        assert!(engine.resume());
        let mut first = [0.0; 8];
        assert_eq!(engine.render(&mut first), 4);
        assert_eq!(first[0], 0.0);
        assert!(first[6] > 0.0 && first[6] < 0.5);
        let mut silence = [1.0; 4];
        assert_eq!(engine.render(&mut silence), 2);
        assert_eq!(silence, [0.0; 4]);
        ready.send(LoaderMsg::Ready(short, None)).unwrap();
        engine.poll_events();
        ready.send(LoaderMsg::Exhausted).unwrap();
        let mut second = [0.0; 8];
        assert_eq!(engine.render(&mut second), 4);
        assert_eq!(second, first);
        assert!(engine.finished);
        assert!(engine.resume_fade.is_none());
        assert!(engine.resume());
        engine.stop();
        assert!(engine.resume_fade.is_none());
        assert!(!engine.resume());
    }

    #[test]
    fn future_commit_retires_prepared_preparing_and_old_messages_and_permits() {
        for late in [
            LoaderMsg::Ready(future_track(3), None),
            LoaderMsg::Failed {
                index: 3,
                path: "same.wav".into(),
                message: "old failure".into(),
                attempt: FailedAttempt::BeforeReady,
            },
            LoaderMsg::Exhausted,
        ] {
            let mut engine = future_engine(&[1, 2]);
            let (old_tx, old_rx) = mpsc::sync_channel(1);
            engine.loader_rx = old_rx;
            let (old_permits, old_permit_rx) = mpsc::sync_channel(8);
            engine.permit_tx = Some(old_permits);
            engine.head_queue.push_back(future_track(4));
            let token = engine.begin_future_update().unwrap();
            let retired =
                engine.commit_future_update(token, future_replacement(vec![future_track(5)]));
            old_tx.try_send(late).unwrap();
            engine.release_permit();
            assert!(old_permit_rx.try_recv().is_err());
            wait_future(&mut engine);
            assert_eq!(engine.next_track.as_ref().unwrap().playlist_index, 5);
            assert!(engine.head_queue.is_empty());
            assert!(!engine
                .poll_events()
                .iter()
                .any(|e| matches!(e, EngineEvent::TrackFailed { .. })));
            drop(retired);
            assert!(old_tx
                .try_send(LoaderMsg::Ready(future_track(3), None))
                .is_err());
        }
    }

    #[test]
    fn future_abort_keeps_old_runway_after_audio_passes_end() {
        let mut engine = future_engine(&[1, 2]);
        let (old_tx, old_rx) = mpsc::sync_channel(1);
        engine.loader_rx = old_rx;
        let token = engine.begin_future_update().unwrap();
        old_tx.try_send(LoaderMsg::Exhausted).unwrap();
        engine.render(&mut [0.0; 200]);
        assert_eq!(engine.current_index(), Some(1));
        assert_eq!(engine.ready_ahead(), 1);
        assert!(!engine.finished);
        engine.abort_future_update(token);
        engine.render(&mut [0.0; 2]);
        assert_eq!(engine.current_index(), Some(2));
    }

    #[test]
    fn future_busy_refusal_is_atomic_and_preview_upgrade_is_protected() {
        let mut engine = future_engine(&[1, 2]);
        engine.active.as_mut().unwrap().track.preview = true;
        assert_eq!(
            engine.begin_future_update().unwrap_err(),
            FutureUpdateBusy::PreviewUpgrade
        );
        assert_eq!(engine.current_index(), Some(1));
        assert_eq!(engine.ready_ahead(), 1);
        assert!(engine.future_fence.is_none());
        engine.active.as_mut().unwrap().track.preview = false;
        engine.manual_action = Some(NavAction::TransitionToNext);
        assert_eq!(
            engine.begin_future_update().unwrap_err(),
            FutureUpdateBusy::Navigation
        );
        engine.manual_action = None;
        engine.active.as_mut().unwrap().playhead = 64;
        assert_eq!(
            engine.begin_future_update().unwrap_err(),
            FutureUpdateBusy::NoRunway
        );
        engine.active.as_mut().unwrap().track.head_only = true;
        let token = engine.begin_future_update().unwrap();
        assert_eq!(
            engine.begin_future_update().unwrap_err(),
            FutureUpdateBusy::UpdateInProgress
        );
        engine.abort_future_update(token);
    }

    #[test]
    fn future_same_path_upgrade_matches_occurrence_and_failure_reports_index() {
        let mut engine = future_engine(&[1, 2]);
        engine.apply_upgrade(future_track(2), None);
        assert_eq!(engine.current_index(), Some(1));
        let (tx, rx) = mpsc::sync_channel(1);
        engine.loader_rx = rx;
        tx.try_send(LoaderMsg::Failed {
            index: 3,
            path: "same.wav".into(),
            message: "bad".into(),
            attempt: FailedAttempt::BeforeReady,
        })
        .unwrap();
        engine.drain_loader();
        let token = engine.begin_future_update().unwrap();
        drop(engine.commit_future_update(token, future_replacement(vec![future_track(4)])));
        assert!(engine
            .poll_events()
            .iter()
            .any(|e| matches!(e, EngineEvent::TrackFailed { index: 3, .. })));
    }

    #[test]
    fn future_queued_navigation_refuses_without_losing_the_command() {
        let mut engine = future_engine(&[1, 2]);
        engine
            .nav_sender()
            .try_send(NavAction::JumpToNextIntro)
            .unwrap();
        assert_eq!(
            engine.begin_future_update().unwrap_err(),
            FutureUpdateBusy::Navigation
        );
        assert_eq!(engine.current_index(), Some(1));
        assert_eq!(engine.ready_ahead(), 1);
        engine.render(&mut [0.0; 2]);
        assert_eq!(engine.current_index(), Some(2));
    }

    #[test]
    fn future_navigation_during_fence_is_retained_on_abort_and_discarded_on_commit() {
        for commit in [false, true] {
            let mut engine = future_engine(&[1, 2]);
            let nav = engine.nav_sender();
            let token = engine.begin_future_update().unwrap();
            nav.try_send(NavAction::JumpToNextIntro).unwrap();
            engine.request_nav(NavAction::JumpToNextIntro);
            for _ in 0..NAV_QUEUE_CAP {
                nav.try_send(NavAction::JumpToNextIntro).unwrap();
            }
            engine.request_nav(NavAction::JumpToNextIntro);
            engine.render(&mut [0.0; 2]);
            assert_eq!(engine.current_index(), Some(1));
            if commit {
                drop(engine.commit_future_update(token, future_replacement(vec![future_track(3)])));
                wait_future(&mut engine);
                engine.render(&mut [0.0; 2]);
                assert_eq!(engine.current_index(), Some(1));
                nav.try_send(NavAction::JumpToNextIntro).unwrap();
                engine.render(&mut [0.0; 2]);
                assert_eq!(engine.current_index(), Some(3));
            } else {
                engine.abort_future_update(token);
                engine.render(&mut [0.0; 2]);
                assert_eq!(engine.current_index(), Some(2));
            }
        }
    }

    #[test]
    fn future_fence_keeps_a_prepared_old_track_silent_between_tracks() {
        for commit in [false, true] {
            let mut engine = future_engine(&[1, 2]);
            engine.poll_events();
            engine.retire_active();
            let token = engine.begin_future_update().unwrap();
            assert_eq!(token.current_index(), None);
            let mut audio = [1.0; 8];
            assert_eq!(engine.render(&mut audio), 4);
            assert_eq!(audio, [0.0; 8]);
            assert_eq!(
                engine.current_index(),
                None,
                "the old prepared track must not start under the fence"
            );
            assert!(engine.poll_events().is_empty());
            if commit {
                drop(engine.commit_future_update(token, future_replacement(vec![future_track(3)])));
                wait_future(&mut engine);
                engine.render(&mut [0.0; 2]);
                assert_eq!(engine.current_index(), Some(3));
            } else {
                engine.abort_future_update(token);
                engine.render(&mut [0.0; 2]);
                assert_eq!(engine.current_index(), Some(2));
            }
        }
    }

    #[test]
    fn future_parked_source_is_not_consumed_before_commit_and_nav_sender_survives() {
        struct Empty(Arc<AtomicUsize>);
        impl TrackSource for Empty {
            fn next(&mut self) -> Option<(usize, PathBuf)> {
                self.0.fetch_add(1, Ordering::SeqCst);
                None
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let replacement = PreparedSourceReplacement::new(Box::new(Empty(calls.clone()))).unwrap();
        let mut engine = future_engine(&[1, 2]);
        let nav = engine.nav_sender();
        let token = engine.begin_future_update().unwrap();
        engine.render(&mut [0.0; 8]);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(engine.commit_future_update(token, replacement));
        for _ in 0..200 {
            engine.drain_loader();
            if engine.loader_exhausted {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(engine.loader_exhausted);
        assert!(nav.try_send(NavAction::RestartCurrent).is_ok());
    }

    fn phase_test_track(index: usize, intro_bars: u32, outro_at: u64) -> PreparedTrack {
        let frames = 512u64;
        PreparedTrack {
            path: PathBuf::from(format!("phase-{index}.wav")),
            playlist_index: index,
            samples: Arc::new((0..frames * 2).map(|i| (i % 17) as f32 / 32.0).collect()),
            frames,
            first_downbeat_out: 0,
            outro_start_out: outro_at,
            outro_end_anchored_out: outro_at,
            intro_bars,
            outro_bars: 8,
            gain_linear: 1.0,
            preview: false,
            head_only: false,
        }
    }

    fn phase_test_engine(realtime: bool, intro_bars: u32, sample_rate: u32) -> Engine {
        let options = EngineOptions {
            output_sample_rate: sample_rate,
            loop_playlist: false,
            ..EngineOptions::default()
        };
        let mut engine = Engine::from_prepared(
            options,
            vec![
                phase_test_track(0, 8, 16),
                phase_test_track(1, intro_bars, 16),
            ],
        )
        .expect("prepared phase engine");
        engine.set_realtime(realtime);
        engine.active.as_mut().expect("active").playhead = 16;
        engine.phase_align_ready = None;
        engine.phase_align_rx = None;
        engine
    }

    fn upgrade_test_track(
        path: &str,
        frames: usize,
        sample: f32,
        gain: f32,
        preview: bool,
    ) -> PreparedTrack {
        PreparedTrack {
            path: PathBuf::from(path),
            playlist_index: 0,
            samples: Arc::new(Pcm::from(vec![sample; frames * 2])),
            frames: frames as u64,
            first_downbeat_out: 0,
            outro_start_out: frames as u64,
            outro_end_anchored_out: frames as u64,
            intro_bars: 0,
            outro_bars: 0,
            gain_linear: gain,
            preview,
            head_only: false,
        }
    }

    #[test]
    fn hpf_handoff_weights_follow_one_beat_and_clamp_to_short_fade() {
        for (bar_frames, expected_span) in [
            (48_000.0 * 60.0 / 198.0 * 4.0, 14_545u64),
            (44_100.0 * 60.0 / 180.0 * 4.0, 14_700u64),
        ] {
            let end = 100_000u64;
            let start = hpf_handoff_start(end, bar_frames);
            let span = end - start;
            assert_eq!(span, expected_span);
            assert_eq!(fade_in_gain(0, span), 0.0);
            assert_eq!(fade_in_gain(span - 1, span), 1.0);
            let weights: Vec<_> = (0..span).map(|i| fade_in_gain(i, span)).collect();
            assert!(weights.windows(2).all(|pair| pair[0] <= pair[1]));
            for &w in &[
                weights[0],
                weights[span as usize / 2],
                *weights.last().unwrap(),
            ] {
                assert_eq!(w + (1.0 - w), 1.0);
            }

            let short_start = hpf_handoff_start(2, bar_frames);
            assert_eq!(short_start, 0);
            assert_eq!(fade_in_gain(0, 2), 0.0);
            assert_eq!(fade_in_gain(1, 2), 1.0);
        }
    }

    #[test]
    fn simple_transition_keeps_raw_mix_bit_exact() {
        let sr = 48_000;
        let mut engine = phase_test_engine(false, 8, sr);
        let prev = upgrade_test_track("simple-prev.wav", 32, 0.25, 1.0, false);
        let active = upgrade_test_track("simple-active.wav", 32, -0.5, 1.0, false);
        engine.prev = Some(Deck {
            track: prev,
            playhead: 0,
            highpass_enabled: true,
            filter: StereoHighPass::new(sr, 300.0),
            upgrade_fade: None,
        });
        engine.active = Some(Deck {
            track: active,
            playhead: 0,
            highpass_enabled: true,
            filter: StereoHighPass::new(sr, 300.0),
            upgrade_fade: None,
        });
        engine.transition = Some(ActiveTransition {
            frames_into: 3,
            fade_in_end: 8,
            handoff_start: 0,
            fade_out_start: 8,
            fade_out_end: 16,
            simple: true,
        });

        let (l, r) = engine.render_one_frame();
        let expected = 0.25 + -0.5 * fade_in_gain(3, 8);
        assert_eq!((l, r), (expected, expected));
        assert!(!engine.prev.as_ref().unwrap().highpass_enabled);
        assert!(!engine.active.as_ref().unwrap().highpass_enabled);
    }

    #[test]
    fn realtime_final_failure_of_first_preview_does_not_release_its_active_permit() {
        let mut preview = upgrade_test_track("first-preview-permit.wav", 3, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        engine.set_realtime(true);

        let (messages, receiver) = mpsc::sync_channel(1);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;
        let (permits, permit_receiver) = mpsc::sync_channel(1);
        engine.permit_tx = Some(permits);

        assert_eq!(engine.render(&mut [0.0; 2]), 1);
        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();
        assert_eq!(engine.render(&mut [0.0; 2]), 1);

        assert!(
            permit_receiver.try_recv().is_err(),
            "the failed full stretch shares the active preview permit"
        );
        assert!(engine.poll_events().iter().any(|event| matches!(
            event,
            EngineEvent::TrackFailed { index, path, .. }
                if *index == preview.playlist_index && path == &preview.path
        )));
    }

    #[test]
    fn realtime_final_failure_of_first_preview_advances_to_later_ready_head() {
        let mut preview = upgrade_test_track("first-preview-eof.wav", 3, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut future = upgrade_test_track("later-ready.wav", 8, 0.5, 1.0, false);
        future.playlist_index = 8;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        engine.set_realtime(true);

        let (messages, receiver) = mpsc::sync_channel(1);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;

        let mut first = [0.0; 2];
        assert_eq!(engine.render(&mut first), 1);
        assert_eq!(first, [0.25; 2]);
        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();

        let mut middle = [0.0; 2];
        assert_eq!(engine.render(&mut middle), 1);
        assert_eq!(middle, [0.25; 2]);
        messages
            .send(LoaderMsg::Ready(future.clone(), None))
            .unwrap();

        let mut tail = [0.0; 2];
        assert_eq!(engine.render(&mut tail), 1);
        assert_eq!(
            tail, [0.25; 2],
            "the admitted preview remains audible through EOF"
        );

        let mut after_preview = [0.0; 2];
        assert_eq!(engine.render(&mut after_preview), 1);
        assert_eq!(
            after_preview, [0.5; 2],
            "preview EOF advances to the later Ready without waiting for a disconnected loader"
        );
        assert_eq!(engine.current_index(), Some(future.playlist_index));
        assert!(
            !engine.loader_exhausted,
            "the later Ready leaves the loader connection live"
        );
        let events = engine.poll_events();
        assert!(events.iter().any(|event| matches!(
            event,
            EngineEvent::TrackFailed { index, path, .. }
                if *index == preview.playlist_index && path == &preview.path
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            EngineEvent::TrackStarted { index, path, .. }
                if *index == future.playlist_index && path == &future.path
        )));
    }

    #[test]
    fn revoked_queued_preview_then_final_failure_releases_only_one_permit() {
        let mut preview = upgrade_test_track("revoked-preview.wav", 32, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![]).unwrap();
        let (messages, receiver) = mpsc::sync_channel(1);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;
        let (permits, permit_receiver) = mpsc::sync_channel(2);
        engine.permit_tx = Some(permits);

        messages
            .send(LoaderMsg::Ready(preview.clone(), None))
            .unwrap();
        engine.poll_events();
        assert_eq!(engine.ready_ahead(), 1);
        assert_eq!(engine.revoke_next(), Some(preview.path.clone()));

        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();
        engine.poll_events();

        assert_eq!(permit_receiver.try_recv(), Ok(()));
        assert!(
            permit_receiver.try_recv().is_err(),
            "revoke_next already returned the preview attempt permit"
        );
    }

    #[test]
    fn duplicate_full_upgrade_keeps_the_first_full_pcm_and_preview_fade() {
        let mut preview = upgrade_test_track("duplicate-upgrade.wav", 32, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut first_full = upgrade_test_track("duplicate-upgrade.wav", 32, 0.5, 1.0, false);
        first_full.playlist_index = 7;
        let mut duplicate_full = upgrade_test_track("duplicate-upgrade.wav", 32, 0.75, 1.0, false);
        duplicate_full.playlist_index = 7;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        let (messages, receiver) = mpsc::sync_channel(1);
        engine.loader_rx = receiver;
        messages
            .send(LoaderMsg::Upgrade(first_full.clone(), None))
            .unwrap();
        engine.drain_loader();

        let first_samples = engine.active.as_ref().unwrap().track.samples.clone();
        let first_fade_samples = engine
            .active
            .as_ref()
            .unwrap()
            .upgrade_fade
            .as_ref()
            .expect("first upgrade creates a fade")
            .track
            .samples
            .clone();
        assert!(Arc::ptr_eq(&first_samples, &first_full.samples));
        assert!(Arc::ptr_eq(&first_fade_samples, &preview.samples));

        messages
            .send(LoaderMsg::Upgrade(duplicate_full.clone(), None))
            .unwrap();
        engine.drain_loader();
        let active = engine.active.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(&active.track.samples, &first_full.samples),
            "a duplicate full upgrade must not replace the adopted PCM"
        );
        assert!(
            Arc::ptr_eq(
                &active
                    .upgrade_fade
                    .as_ref()
                    .expect("first fade remains active")
                    .track
                    .samples,
                &preview.samples,
            ),
            "a duplicate full upgrade must not replace the retained preview fade"
        );
    }

    #[test]
    fn upgrade_rejects_head_only_and_preview_payloads() {
        // Head-only target; a preview no longer than the target; a longer but head-only payload.
        for (head_only, incoming_preview, incoming_frames, incoming_head_only) in [
            (true, false, 32, false),
            (false, true, 32, false),
            (false, true, 64, true),
        ] {
            let mut preview = upgrade_test_track("guarded-upgrade.wav", 32, 0.25, 1.0, true);
            preview.playlist_index = 7;
            preview.head_only = head_only;
            let mut incoming = upgrade_test_track(
                "guarded-upgrade.wav",
                incoming_frames,
                0.5,
                1.0,
                incoming_preview,
            );
            incoming.playlist_index = 7;
            incoming.head_only = incoming_head_only;
            let mut engine =
                Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
            let (messages, receiver) = mpsc::sync_channel(1);
            engine.loader_rx = receiver;
            messages.send(LoaderMsg::Upgrade(incoming, None)).unwrap();
            engine.drain_loader();

            let active = engine.active.as_ref().unwrap();
            assert!(Arc::ptr_eq(&active.track.samples, &preview.samples));
            assert!(active.upgrade_fade.is_none());
        }
    }

    #[test]
    fn upgrade_ignores_wrong_occurrence_identity() {
        for incoming in [
            {
                let mut track = upgrade_test_track("same-path.wav", 32, 0.5, 1.0, false);
                track.playlist_index = 8;
                track
            },
            {
                let mut track = upgrade_test_track("other-path.wav", 32, 0.5, 1.0, false);
                track.playlist_index = 7;
                track
            },
        ] {
            let mut preview = upgrade_test_track("same-path.wav", 32, 0.25, 1.0, true);
            preview.playlist_index = 7;
            let mut engine =
                Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
            let (messages, receiver) = mpsc::sync_channel(1);
            engine.loader_rx = receiver;
            messages.send(LoaderMsg::Upgrade(incoming, None)).unwrap();
            engine.drain_loader();

            let active = engine.active.as_ref().unwrap();
            assert!(Arc::ptr_eq(&active.track.samples, &preview.samples));
            assert!(active.upgrade_fade.is_none());
        }
    }

    #[test]
    fn late_upgrade_after_final_preview_failure_does_not_revive_the_terminal_occurrence() {
        let mut preview = upgrade_test_track("failed-upgrade.wav", 32, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut late_full = upgrade_test_track("failed-upgrade.wav", 32, 0.5, 1.0, false);
        late_full.playlist_index = 7;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        let (messages, receiver) = mpsc::sync_channel(1);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;

        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();
        engine.drain_loader();
        messages.send(LoaderMsg::Upgrade(late_full, None)).unwrap();
        engine.drain_loader();

        let active = engine.active.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(&active.track.samples, &preview.samples),
            "a final failure makes its preview terminal for later Upgrade messages"
        );
        assert!(active.upgrade_fade.is_none());
    }

    #[test]
    fn queued_terminal_preview_retires_when_started_at_eof() {
        let mut preview = upgrade_test_track("queued-terminal.wav", 2, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![]).unwrap();
        engine.set_realtime(true);
        let (messages, receiver) = mpsc::sync_channel(2);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;

        messages
            .send(LoaderMsg::Ready(preview.clone(), None))
            .unwrap();
        engine.drain_loader();
        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();
        engine.drain_loader();

        let queued = engine.take_next().expect("queued preview");
        engine.start_first(queued);
        let mut audible = [0.0; 4];
        assert_eq!(engine.render(&mut audible), 2);
        assert_eq!(audible, [0.25; 4]);
        let mut after_eof = [1.0; 2];
        assert_eq!(engine.render(&mut after_eof), 1);
        assert_eq!(after_eof, [0.0; 2]);
        assert!(!engine.is_finished());
        assert!(engine.active.is_none());
        assert!(Arc::ptr_eq(
            &engine
                .last_track
                .as_ref()
                .expect("terminal history")
                .samples,
            &preview.samples,
        ));
    }

    #[test]
    fn terminal_preview_eof_keeps_live_loader_render_contract_until_later_ready() {
        for realtime in [false, true] {
            for initial_frames in [2usize, 4] {
                let mut preview =
                    upgrade_test_track("terminal-gap-preview.wav", 2, 0.25, 1.0, true);
                preview.playlist_index = 7;
                let mut later = upgrade_test_track("terminal-gap-later.wav", 8, 0.5, 1.0, false);
                later.playlist_index = 8;
                let mut engine = Engine::from_prepared(EngineOptions::default(), vec![]).unwrap();
                engine.set_realtime(realtime);
                let (messages, receiver) = mpsc::sync_channel(2);
                engine.loader_rx = receiver;
                engine.loader_exhausted = false;

                messages
                    .send(LoaderMsg::Ready(preview.clone(), None))
                    .unwrap();
                messages
                    .send(LoaderMsg::Failed {
                        index: preview.playlist_index,
                        path: preview.path.clone(),
                        message: "final stretch failed".into(),
                        attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(
                            &preview.samples,
                        )]),
                    })
                    .unwrap();
                assert!(engine.poll_events().iter().any(|event| matches!(
                    event,
                    EngineEvent::TrackFailed { index, path, .. }
                        if *index == preview.playlist_index && path == &preview.path
                )));

                let before_initial_frame = engine.render_frame();
                let mut initial = vec![1.0; initial_frames * 2];
                assert_eq!(engine.render(&mut initial), initial_frames);
                assert_eq!(&initial[..4], &[0.25; 4]);
                assert!(initial[4..].iter().all(|sample| *sample == 0.0));
                assert!(!engine.is_finished());
                assert_eq!(
                    engine.render_frame(),
                    before_initial_frame + initial_frames as u64
                );

                let before_gap_frame = engine.render_frame();
                let mut gap = [1.0; 4];
                assert_eq!(
                    engine.render(&mut gap),
                    2,
                    "a live source must honor the full render request after terminal preview EOF (realtime={realtime}, initial_frames={initial_frames})",
                );
                assert_eq!(gap, [0.0; 4]);
                assert!(!engine.is_finished());
                assert_eq!(engine.render_frame(), before_gap_frame + 2);

                messages
                    .send(LoaderMsg::Ready(later.clone(), None))
                    .unwrap();
                let mut resumed = [0.0; 4];
                assert_eq!(engine.render(&mut resumed), 2);
                assert_eq!(engine.current_index(), Some(later.playlist_index));
                assert!(resumed.iter().any(|sample| *sample != 0.0));

                messages.send(LoaderMsg::Exhausted).unwrap();
                let mut tail = [1.0; 32];
                let tail_frames = engine.render(&mut tail);
                assert!(tail_frames > 0 && tail_frames < 16);
                assert!(engine.is_finished());
                assert_eq!(engine.render(&mut [1.0; 2]), 0);
            }
        }
    }

    #[test]
    fn terminal_preview_survives_source_commit_and_previous_jump() {
        let mut preview = upgrade_test_track("committed-terminal.wav", 2, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut late_full = upgrade_test_track("committed-terminal.wav", 16, 0.5, 1.0, false);
        late_full.playlist_index = 7;
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![]).unwrap();
        engine.set_realtime(true);
        let (messages, receiver) = mpsc::sync_channel(2);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;

        messages
            .send(LoaderMsg::Ready(preview.clone(), None))
            .unwrap();
        engine.drain_loader();
        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();
        engine.drain_loader();
        let queued = engine.take_next().expect("queued preview");
        engine.start_first(queued);
        assert_eq!(engine.render(&mut [0.0; 4]), 2);
        assert_eq!(engine.render(&mut [0.0; 2]), 1);
        assert!(!engine.is_finished());
        assert!(engine.active.is_none());

        let token = engine
            .begin_future_update()
            .expect("terminal preview no longer blocks source commit");
        drop(engine.commit_future_update(token, future_replacement(vec![future_track(9)])));
        wait_future(&mut engine);
        assert_eq!(engine.render(&mut [0.0; 2]), 1);
        assert_eq!(engine.current_index(), Some(9));

        engine.request_nav(NavAction::JumpToPrevIntro);
        assert_eq!(engine.current_index(), Some(preview.playlist_index));
        engine.apply_upgrade(late_full, None);
        let active = engine.active.as_ref().expect("previous preview restarted");
        assert!(Arc::ptr_eq(&active.track.samples, &preview.samples));
        assert!(active.upgrade_fade.is_none());
    }

    #[test]
    fn ordinary_same_occurrence_failure_releases_its_own_permit_after_preview_terminal() {
        let mut preview = upgrade_test_track("reused-occurrence.wav", 8, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        let (messages, receiver) = mpsc::sync_channel(2);
        engine.loader_rx = receiver;
        let (permits, permit_receiver) = mpsc::sync_channel(1);
        engine.permit_tx = Some(permits);

        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "final stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![Arc::downgrade(&preview.samples)]),
            })
            .unwrap();
        engine.drain_loader();
        assert!(permit_receiver.try_recv().is_err());

        messages
            .send(LoaderMsg::Failed {
                index: preview.playlist_index,
                path: preview.path.clone(),
                message: "later ordinary prepare failed".into(),
                attempt: FailedAttempt::BeforeReady,
            })
            .unwrap();
        engine.drain_loader();
        assert_eq!(permit_receiver.try_recv(), Ok(()));
        assert!(permit_receiver.try_recv().is_err());
    }

    #[test]
    fn preview_end_before_upgrade_does_not_arm_the_outro_transition() {
        // R4: the first-track preview runs out before its full decode and before the
        // second track is ready. The preview's end is not the track's outro, so the
        // transition must still wait for the full track's outro (#246).
        let preview = upgrade_test_track("first.wav", 64, 0.25, 1.0, true);
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![preview]).unwrap();
        engine.set_realtime(true);
        engine.bar_frames = 100.0;
        let (tx, rx) = mpsc::sync_channel(2);
        engine.loader_rx = rx;
        engine.loader_exhausted = false;
        let mut buffer = vec![0.0; 256];
        engine.render(&mut buffer);
        assert!(engine.render_diagnostics().preview_wait_frames > 0);

        let mut full = upgrade_test_track("first.wav", 4_000, 0.5, 1.0, false);
        full.outro_start_out = 3_000;
        full.outro_bars = 8;
        tx.send(LoaderMsg::Upgrade(full, None)).unwrap();
        engine.render(&mut buffer);
        let mut next = upgrade_test_track("second.wav", 4_000, 0.5, 1.0, false);
        next.playlist_index = 1;
        next.intro_bars = 8;
        tx.send(LoaderMsg::Ready(next, None)).unwrap();

        let mut seen = Vec::new();
        for _ in 0..64 {
            if !engine
                .active
                .as_ref()
                .is_some_and(|deck| deck.track.playlist_index == 0 && deck.playhead + 128 < 3_000)
            {
                break;
            }
            let before = engine.active.as_ref().map_or(0, |deck| deck.playhead);
            engine.render(&mut buffer);
            for event in engine.poll_events() {
                seen.push(format!("{event:?}"));
                assert!(!matches!(event, EngineEvent::TransitionStarted { .. }),
                    "transition started after playhead {before}, before the outro at 3000: {seen:?}");
            }
        }
        assert!(
            engine
                .active
                .as_ref()
                .is_some_and(|deck| deck.playhead + 128 >= 3_000),
            "the full track played up to its outro"
        );
    }

    #[test]
    fn first_live_bridge_covers_the_full_preparation_measured_on_the_r4() {
        // R4, 1.0.0: 20 s of a 6:27 track (44.1 kHz) prepared in about 1 s into 18.2 s of
        // output; the full track then took about 20 s, so the preview ran out (#217).
        let head = 882_000;
        let total = 17_084_207;
        let bridge = first_live_bridge_frames(head, total, 18.18, 1.0).expect("bridge needed");
        let prepare_per_frame = FIRST_LIVE_BRIDGE_TIME_MARGIN * 1.0 / head as f64;
        let output_per_frame = 18.18 / head as f64;
        assert!(bridge > head && bridge < total);
        assert!(
            output_per_frame * bridge as f64 >= prepare_per_frame * (bridge + total) as f64,
            "the bridge lasts while it and the full track prepare at the margin rate"
        );
        assert!(
            output_per_frame * ((bridge - 1) as f64)
                < prepare_per_frame * (bridge - 1 + total) as f64,
            "the bridge is no longer than that"
        );

        assert_eq!(
            first_live_bridge_frames(head, total, 18.18, 0.02),
            None,
            "a desktop-speed preparation finishes within the first preview"
        );
        assert_eq!(
            first_live_bridge_frames(head, head, 18.18, 1.0),
            None,
            "no preview, no bridge"
        );
        assert_eq!(
            first_live_bridge_frames(head, total, 18.18, 10.0),
            None,
            "preparation slower than playback cannot be bridged"
        );
        assert_eq!(
            first_live_bridge_frames(head, head + 10, 18.18, 9.0),
            None,
            "a bridge as long as the track is the full track"
        );
        assert_eq!(first_live_bridge_frames(head, total, f64::NAN, 1.0), None);
    }

    #[test]
    fn bridge_preview_replaces_the_preview_and_still_awaits_the_full_track() {
        let mut preview = upgrade_test_track("bridged.wav", 32, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut bridge = upgrade_test_track("bridged.wav", 64, 0.5, 1.0, true);
        bridge.playlist_index = 7;
        let mut full = upgrade_test_track("bridged.wav", 128, 0.75, 1.0, false);
        full.playlist_index = 7;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        let (messages, receiver) = mpsc::sync_channel(4);
        engine.loader_rx = receiver;

        messages
            .send(LoaderMsg::Upgrade(bridge.clone(), None))
            .unwrap();
        messages
            .send(LoaderMsg::Upgrade(preview.clone(), None))
            .unwrap();
        engine.drain_loader();
        let active = engine.active.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(&active.track.samples, &bridge.samples),
            "a longer preview of the same occurrence is adopted; a shorter one is not"
        );
        assert!(Arc::ptr_eq(
            &active
                .upgrade_fade
                .as_ref()
                .expect("bridge fades in")
                .track
                .samples,
            &preview.samples
        ));
        assert!(active.track.awaits_upgrade());
        assert!(!engine.is_first_live_full_ready());

        messages
            .send(LoaderMsg::Upgrade(full.clone(), None))
            .unwrap();
        messages
            .send(LoaderMsg::Upgrade(bridge.clone(), None))
            .unwrap();
        engine.drain_loader();
        let active = engine.active.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(&active.track.samples, &full.samples),
            "the full track replaces the bridge, and a late bridge cannot replace it"
        );
        assert!(engine.is_first_live_full_ready());
        assert_eq!(engine.render_diagnostics().preview_upgrades, 2);
    }

    #[test]
    fn failure_after_a_bridge_ends_the_bridged_deck_at_its_eof() {
        let mut preview = upgrade_test_track("bridge-failure.wav", 32, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut bridge = upgrade_test_track("bridge-failure.wav", 64, 0.5, 1.0, true);
        bridge.playlist_index = 7;
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![preview.clone()]).unwrap();
        engine.set_realtime(true);
        let (messages, receiver) = mpsc::sync_channel(4);
        engine.loader_rx = receiver;
        engine.loader_exhausted = false;
        messages
            .send(LoaderMsg::Upgrade(bridge.clone(), None))
            .unwrap();
        messages
            .send(LoaderMsg::Failed {
                index: 7,
                path: bridge.path.clone(),
                message: "full stretch failed".into(),
                attempt: FailedAttempt::AfterPreview(vec![
                    Arc::downgrade(&preview.samples),
                    Arc::downgrade(&bridge.samples),
                ]),
            })
            .unwrap();
        engine.drain_loader();
        assert!(engine.target_failed(&engine.active.as_ref().unwrap().track.samples));

        let mut buffer = vec![0.0; 256];
        engine.render(&mut buffer);
        assert!(
            engine.active.is_none(),
            "the failed bridge ends at EOF instead of waiting"
        );
        assert!(
            buffer[..64 * 2].iter().any(|s| *s != 0.0),
            "the bridge itself still plays"
        );
    }

    #[test]
    fn render_diagnostics_counts_realtime_preview_wait_frames_until_upgrade() {
        let preview = upgrade_test_track("preview.wav", 2, 0.25, 1.0, true);
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![preview]).unwrap();
        engine.set_realtime(true);
        let (tx, rx) = mpsc::sync_channel(1);
        engine.loader_rx = rx;
        engine.loader_exhausted = false;

        assert_eq!(engine.render(&mut [0.0; 4]), 2);
        let mut waiting = [1.0; 6];
        assert_eq!(engine.render(&mut waiting), 3);
        assert_eq!(waiting, [0.0; 6]);
        assert_eq!(engine.render_diagnostics().preview_wait_frames, 3);

        tx.send(LoaderMsg::Upgrade(
            upgrade_test_track("preview.wav", 600, 0.5, 1.0, false),
            None,
        ))
        .unwrap();
        let mut resumed = [0.0; 1024];
        assert_eq!(engine.render(&mut resumed), 512);
        assert_eq!(engine.render_diagnostics().preview_wait_frames, 3);
        assert!(resumed.iter().any(|sample| *sample != 0.0));
    }

    #[test]
    fn render_diagnostics_records_only_active_preview_to_full_upgrade() {
        let mut preview = upgrade_test_track("same.wav", 8, 0.25, 1.0, true);
        preview.playlist_index = 7;
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![preview]).unwrap();
        engine.active.as_mut().unwrap().playhead = 3;

        let mut full = upgrade_test_track("same.wav", 20, 0.5, 1.0, false);
        full.playlist_index = 7;
        engine.apply_upgrade(full.clone(), None);
        assert_eq!(
            engine.render_diagnostics(),
            RenderDiagnostics {
                preview_wait_frames: 0,
                preview_upgrades: 1,
                last_preview_upgrade: Some(PreviewUpgrade {
                    playlist_index: 7,
                    playhead: 3,
                    preview_frames: 8,
                    render_frame: 0,
                    evidence: None,
                }),
            }
        );

        engine.apply_upgrade(full.clone(), None);
        let mut wrong_occurrence = full.clone();
        wrong_occurrence.playlist_index = 8;
        engine.apply_upgrade(wrong_occurrence, None);
        assert_eq!(engine.render_diagnostics().preview_upgrades, 1);

        let mut next_preview = upgrade_test_track("next.wav", 8, 0.25, 1.0, true);
        next_preview.playlist_index = 9;
        engine.next_track = Some(next_preview);
        let mut next_full = upgrade_test_track("next.wav", 20, 0.5, 1.0, false);
        next_full.playlist_index = 9;
        engine.apply_upgrade(next_full, None);
        assert_eq!(engine.render_diagnostics().preview_upgrades, 1);
    }

    fn replay_stage(preview: PreparedTrack, full: Option<PreparedTrack>) -> PreparedFirstLive {
        let snapshot = FirstLivePreparation {
            intro_bpm_bits: 180.0f64.to_bits().to_le_bytes(),
            first_downbeat: 0,
            outro_start: 1,
            intro_bars: 1,
            outro_bars: 1,
            gain_db_bits: 0.0f64.to_bits().to_le_bytes(),
        };
        let recipe = Arc::new(FirstLiveReplayRecipe {
            occurrence_index: preview.playlist_index,
            decoded_input_sha256: [3; 32],
            input_sample_rate: 48_000,
            input_frames: 64,
            preview: snapshot.clone(),
            full: snapshot,
            has_preview: full.is_some(),
            preview_used_provisional: true,
        });
        let evidence = FirstLiveReplayEvidence {
            playlist_index: preview.playlist_index,
            build_revision: [0; 20],
            decoded_input_sha256: [3; 32],
            preview_prepared_sha256: hash_track(&preview),
            full_prepared_sha256: full
                .as_ref()
                .map_or_else(|| hash_track(&preview), hash_track),
            preparation_sha256: hash_recipe(&recipe),
            preview_used_provisional: true,
        };
        PreparedFirstLive {
            initial: preview,
            full,
            evidence,
            recipe,
        }
    }

    #[test]
    fn first_live_replay_defers_ready_event_and_adopts_at_exact_engine_frame() {
        let preview = upgrade_test_track("replay.wav", 2, 0.25, 1.0, true);
        let full = upgrade_test_track("replay.wav", 64, 0.5, 1.0, false);
        let mut engine = Engine::from_prepared_first_live(
            EngineOptions::default(),
            replay_stage(preview, Some(full)),
            vec![],
            FirstLiveReplaySchedule {
                ready_at_render_frame: 3,
                upgrade_at_render_frame: Some(7),
                upgrade_adoption: Some(FirstLiveReplayUpgradeAdoption::Active),
            },
        )
        .unwrap();
        let mut before_ready = [1.0; 12];
        assert_eq!(engine.render(&mut before_ready[..4]), 2);
        assert_eq!(before_ready[..4], [0.0; 4]);
        assert!(engine.poll_events().is_empty());
        assert_eq!(engine.render(&mut before_ready[4..6]), 1);
        assert!(engine.first_live_replay_observation().is_none());
        let mut after_ready = [0.0; 10];
        assert_eq!(engine.render(&mut after_ready), 5);
        assert_eq!(engine.render_frame(), 8);
        let upgrade = engine
            .render_diagnostics()
            .last_preview_upgrade
            .expect("upgrade");
        assert_eq!(upgrade.render_frame, 7);
        assert_eq!(upgrade.playhead, 2);
        assert!(upgrade.evidence.is_some());
        assert_eq!(
            engine
                .first_live_replay_observation()
                .map(|o| o.ready_at_render_frame),
            Some(3)
        );
        assert!(engine
            .poll_events()
            .iter()
            .any(|event| matches!(event, EngineEvent::TrackStarted { .. })));
    }

    #[test]
    fn first_live_replay_rejects_a_fake_upgrade_for_a_single_track() {
        let single = upgrade_test_track("single.wav", 32, 0.5, 1.0, false);
        let error = match Engine::from_prepared_first_live(
            EngineOptions::default(),
            replay_stage(single, None),
            vec![],
            FirstLiveReplaySchedule {
                ready_at_render_frame: 0,
                upgrade_at_render_frame: Some(0),
                upgrade_adoption: Some(FirstLiveReplayUpgradeAdoption::Active),
            },
        ) {
            Ok(_) => panic!("single first-live preparation accepted an upgrade"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("cannot schedule"));
    }

    #[test]
    fn queued_preview_upgrade_retains_producer_observation_without_active_fade() {
        let preview = upgrade_test_track("queued.wav", 8, 0.25, 1.0, true);
        let full = upgrade_test_track("queued.wav", 32, 0.5, 1.0, false);
        let staged = replay_stage(preview, Some(full));
        let PreparedFirstLive {
            initial,
            full,
            evidence,
            recipe,
        } = staged;
        let mut engine = Engine::from_prepared(EngineOptions::default(), vec![initial]).unwrap();
        let queued = engine.active.take().unwrap().track;
        engine.next_track = Some(queued);
        engine.first_live_ready_frame = None;
        engine.apply_upgrade(
            full.unwrap(),
            Some(FirstLiveProvenance { evidence, recipe }),
        );
        assert_eq!(engine.render_diagnostics().preview_upgrades, 0);
        assert!(engine.render_diagnostics().last_preview_upgrade.is_none());
        let queued = engine.take_next().unwrap();
        engine.start_first(queued);
        let observation = engine
            .first_live_replay_observation()
            .expect("queued observation");
        assert_eq!(observation.queued_upgrade_at_render_frame, Some(0));
        assert_eq!(observation.ready_at_render_frame, 0);
    }

    #[test]
    fn same_frame_queued_replay_uses_full_pcm_without_an_active_upgrade_fade() {
        let preview = upgrade_test_track("same-frame.wav", 8, 0.25, 1.0, true);
        let full = upgrade_test_track("same-frame.wav", 32, 0.5, 1.0, false);
        let mut engine = Engine::from_prepared_first_live(
            EngineOptions::default(),
            replay_stage(preview, Some(full)),
            vec![],
            FirstLiveReplaySchedule {
                ready_at_render_frame: 3,
                upgrade_at_render_frame: Some(3),
                upgrade_adoption: Some(FirstLiveReplayUpgradeAdoption::Queued),
            },
        )
        .unwrap();
        assert_eq!(engine.render(&mut [0.0; 6]), 3);
        assert_eq!(engine.render_diagnostics().preview_upgrades, 0);
        assert!(engine.first_live_replay_observation().is_none());
        let mut output = [0.0; 2];
        assert_eq!(engine.render(&mut output), 1);
        assert_eq!(output, [0.5; 2]);
        assert_eq!(
            engine
                .first_live_replay_observation()
                .unwrap()
                .queued_upgrade_at_render_frame,
            Some(3)
        );
    }

    #[test]
    fn scheduled_first_live_output_does_not_depend_on_chunks_crossing_readiness() {
        fn replay(
            chunks: &[usize],
            adoption: FirstLiveReplayUpgradeAdoption,
            at: u64,
        ) -> (Vec<f32>, RenderDiagnostics) {
            let preview = upgrade_test_track("chunks.wav", 2, 0.25, 1.0, true);
            let full = upgrade_test_track("chunks.wav", 128, 0.5, 1.0, false);
            let mut engine = Engine::from_prepared_first_live(
                EngineOptions::default(),
                replay_stage(preview, Some(full)),
                vec![],
                FirstLiveReplaySchedule {
                    ready_at_render_frame: 3,
                    upgrade_at_render_frame: Some(at),
                    upgrade_adoption: Some(adoption),
                },
            )
            .unwrap();
            let mut output = Vec::new();
            for chunk in chunks.iter().cycle() {
                let frames = (*chunk).min(32 - output.len() / 2);
                let mut buffer = vec![9.0; frames * 2];
                assert_eq!(
                    engine.render(&mut buffer),
                    frames,
                    "unfinished replay must fill the callback"
                );
                output.extend(buffer);
                if output.len() == 64 {
                    break;
                }
            }
            assert_eq!(engine.render_frame(), 32);
            assert_eq!(
                engine
                    .first_live_replay_observation()
                    .unwrap()
                    .ready_at_render_frame,
                3
            );
            (output, engine.render_diagnostics())
        }
        for (adoption, at) in [
            (FirstLiveReplayUpgradeAdoption::Active, 7),
            (FirstLiveReplayUpgradeAdoption::Active, 3),
            (FirstLiveReplayUpgradeAdoption::Queued, 3),
        ] {
            let expected = replay(&[1], adoption, at);
            assert_eq!(replay(&[1024], adoption, at), expected);
            assert_eq!(replay(&[5, 7, 2, 11], adoption, at), expected);
            assert_eq!(&expected.0[..6], &[0.0; 6]);
            if adoption == FirstLiveReplayUpgradeAdoption::Active {
                assert_eq!(expected.1.last_preview_upgrade.unwrap().render_frame, at);
                assert_eq!(expected.1.preview_wait_frames, if at == 7 { 2 } else { 0 });
            }
        }
        assert_eq!(
            replay(&[1024], FirstLiveReplayUpgradeAdoption::Queued, 3).0[6],
            0.5
        );
        assert_eq!(
            replay(&[1024], FirstLiveReplayUpgradeAdoption::Active, 3).0[6],
            0.25
        );
    }

    #[test]
    fn missing_first_live_upgrade_waits_without_blocking_and_stop_ends_it() {
        let preview = upgrade_test_track("missing.wav", 2, 0.25, 1.0, true);
        let full = upgrade_test_track("missing.wav", 32, 0.5, 1.0, false);
        let mut engine = Engine::from_prepared_first_live(
            EngineOptions::default(),
            replay_stage(preview, Some(full)),
            vec![],
            FirstLiveReplaySchedule {
                ready_at_render_frame: 0,
                upgrade_at_render_frame: None,
                upgrade_adoption: None,
            },
        )
        .unwrap();
        let mut output = [9.0; 20];
        assert_eq!(engine.render(&mut output), 10);
        assert_eq!(engine.render_diagnostics().preview_wait_frames, 8);
        assert!(!engine.is_finished());
        assert!(engine.first_live_replay_observation().is_none());
        engine.stop();
        assert_eq!(engine.render(&mut output), 0);
    }

    #[test]
    fn queued_first_live_upgrade_requires_the_actual_ready_boundary() {
        for at in [2, 4] {
            let preview = upgrade_test_track("queue-order.wav", 2, 0.25, 1.0, true);
            let full = upgrade_test_track("queue-order.wav", 32, 0.5, 1.0, false);
            assert!(Engine::from_prepared_first_live(
                EngineOptions::default(),
                replay_stage(preview, Some(full)),
                vec![],
                FirstLiveReplaySchedule {
                    ready_at_render_frame: 3,
                    upgrade_at_render_frame: Some(at),
                    upgrade_adoption: Some(FirstLiveReplayUpgradeAdoption::Queued)
                }
            )
            .is_err());
        }
    }

    #[test]
    fn first_live_recipe_json_preserves_float_bits_and_rejects_nonfinite_input() {
        let preview = upgrade_test_track("recipe.wav", 8, 0.25, 1.0, true);
        let full = upgrade_test_track("recipe.wav", 32, 0.5, 1.0, false);
        let mut staged = replay_stage(preview, Some(full));
        let recipe = Arc::make_mut(&mut staged.recipe);
        recipe.preview.intro_bpm_bits = 179.993_761_483_271_03f64.to_bits().to_le_bytes();
        recipe.full.gain_db_bits = (-0.003_762_913_499_987_125f64).to_bits().to_le_bytes();
        let json = serde_json::to_vec(&*staged.recipe).unwrap();
        let imported = FirstLiveReplayRecipe::from_recorded_json(&json).unwrap();
        assert_eq!(
            imported.preview.intro_bpm_bits,
            staged.recipe.preview.intro_bpm_bits
        );
        assert_eq!(imported.full.gain_db_bits, staged.recipe.full.gain_db_bits);

        let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        value["preview"]["intro_bpm_bits"] = serde_json::json!([0, 0, 0, 0, 0, 0, 248, 127]);
        assert!(
            FirstLiveReplayRecipe::from_recorded_json(&serde_json::to_vec(&value).unwrap())
                .is_err()
        );
    }

    #[test]
    fn recorded_first_live_rejects_missing_clean_producer_before_reading_input() {
        let preview = upgrade_test_track("unknown.wav", 2, 0.25, 1.0, true);
        let full = upgrade_test_track("unknown.wav", 32, 0.5, 1.0, false);
        let staged = replay_stage(preview, Some(full));
        let error = match prepare_first_live_replay_from_recorded(
            &EngineOptions::default(),
            Path::new("not-read.wav"),
            0,
            &staged.recipe,
            staged.evidence,
        ) {
            Ok(_) => panic!("unknown producer became comparable"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("producer build revision"));
    }

    #[test]
    fn admitted_pcm_supplies_both_preview_and_full_without_reopening_a_decoder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admitted.wav");
        std::fs::write(&path, b"identity only, not decodable").unwrap();
        let pcm = crate::testutil::synth_track(180.0, 8, 8, 8, 8_000);
        let options = EngineOptions {
            output_sample_rate: 8_000,
            cache_dir: dir.path().join("cache"),
            ..Default::default()
        };
        cache::fill_missing(&path, &options.cache_dir, &pcm).unwrap();
        let (tx, rx) = mpsc::sync_channel(3);
        assert!(prepare_first_live(
            &options,
            &path,
            0,
            &tx,
            &AtomicBool::new(false),
            Some(pcm)
        ));
        assert!(matches!(rx.try_recv(), Ok(LoaderMsg::Ready(track, _)) if track.preview));
        assert!(
            matches!(rx.try_iter().last(), Some(LoaderMsg::Upgrade(track, _)) if !track.preview)
        );
    }

    #[test]
    fn forward_loader_admits_next_while_first_preview_is_still_queued() {
        struct Pair(PathBuf, mpsc::Sender<usize>, usize);
        impl TrackSource for Pair {
            fn next(&mut self) -> Option<(usize, PathBuf)> {
                let index = self.2;
                self.2 += 1;
                self.1.send(index).unwrap();
                (index < 2).then(|| (index, self.0.clone()))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pair.wav");
        let pcm = crate::testutil::synth_track(180.0, 8, 32, 8, 8_000);
        crate::testutil::write_wav(&path, &pcm).unwrap();
        let options = EngineOptions {
            output_sample_rate: 8_000,
            cache_dir: dir.path().join("cache"),
            capture_first_live_provenance: false,
            ..Default::default()
        };
        cache::fill_missing(&path, &options.cache_dir, &pcm).unwrap();
        let (admit, seen) = mpsc::channel();
        let engine = Engine::new_forward_only(options, Box::new(Pair(path, admit, 0))).unwrap();
        // The one-message queue remains full until both requests are observed.
        // A serial producer would block trying to send the first upgrade.
        for index in 0..2 {
            assert_eq!(seen.recv_timeout(Duration::from_secs(10)).unwrap(), index);
        }
        assert!(
            matches!(engine.loader_rx.try_recv(), Ok(LoaderMsg::Ready(t, None))
            if t.playlist_index == 0 && t.preview)
        );
        assert!(seen.try_recv().is_err());
    }

    #[test]
    fn repeated_track_extensions_follow_their_own_pcm() {
        let active = upgrade_test_track("repeat.wav", 32, 0.25, 1.0, true);
        let next = upgrade_test_track("repeat.wav", 32, 0.5, 1.0, true);
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![active.clone(), next.clone()])
                .unwrap();
        engine.next_track.as_mut().unwrap().intro_bars = 8;
        assert!(!engine.auto_entry_ready());
        let full = upgrade_test_track("repeat.wav", 128, 0.75, 1.0, false);
        engine.apply_matching_upgrade(
            full.clone(),
            None,
            Some(Arc::downgrade(&next.samples)),
            false,
        );
        assert!(Arc::ptr_eq(
            &engine.active.as_ref().unwrap().track.samples,
            &active.samples
        ));
        assert!(Arc::ptr_eq(
            &engine.next_track.as_ref().unwrap().samples,
            &full.samples
        ));
        assert!(engine.auto_entry_ready());
        engine.next_track = Some(upgrade_test_track("repeat.wav", 32, 0.1, 1.0, true));
        engine.apply_matching_upgrade(full, None, Some(Arc::downgrade(&next.samples)), false);
        assert!(engine.next_track.as_ref().unwrap().preview);
    }

    #[test]
    fn a_track_waiting_behind_the_next_one_receives_its_extension() {
        let tracks = vec![
            upgrade_test_track("first.wav", 32, 0.25, 1.0, false),
            upgrade_test_track("next.wav", 32, 0.5, 1.0, false),
        ];
        let mut engine = Engine::from_prepared(EngineOptions::default(), tracks).unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        engine.loader_rx = rx;
        let preview = upgrade_test_track("later.wav", 32, 0.1, 1.0, true);
        let previous = Arc::downgrade(&preview.samples);
        let full = upgrade_test_track("later.wav", 128, 0.75, 1.0, false);
        tx.send(LoaderMsg::Ready(preview, None)).unwrap();
        tx.send(LoaderMsg::Extend {
            previous,
            track: full.clone(),
            first: false,
        })
        .unwrap();
        engine.drain_loader();
        engine.take_next().unwrap();
        let later = engine.take_next().expect("the later track is kept");
        assert!(Arc::ptr_eq(&later.samples, &full.samples));
    }

    #[test]
    fn skipping_a_preview_completes_startup_on_the_successor_upgrade() {
        let active = upgrade_test_track("repeat.wav", 32, 0.25, 1.0, true);
        let next = upgrade_test_track("repeat.wav", 32, 0.5, 1.0, true);
        let mut engine =
            Engine::from_prepared(EngineOptions::default(), vec![active.clone(), next.clone()])
                .unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        engine.loader_rx = rx;
        engine.loader_exhausted = false;
        let successor = engine.take_next().unwrap();
        engine.start_first(successor);
        for (previous, first) in [(&active, true), (&next, false)] {
            tx.send(LoaderMsg::Extend {
                previous: Arc::downgrade(&previous.samples),
                track: upgrade_test_track("repeat.wav", 128, 0.75, 1.0, false),
                first,
            })
            .unwrap();
            engine.drain_loader();
            assert_eq!(engine.is_first_live_full_ready(), !first);
        }
    }

    #[test]
    fn next_render_publishes_playable_intro_before_complete_pcm() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("next.wav");
        let buffer = crate::testutil::synth_track(180.0, 8, 32, 8, 8_000);
        crate::testutil::write_wav(&path, &buffer).unwrap();
        let options = EngineOptions {
            output_sample_rate: 8_000,
            cache_dir: dir.path().join("cache"),
            capture_first_live_provenance: false,
            ..Default::default()
        };
        let (tx, rx) = mpsc::sync_channel(16);
        assert!(stream_next(
            &options,
            &path,
            1,
            &tx,
            &AtomicBool::new(false),
            Some(buffer)
        ));
        let LoaderMsg::Ready(mut track, None) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(track.preview && track.frames > track.first_downbeat_out);
        for msg in rx.try_iter() {
            let LoaderMsg::Extend {
                previous,
                track: longer,
                first: false,
            } = msg
            else {
                panic!()
            };
            assert!(Arc::ptr_eq(&previous.upgrade().unwrap(), &track.samples));
            assert!(longer.frames > track.frames);
            assert_eq!(longer.first_downbeat_out, track.first_downbeat_out);
            track = longer;
        }
        assert!(!track.preview);
    }

    #[test]
    fn streamed_preview_failure_covers_every_published_buffer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stream.wav");
        let buffer = crate::testutil::synth_track(180.0, 8, 8, 8, 8_000);
        crate::testutil::write_wav(&path, &buffer).unwrap();
        let cache_dir = directory.path().join("blocked");
        std::fs::write(&cache_dir, b"file").unwrap();
        let options = EngineOptions {
            output_sample_rate: 8_000,
            capture_first_live_provenance: false,
            cache_dir,
            ..Default::default()
        };
        let (tx, rx) = mpsc::sync_channel(4);
        assert!(prepare_first_live(
            &options,
            &path,
            0,
            &tx,
            &AtomicBool::new(false),
            None
        ));
        let messages: Vec<_> = rx.try_iter().collect();
        let [LoaderMsg::Ready(prefix, None), LoaderMsg::Upgrade(head, None), .., LoaderMsg::Failed {
            attempt: FailedAttempt::AfterPreview(sent),
            ..
        }] = &messages[..]
        else {
            panic!("missing streamed prefix, head or failure")
        };
        assert!(prefix.preview && head.preview && prefix.frames < head.frames);
        assert_eq!(prefix.first_downbeat_out, head.first_downbeat_out);
        assert_eq!(sent.len(), messages.len() - 1);
        for (msg, weak) in messages.iter().zip(sent) {
            let (LoaderMsg::Ready(track, _) | LoaderMsg::Upgrade(track, _)) = msg else {
                panic!()
            };
            assert!(Arc::ptr_eq(&weak.upgrade().unwrap(), &track.samples));
        }
    }

    #[test]
    fn prepare_first_live_reports_preview_permit_transfer_only_after_ready() {
        for (name, bars, transferred) in [("before-ready", 1, false), ("after-preview", 8, true)] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!("{name}.wav"));
            let buffer = crate::testutil::synth_track(180.0, bars, bars, bars, 8_000);
            crate::testutil::write_wav(&path, &buffer).unwrap();
            let cache_file = directory.path().join("cache-is-a-file");
            std::fs::write(&cache_file, b"not a directory").unwrap();
            let options = EngineOptions {
                output_sample_rate: 8_000,
                rate: 1.0,
                cache_dir: cache_file,
                loop_playlist: false,
                ..EngineOptions::default()
            };
            let (sender, receiver) = mpsc::sync_channel(2);
            assert!(prepare_first_live(
                &options,
                &path,
                0,
                &sender,
                &AtomicBool::new(false),
                None
            ));

            let messages: Vec<_> = receiver.try_iter().collect();
            match (transferred, messages.as_slice()) {
                (
                    false,
                    [LoaderMsg::Failed {
                        attempt: FailedAttempt::BeforeReady,
                        ..
                    }],
                ) => {}
                (
                    true,
                    [LoaderMsg::Ready(preview, None), LoaderMsg::Failed {
                        attempt: FailedAttempt::AfterPreview(failed_previews),
                        ..
                    }],
                ) => {
                    assert!(preview.preview);
                    let [failed_preview] = failed_previews.as_slice() else {
                        panic!("one preview was sent, {} reported", failed_previews.len());
                    };
                    let failed_preview = failed_preview
                        .upgrade()
                        .expect("sent preview remains alive");
                    assert!(Arc::ptr_eq(&failed_preview, &preview.samples));
                }
                (_, other) => panic!(
                    "unexpected first-live producer messages for {name}: {}",
                    other.len()
                ),
            }
        }
    }

    #[test]
    fn recorded_first_live_recreates_the_actual_production_buffers() {
        for (name, bars, has_preview) in [("staged", 8, true), ("cached-single", 4, false)] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!("{name}.wav"));
            let buffer = crate::testutil::synth_track(180.0, bars, bars, bars, 8_000);
            crate::testutil::write_wav(&path, &buffer).unwrap();
            let options = EngineOptions {
                output_sample_rate: 8_000,
                rate: 1.07,
                cache_dir: directory.path().join("cache"),
                loop_playlist: false,
                ..EngineOptions::default()
            };
            if !has_preview {
                let decoded = decode::decode_file(&path).unwrap();
                let mut labels = cache::provisional(&decoded, "cached-single.wav");
                labels.needs_reanalysis = false;
                labels.intro_bars_manual = true;
                labels.outro_bars_manual = true;
                labels.intro_bpm = 179.993_761_483_271_03;
                labels.gain_db = -0.003_762_913_499_987_125;
                cache::store(
                    &options.cache_dir,
                    &cache::content_hash(&path).unwrap(),
                    &labels,
                )
                .unwrap();
            }
            let (sender, receiver) = mpsc::sync_channel(2);
            assert!(prepare_first_live(
                &options,
                &path,
                0,
                &sender,
                &AtomicBool::new(false),
                None
            ));
            let (initial, full, provenance) = match receiver.try_recv().unwrap() {
                LoaderMsg::Ready(initial, Some(provenance)) => (initial, None, provenance),
                LoaderMsg::Ready(initial, None) => match receiver.try_recv().unwrap() {
                    LoaderMsg::Upgrade(full, Some(provenance)) => (initial, Some(full), provenance),
                    _ => panic!("production preview did not produce its full upgrade"),
                },
                LoaderMsg::Failed { message, .. } => {
                    panic!("production first-live failed for {name}: {message}")
                }
                _ => panic!("production first-live did not produce its initial track for {name}"),
            };
            assert!(
                provenance.evidence.is_comparable(),
                "recorded producer proof requires a clean committed core"
            );
            assert_eq!(provenance.recipe.has_preview(), has_preview);
            let recipe = FirstLiveReplayRecipe::from_recorded_json(
                &serde_json::to_vec(&*provenance.recipe).unwrap(),
            )
            .unwrap();
            let regenerated = prepare_first_live_replay_from_recorded(
                &options,
                &path,
                0,
                &recipe,
                provenance.evidence,
            )
            .unwrap();
            assert_eq!(hash_track(&regenerated.initial), hash_track(&initial));
            assert_eq!(*regenerated.initial.samples, *initial.samples);
            assert_eq!(regenerated.evidence, provenance.evidence);
            match (regenerated.full, full) {
                (Some(regenerated), Some(actual)) => {
                    assert_eq!(hash_track(&regenerated), hash_track(&actual));
                    assert_eq!(*regenerated.samples, *actual.samples);
                }
                (None, None) => {}
                _ => panic!("regeneration changed the production staging boundary"),
            }
            for field in 0..4 {
                let mut changed = provenance.evidence;
                match field {
                    0 => changed.decoded_input_sha256[0] ^= 1,
                    1 => changed.preview_prepared_sha256[0] ^= 1,
                    2 => changed.full_prepared_sha256[0] ^= 1,
                    _ => changed.preparation_sha256[0] ^= 1,
                }
                assert!(prepare_first_live_replay_from_recorded(
                    &options, &path, 0, &recipe, changed
                )
                .is_err());
            }
            assert!(prepare_first_live_replay_from_recorded(
                &options,
                &path,
                1,
                &recipe,
                provenance.evidence
            )
            .is_err());
            let other = directory.path().join("other.wav");
            let mut changed = buffer;
            changed.samples[0] = 0.25;
            crate::testutil::write_wav(&other, &changed).unwrap();
            assert!(prepare_first_live_replay_from_recorded(
                &options,
                &other,
                0,
                &recipe,
                provenance.evidence
            )
            .is_err());
        }
    }

    #[test]
    fn upgrade_fade_engine_uses_actual_arrival_and_is_chunk_independent() {
        for sr in [44_100u32, 48_000] {
            let span = declick_frames(sr);
            let frames = span as usize + 48;
            let mut preview = upgrade_test_track("upgrade.wav", frames, 0.0, 0.5, true);
            let mut full = upgrade_test_track("upgrade.wav", frames, 0.0, 0.25, false);
            Arc::make_mut(&mut preview.samples).edit(|samples| {
                samples
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .enumerate()
                    .for_each(|(i, s)| s.fill(0.1 + i as f32 / 1000.0))
            });
            Arc::make_mut(&mut full.samples).edit(|samples| {
                samples
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .enumerate()
                    .for_each(|(i, s)| s.fill(-0.7 + i as f32 / 2000.0))
            });
            let options = EngineOptions {
                output_sample_rate: sr,
                loop_playlist: false,
                ..EngineOptions::default()
            };
            let mut engine = Engine::from_prepared(options, vec![preview.clone()]).unwrap();
            let arrival = 7u64;
            let mut prefix = vec![0.0; arrival as usize * 2];
            assert_eq!(engine.render(&mut prefix), arrival as usize);
            assert_eq!(engine.active.as_ref().unwrap().playhead, arrival);
            let generation = engine.nav_gen;
            engine.apply_upgrade(full.clone(), None);
            let active = engine.active.as_ref().unwrap();
            assert_eq!(active.playhead, arrival, "{sr}Hz preserve arrival playhead");
            assert!(!active.track.preview);
            assert_eq!(active.track.intro_bars, full.intro_bars);
            assert!(active.upgrade_fade.is_some());
            assert_ne!(
                engine.nav_gen, generation,
                "Upgrade invalidates stale plans"
            );

            let mut rendered = Vec::new();
            for chunk in [3usize, 19, (span as usize).saturating_sub(22), 2] {
                let mut out = vec![0.0; chunk * 2];
                assert_eq!(engine.render(&mut out), chunk);
                rendered.extend_from_slice(&out);
            }
            let old_at_arrival =
                preview.samples.to_vec()[arrival as usize * 2] * preview.gain_linear;
            let full_at_arrival = full.samples.to_vec()[arrival as usize * 2] * full.gain_linear;
            assert_eq!(
                rendered[0], old_at_arrival,
                "{sr}Hz first frame uses old arrival waveform"
            );
            assert_ne!(
                rendered[0], full_at_arrival,
                "hard replacement would fail this"
            );
            let last = (span as usize - 1) * 2;
            assert_eq!(
                rendered[last],
                full.samples.to_vec()[(arrival as usize + span as usize - 1) * 2]
                    * full.gain_linear
            );
            assert_eq!(
                rendered[span as usize * 2],
                full.samples.to_vec()[(arrival as usize + span as usize) * 2] * full.gain_linear
            );
            assert!(engine.active.as_ref().unwrap().upgrade_fade.is_none());
        }
    }

    #[test]
    fn upgrade_fade_handles_last_preview_frame_and_exhaustion_without_shortening() {
        let sr = 44_100u32;
        let span = declick_frames(sr);
        let full = upgrade_test_track("upgrade.wav", span as usize + 4, 0.25, 1.0, false);
        for old_playhead in [0u64, 1, 2] {
            let old = upgrade_test_track("upgrade.wav", 1, 0.75, 1.0, true);
            let mut deck = Deck {
                track: full.clone(),
                playhead: 0,
                highpass_enabled: false,
                filter: StereoHighPass::new(sr, 300.0),
                upgrade_fade: Some(UpgradeFade {
                    track: old,
                    playhead: old_playhead,
                    frames_into: 0,
                    frames: span,
                }),
            };
            let first = read_deck_frame(&mut deck).0;
            assert_eq!(first, if old_playhead == 0 { 0.75 } else { 0.0 });
            for chunk in [7u64, 19, span - 1 - 26] {
                for _ in 0..chunk {
                    let _ = read_deck_frame(&mut deck);
                }
            }
            assert!(deck.upgrade_fade.is_none());
            assert_eq!(read_deck_frame(&mut deck), (0.25, 0.25));
        }
    }

    #[derive(Clone, Copy)]
    enum PhaseReceiverState {
        Missing,
        Delayed,
        Disconnected,
        Stale,
    }

    fn install_phase_receiver(
        engine: &mut Engine,
        state: PhaseReceiverState,
    ) -> Option<SyncSender<(u64, u64, u64)>> {
        match state {
            PhaseReceiverState::Missing => {
                engine.phase_align_rx = None;
                None
            }
            PhaseReceiverState::Delayed => {
                let (tx, rx) = mpsc::sync_channel(1);
                engine.phase_align_rx = Some(rx);
                Some(tx)
            }
            PhaseReceiverState::Disconnected => {
                let (tx, rx) = mpsc::sync_channel(1);
                drop(tx);
                engine.phase_align_rx = Some(rx);
                None
            }
            PhaseReceiverState::Stale => {
                let (tx, rx) = mpsc::sync_channel(1);
                tx.send((999, 111, 0)).expect("seed stale phase result");
                engine.phase_align_rx = Some(rx);
                None
            }
        }
    }

    #[test]
    fn realtime_transition_never_sync_aligns_when_worker_is_unavailable() {
        for sample_rate in [44_100, 48_000] {
            for state in [
                PhaseReceiverState::Missing,
                PhaseReceiverState::Delayed,
                PhaseReceiverState::Disconnected,
                PhaseReceiverState::Stale,
            ] {
                let mut engine = phase_test_engine(true, 8, sample_rate);
                let _delayed_sender = install_phase_receiver(&mut engine, state);
                reset_phase_align_calls_on_thread();
                engine.begin_transition(0);
                assert_eq!(
                    phase_align_calls_on_thread(),
                    0,
                    "automatic at {sample_rate}"
                );
                assert_eq!(
                    engine.active.as_ref().unwrap().playhead,
                    0,
                    "nominal automatic entry"
                );
            }
        }
    }

    #[test]
    fn realtime_nav_never_sync_aligns_when_worker_is_unavailable() {
        for state in [
            PhaseReceiverState::Missing,
            PhaseReceiverState::Delayed,
            PhaseReceiverState::Disconnected,
            PhaseReceiverState::Stale,
        ] {
            let mut engine = phase_test_engine(true, 8, 44_100);
            let _delayed_sender = install_phase_receiver(&mut engine, state);
            let plan = engine
                .manual_simple_plan(NavAction::TransitionToNext, "worker unavailable")
                .unwrap();
            reset_phase_align_calls_on_thread();
            engine.commit_manual_plan(plan);
            assert_eq!(phase_align_calls_on_thread(), 0, "nav fallback");
            assert_eq!(
                engine.active.as_ref().unwrap().playhead,
                0,
                "nominal nav entry"
            );
        }
    }

    #[test]
    fn offline_transition_keeps_sync_phase_align_positive_control() {
        let mut engine = phase_test_engine(false, 8, 44_100);
        engine.phase_align_rx = None;
        reset_phase_align_calls_on_thread();
        engine.begin_transition(0);
        assert!(
            phase_align_calls_on_thread() > 0,
            "offline must retain phase alignment"
        );
    }

    #[test]
    fn first_live_replay_keeps_offline_phase_alignment_when_worker_is_unavailable() {
        let mut ordinary = phase_test_engine(false, 8, 44_100);
        ordinary.begin_transition(0);
        let options = EngineOptions {
            output_sample_rate: 44_100,
            loop_playlist: false,
            ..EngineOptions::default()
        };
        let mut replay = Engine::from_prepared_first_live(
            options,
            replay_stage(phase_test_track(0, 8, 16), None),
            vec![phase_test_track(1, 8, 16)],
            FirstLiveReplaySchedule {
                ready_at_render_frame: 0,
                upgrade_at_render_frame: None,
                upgrade_adoption: None,
            },
        )
        .unwrap();
        assert_eq!(replay.render(&mut [0.0; 2]), 1);
        replay.active.as_mut().unwrap().playhead = 16;
        replay.clear_phase_align();
        reset_phase_align_calls_on_thread();
        replay.begin_transition(0);
        assert!(
            phase_align_calls_on_thread() > 0,
            "staged offline replay must retain phase alignment"
        );
        assert_eq!(
            replay.active.as_ref().unwrap().playhead,
            ordinary.active.as_ref().unwrap().playhead
        );
        assert_eq!(replay.render_one_frame(), ordinary.render_one_frame());
    }

    #[test]
    fn short_intro_transitions_hard_cut_without_prev_residual() {
        for sample_rate in [44_100, 48_000] {
            for intro in [0, 1, 7, 8, 9] {
                let p = plan_transition(4, intro, 8);
                assert!(
                    p.m <= intro && p.skip <= intro,
                    "I={intro}, sr={sample_rate}"
                );
                assert!(p.fadeout_start <= p.fadeout_end);
                let mut engine = phase_test_engine(true, intro, sample_rate);
                engine.phase_align_rx = None;
                engine.bar_frames = 2.0;
                engine.active.as_mut().unwrap().track.samples = Arc::new(Pcm::from(
                    (0..512).flat_map(|_| [1.0, 0.0]).collect::<Vec<f32>>(),
                ));
                engine.next_track.as_mut().unwrap().samples = Arc::new(Pcm::from(
                    (0..512).flat_map(|_| [0.0, 1.0]).collect::<Vec<f32>>(),
                ));
                engine.begin_transition(0);
                for _ in 0..4 {
                    let (left, right) = engine.render_one_frame();
                    assert!(
                        left.is_finite() && right.is_finite(),
                        "I={intro}, sr={sample_rate}"
                    );
                    assert!(
                        left.abs() <= 1.0 && right.abs() <= 1.0,
                        "peak I={intro}, sr={sample_rate}"
                    );
                }
                assert!(
                    engine.prev.is_none(),
                    "previous deck survived I={intro}, sr={sample_rate}"
                );
                let (left, right) = engine.render_one_frame();
                assert_eq!(left, 0.0, "prev residual I={intro}, sr={sample_rate}");
                assert_ne!(right, 0.0, "silent active gap I={intro}, sr={sample_rate}");
            }
        }
    }

    #[test]
    fn plan_worked_examples_f4_main_gap8() {
        let p = plan_transition(4, 64, 64);
        assert_eq!(
            p,
            TransitionPlan {
                f_eff: 4,
                m: 16,
                skip: 48,
                fadeout_start: 4,
                fadeout_end: 8,
            }
        );

        let p = plan_transition(4, 64, 16);
        assert_eq!(
            p,
            TransitionPlan {
                f_eff: 4,
                m: 16,
                skip: 48,
                fadeout_start: 4,
                fadeout_end: 8,
            }
        );

        let p = plan_transition(4, 16, 64);
        assert_eq!(
            p,
            TransitionPlan {
                f_eff: 4,
                m: 16,
                skip: 0,
                fadeout_start: 4,
                fadeout_end: 8,
            }
        );

        let p = plan_transition(4, 8, 8);
        assert_eq!(
            p,
            TransitionPlan {
                f_eff: 0,
                m: 8,
                skip: 0,
                fadeout_start: 0,
                fadeout_end: 0,
            }
        );

        let p = plan_transition(4, 64, 4);
        assert_eq!(
            p,
            TransitionPlan {
                f_eff: 2,
                m: 12,
                skip: 52,
                fadeout_start: 2,
                fadeout_end: 4,
            }
        );
    }

    #[test]
    fn plan_invariants_grid() {
        for &i in &[8u32, 16, 32, 64] {
            for &o in &[8u32, 16, 32, 64] {
                for f in 1u32..=8 {
                    let p = plan_transition(f, i, o);
                    assert!(p.f_eff <= f, "f_eff I={i} O={o} F={f}");
                    assert!(p.skip <= i);
                    assert!(p.m <= i);
                    assert!(p.fadeout_start <= p.fadeout_end);
                    assert!(p.fadeout_end - p.fadeout_start <= p.f_eff);
                    assert!(
                        p.m <= 2 * p.f_eff + MAIN_GAP_BARS,
                        "m stretched I={i} O={o} F={f}: {p:?}"
                    );
                    assert!(p.fadeout_end <= 2 * p.f_eff);
                }
            }
        }
    }

    #[test]
    fn fade_gains_linear_at_quarters_and_endpoints() {
        let n = 401u64;
        let points = [
            (0u64, 0.0f32, 1.0f32),
            (100, 0.25, 0.75),
            (200, 0.5, 0.5),
            (300, 0.75, 0.25),
            (400, 1.0, 0.0),
        ];
        for &(i, expect_in, expect_out) in &points {
            let gin = fade_in_gain(i, n);
            let gout = fade_out_gain(i, n);
            assert!(
                (gin - expect_in).abs() < 1e-5,
                "fade-in i={i}: got {gin} expect {expect_in}"
            );
            assert!(
                (gout - expect_out).abs() < 1e-5,
                "fade-out i={i}: got {gout} expect {expect_out}"
            );
        }
        assert_eq!(fade_in_gain(0, n), 0.0);
        assert_eq!(fade_in_gain(n - 1, n), 1.0);
        assert_eq!(fade_out_gain(0, n), 1.0);
        assert_eq!(fade_out_gain(n - 1, n), 0.0);
        assert_eq!(fade_in_gain(0, 0), 1.0);
        assert_eq!(fade_in_gain(0, 1), 1.0);
        assert_eq!(fade_out_gain(0, 0), 0.0);
        assert_eq!(fade_out_gain(0, 1), 0.0);
    }

    fn synth_phase_shifted_middle(
        sr: u32,
        bpm: f64,
        intro_bars: u32,
        outro_bars: u32,
        gap_beats: f64,
    ) -> (Vec<f32>, u64, u64, f64, f64) {
        synth_phase_shifted_middle_with_accent(sr, bpm, intro_bars, outro_bars, gap_beats, false)
    }

    fn synth_phase_shifted_middle_with_accent(
        sr: u32,
        bpm: f64,
        intro_bars: u32,
        outro_bars: u32,
        gap_beats: f64,
        bar_accent: bool,
    ) -> (Vec<f32>, u64, u64, f64, f64) {
        let beat = f64::from(sr) * 60.0 / bpm;
        let bar = beat * f64::from(BEATS_PER_BAR);
        let kick_len = ((0.080 * f64::from(sr)) as usize).max(1);
        let intro_frames = (f64::from(intro_bars) * bar).round() as usize;
        let gap_frames = (gap_beats * beat).round() as usize;
        let outro_frames = (f64::from(outro_bars) * bar).round() as usize;
        let total = intro_frames + gap_frames + outro_frames;
        let mut mono = vec![0.0f32; total];

        let add_kick = |buf: &mut [f32], start: usize| {
            let end = (start + kick_len).min(buf.len());
            let tau = 0.020f64;
            for (i, frame) in (start..end).enumerate() {
                let t = i as f64 / f64::from(sr);
                let env = (-t / tau).exp() as f32;
                buf[frame] += 0.8 * env * (2.0 * PI * 60.0 * t as f32).sin();
            }
        };
        let add_accent = |buf: &mut [f32], start: usize| {
            let end = (start + kick_len / 2).min(buf.len());
            let tau = 0.012f64;
            for (i, frame) in (start..end).enumerate() {
                let t = i as f64 / f64::from(sr);
                let env = (-t / tau).exp() as f32;
                buf[frame] += 0.45 * env * (2.0 * PI * 900.0 * t as f32).sin();
            }
        };

        let intro_beats = intro_bars * BEATS_PER_BAR;
        for b in 0..intro_beats {
            add_kick(&mut mono, (f64::from(b) * beat).round() as usize);
            if bar_accent && b % BEATS_PER_BAR == 2 {
                add_accent(&mut mono, (f64::from(b) * beat).round() as usize);
            }
        }
        let outro_start = (intro_frames + gap_frames) as u64;
        let outro_beats = outro_bars * BEATS_PER_BAR;
        for b in 0..outro_beats {
            let start = outro_start as usize + (f64::from(b) * beat).round() as usize;
            if start < mono.len() {
                add_kick(&mut mono, start);
                if bar_accent && b % BEATS_PER_BAR == 2 {
                    add_accent(&mut mono, start);
                }
            }
        }

        let mut stereo = Vec::with_capacity(total * 2);
        for &s in &mono {
            stereo.push(s);
            stereo.push(s);
        }
        (stereo, 0, outro_start, bar, beat)
    }

    #[test]
    fn variable_middle_analysis_marker_refines_not_intro_grid() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let (stereo, fd, true_outro, bar, _beat) = synth_phase_shifted_middle(sr, bpm, 8, 8, 1.5);
        let out_frames = (stereo.len() / 2) as u64;
        let outro_bars = 8u32;

        let legacy = legacy_intro_propagated_outro(fd, true_outro, bpm, sr, fd, bar);
        let outro_out =
            derive_outro_start_out(&stereo, sr, out_frames, true_outro, outro_bars, bar);

        let err_tail =
            (outro_out as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        let err_legacy =
            (legacy as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);

        assert!(
            err_legacy > 50.0,
            "fixture must shift phase: legacy err {err_legacy:.1}ms (legacy={legacy} true={true_outro})"
        );
        assert!(
            err_tail < 8.0,
            "analysis marker + refine should lock outro: err {err_tail:.2}ms (got={outro_out} true={true_outro} legacy={legacy})"
        );
        let vs_legacy =
            (outro_out as i64 - legacy as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        assert!(
            vs_legacy > 40.0,
            "chose intro grid ({legacy}) instead of analysis ({outro_out}); Δ={vs_legacy:.1}ms"
        );
    }

    #[test]
    fn analysis_mapped_refine_corrects_sub_beat_error() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let gap_beats = 0.35;
        let (stereo, fd, true_outro, bar, beat) =
            synth_phase_shifted_middle_with_accent(sr, bpm, 8, 8, gap_beats, true);
        let out_frames = (stereo.len() / 2) as u64;
        let outro_bars = 8u32;

        let analysis_coarse = true_outro + (0.12 * beat).round() as u64;
        let outro_out =
            derive_outro_start_out(&stereo, sr, out_frames, analysis_coarse, outro_bars, bar);

        let kick_err_ms =
            (outro_out as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        assert!(
            kick_err_ms < 8.0,
            "refine must lock exact kick: err {kick_err_ms:.2}ms (got={outro_out} true={true_outro})"
        );

        let (fd_out, prep_outro, _end_anchored) = prepare_output_markers(
            &stereo, sr, out_frames, fd, true_outro, bpm, sr, fd, true_outro, outro_bars, bar,
        );
        assert!(
            fd_out < beat.round() as u64 / 2,
            "intro stays near file start"
        );
        let prep_err =
            (prep_outro as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        assert!(
            prep_err < 120.0,
            "prepare_output_markers failed: err {prep_err:.2}ms"
        );
        let bars_from_intro = (prep_outro.saturating_sub(fd_out) as f64 / bar).round();
        assert!(
            (bars_from_intro - bars_from_intro.round()).abs() < 0.01,
            "outro must sit on intro bar grid"
        );
    }

    #[test]
    fn outro_aligns_to_intro_bar_grid() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let (stereo, fd, true_outro, bar, beat) =
            synth_phase_shifted_middle_with_accent(sr, bpm, 8, 8, 1.5, true);
        let out_frames = (stereo.len() / 2) as u64;
        let outro_bars = 8u32;

        let (fd_out, production, end_anchored) = prepare_output_markers(
            &stereo, sr, out_frames, fd, true_outro, bpm, sr, fd, true_outro, outro_bars, bar,
        );

        let legacy = legacy_intro_propagated_outro(fd, true_outro, bpm, sr, fd_out, bar);
        let legacy_err_beats = (legacy as i64 - true_outro as i64) as f64 / beat;
        assert!(
            legacy_err_beats.abs() > 0.4,
            "fixture must desync end vs intro grid: Δbeats={legacy_err_beats:.3}"
        );

        let vs_legacy_ms =
            (production as i64 - legacy as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        assert!(
            vs_legacy_ms < 1.0,
            "production outro must match intro bar grid: Δ={vs_legacy_ms:.2}ms (prod={production} grid={legacy})"
        );
        let bar_phase = (production.saturating_sub(fd_out) as f64 / bar).fract();
        assert!(
            bar_phase < 0.01 || bar_phase > 0.99,
            "outro must land on intro bar line, frac={bar_phase:.4}"
        );
        let end_err_ms = (end_anchored as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0
            / f64::from(sr);
        assert!(
            end_err_ms < 8.0,
            "end-anchored outro must stay on analysis kick: err {end_err_ms:.2}ms"
        );
    }

    fn phase_reference_fixture(sr: u32, beat: f64, kick_shift: i64, hat_shift: i64) -> Vec<f32> {
        let beats = 64u32;
        let frames = (f64::from(beats) * beat).round() as usize;
        let mut mono = vec![0.0f32; frames];
        for b in 0..beats {
            let kick = (f64::from(b) * beat).round() as i64 + kick_shift;
            if kick >= 0 && (kick as usize) < frames {
                for (i, frame) in (kick as usize
                    ..(kick as usize + (0.06 * f64::from(sr)) as usize).min(frames))
                    .enumerate()
                {
                    let t = i as f64 / f64::from(sr);
                    mono[frame] += 0.9
                        * (-t / 0.03).exp() as f32
                        * (2.0 * std::f64::consts::PI * 60.0 * t).sin() as f32;
                }
            }
            let hat = (f64::from(b) * beat + beat * 0.5).round() as i64 + hat_shift;
            if hat >= 0 && (hat as usize) < frames {
                for (i, frame) in (hat as usize
                    ..(hat as usize + (0.02 * f64::from(sr)) as usize).min(frames))
                    .enumerate()
                {
                    let t = i as f64 / f64::from(sr);
                    mono[frame] += 0.45
                        * (-t / 0.006).exp() as f32
                        * (2.0 * std::f64::consts::PI * 9_000.0 * t).sin() as f32;
                }
            }
        }
        mono.into_iter()
            .flat_map(|sample| [sample, sample])
            .collect()
    }

    #[test]
    fn prepared_phase_reference_matches_one_shot_across_geometry_edges() {
        for sr in [44_100u32, 48_000] {
            let beat = f64::from(sr) * 60.0 / 198.0;
            let prev = phase_reference_fixture(sr, beat, 0, 0);
            let shifted =
                phase_reference_fixture(sr, beat, 0, (0.07 * f64::from(sr)).round() as i64);
            let start = (4.0 * beat).round() as u64;
            let prepared = PreparedPhaseReference::new(&prev, start, sr, beat).expect("reference");
            assert_eq!(
                align_next_entry_scored(&prev, start, &shifted, start, sr, beat),
                prepared.align(&shifted, start),
                "{sr}Hz ordinary entry",
            );
            let early = phase_reference_fixture(
                sr,
                beat,
                -(0.07 * f64::from(sr)).round() as i64,
                -(0.07 * f64::from(sr)).round() as i64,
            );
            let head_one_shot = align_next_entry_scored(&prev, start, &early, 0, sr, beat);
            assert_eq!(
                head_one_shot,
                prepared.align(&early, 0),
                "{sr}Hz head clamp"
            );
            assert_eq!(head_one_shot.0, 0, "{sr}Hz head entry must stay at zero");
            assert!(head_one_shot.2 > 0, "{sr}Hz head clamp must nudge prev");

            let short_frames = ((2.8 * beat).round() as usize) * 2;
            let short = &shifted[..short_frames];
            assert_eq!(
                align_next_entry_scored(&prev, 0, short, 0, sr, beat),
                PreparedPhaseReference::new(&prev, 0, sr, beat)
                    .unwrap()
                    .align(short, 0),
                "{sr}Hz short window",
            );

            let silence = vec![0.0; prev.len()];
            assert_eq!(
                align_next_entry_scored(&silence, start, &silence, start, sr, beat),
                PreparedPhaseReference::new(&silence, start, sr, beat)
                    .unwrap()
                    .align(&silence, start),
                "{sr}Hz silence",
            );
        }
    }

    #[test]
    fn align_next_entry_micro_only_preserves_bar_identity() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let beat = f64::from(sr) * 60.0 / bpm;
        let n_beats = 64u32;
        let n = (f64::from(n_beats) * beat).round() as usize;
        let kick_len = ((0.06 * f64::from(sr)) as usize).max(1);

        let make = |phase_frames: i64| {
            let mut mono = vec![0.0f32; n];
            for b in 0..n_beats {
                let start = (f64::from(b) * beat).round() as i64 + phase_frames;
                if start < 0 {
                    continue;
                }
                let start = start as usize;
                if start >= n {
                    break;
                }
                let end = (start + kick_len).min(n);
                for (i, frame) in (start..end).enumerate() {
                    let t = i as f64 / f64::from(sr);
                    let env = (-t / 0.03).exp() as f32;
                    mono[frame] += 0.9 * env * (2.0 * std::f64::consts::PI * 60.0 * t).sin() as f32;
                }
            }
            let mut stereo = Vec::with_capacity(n * 2);
            for &s in &mono {
                stereo.push(s);
                stereo.push(s);
            }
            stereo
        };

        let prev = make(0);
        let entry = (4.0 * beat).round() as u64;
        let prev_start = entry;

        let late_frames = (0.023 * f64::from(sr)).round() as i64;
        let next_late = make(late_frames);
        let aligned = align_next_entry_to_prev(&prev, prev_start, &next_late, entry, sr, beat);
        let delta_ms = (aligned as i64 - entry as i64) as f64 * 1000.0 / f64::from(sr);
        assert!(
            delta_ms > 10.0 && delta_ms < 40.0,
            "expected ~+23ms entry shift, got {delta_ms:.2}ms (aligned={aligned} entry={entry})"
        );

        let early = make(-(beat.round() as i64));
        let aligned2 = align_next_entry_to_prev(&prev, prev_start, &early, entry, sr, beat);
        let delta_beats = (aligned2 as i64 - entry as i64) as f64 / beat;
        assert!(
            delta_beats.abs() < 0.5,
            "must not steal bar identity with ±1 beat jump, got {delta_beats:.3} beats"
        );

        let near_start = 1_500u64;
        let aligned0 =
            align_next_entry_to_prev(&prev, near_start, &next_late, near_start, sr, beat);
        assert!(aligned0 > 0, "must not clamp entry to 0 (got {aligned0})");

        let phase_delta = (0.08 * f64::from(sr)).round() as u64;
        let (chosen, _nudge) = align_next_entry_with_phase_hypotheses(
            &prev,
            prev_start,
            &next_late,
            entry,
            prev_start + phase_delta,
            prev_start,
            sr,
            beat,
        );
        let chosen_beats = (chosen as i64 - entry as i64) as f64 / beat;
        assert!(
            chosen_beats.abs() < 0.5,
            "kick-only phase hyp must stay sub-beat, got {chosen_beats:.3} beats"
        );
    }

    #[test]
    fn bar_identity_groove_corrects_two_beat_marker_error() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let beat = f64::from(sr) * 60.0 / bpm;
        let n_beats = 64u32;
        let n = (f64::from(n_beats) * beat).round() as usize;
        let kick_len = ((0.06 * f64::from(sr)) as usize).max(1);
        let hat_len = ((0.025 * f64::from(sr)) as usize).max(1);

        let make = |phase_frames: i64| {
            let mut mono = vec![0.0f32; n];
            for b in 0..n_beats {
                let start = (f64::from(b) * beat).round() as i64 + phase_frames;
                if start < 0 {
                    continue;
                }
                let start = start as usize;
                if start >= n {
                    break;
                }
                let beat_in_bar = b % BEATS_PER_BAR;
                let kick_amp = if beat_in_bar == 0 { 1.0 } else { 0.30 };
                let end = (start + kick_len).min(n);
                for (i, frame) in (start..end).enumerate() {
                    let t = i as f64 / f64::from(sr);
                    let env = (-t / 0.03).exp() as f32;
                    mono[frame] +=
                        kick_amp * 0.9 * env * (2.0 * std::f64::consts::PI * 60.0 * t).sin() as f32;
                }
                if beat_in_bar == 1 || beat_in_bar == 3 {
                    let hat_start = start + (0.5 * beat).round() as usize;
                    let hat_end = (hat_start + hat_len).min(n);
                    for (i, frame) in (hat_start..hat_end).enumerate() {
                        let t = i as f64 / f64::from(sr);
                        let env = (-t / 0.008).exp() as f32;
                        mono[frame] +=
                            0.55 * env * (2.0 * std::f64::consts::PI * 9000.0 * t).sin() as f32;
                    }
                }
            }
            let mut stereo = Vec::with_capacity(n * 2);
            for &s in &mono {
                stereo.push(s);
                stereo.push(s);
            }
            stereo
        };

        let prev = make(0);
        let next = make(0);
        let true_entry = (8.0 * beat).round() as u64;
        let prev_start = true_entry;
        let wrong_entry = true_entry.saturating_sub((2.0 * beat).round() as u64);
        let (chosen, _) = align_next_entry_with_phase_hypotheses(
            &prev,
            prev_start,
            &next,
            wrong_entry,
            prev_start,
            prev_start,
            sr,
            beat,
        );
        let err_beats = (chosen as i64 - true_entry as i64) as f64 / beat;
        assert!(
            err_beats.abs() < 0.35,
            "groove bar search should recover +2 beat marker error, got {err_beats:.3} beats (chosen={chosen} true={true_entry} wrong={wrong_entry})"
        );
    }

    #[test]
    fn phase_hypotheses_prefer_grid_unless_end_clearly_wins() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let beat = f64::from(sr) * 60.0 / bpm;
        let n_beats = 64u32;
        let n = (f64::from(n_beats) * beat).round() as usize;
        let kick_len = ((0.06 * f64::from(sr)) as usize).max(1);

        let make = |phase_frames: i64| {
            let mut mono = vec![0.0f32; n];
            for b in 0..n_beats {
                let start = (f64::from(b) * beat).round() as i64 + phase_frames;
                if start < 0 {
                    continue;
                }
                let start = start as usize;
                if start >= n {
                    break;
                }
                let accent = if b % 4 == 0 { 1.0 } else { 0.35 };
                let end = (start + kick_len).min(n);
                for (i, frame) in (start..end).enumerate() {
                    let t = i as f64 / f64::from(sr);
                    let env = (-t / 0.03).exp() as f32;
                    mono[frame] +=
                        accent * 0.9 * env * (2.0 * std::f64::consts::PI * 60.0 * t).sin() as f32;
                }
            }
            let mut stereo = Vec::with_capacity(n * 2);
            for &s in &mono {
                stereo.push(s);
                stereo.push(s);
            }
            stereo
        };

        let prev = make(0);
        let next = make(0);
        let entry = (8.0 * beat).round() as u64;
        let prev_start = entry;
        let delta = (0.73 * beat).round() as u64;
        let (chosen_tie, _) = align_next_entry_with_phase_hypotheses(
            &prev,
            prev_start,
            &next,
            entry,
            prev_start + delta,
            prev_start,
            sr,
            beat,
        );
        let tie_beats = (chosen_tie as i64 - entry as i64) as f64 / beat;
        assert!(
            tie_beats.abs() < 0.35,
            "near-tie must keep intro-grid (not jump ~0.73 beat), got {tie_beats:.3} beats"
        );

        let next_end = make(delta as i64);
        let (chosen_end, _) = align_next_entry_with_phase_hypotheses(
            &prev,
            prev_start,
            &next_end,
            entry,
            prev_start + delta,
            prev_start,
            sr,
            beat,
        );
        let end_beats = (chosen_end as i64 - entry as i64) as f64 / beat;
        assert!(
            (end_beats - 0.73).abs() < 0.35,
            "clear end win should adopt ~+0.73 beat entry, got {end_beats:.3} beats"
        );
    }

    #[test]
    fn periodic_refine_corrects_20_to_100ms_offset() {
        let sr = 44_100u32;
        let bpm = 198.0;
        let (stereo, fd, true_outro, _bar, beat) = synth_phase_shifted_middle(sr, bpm, 4, 8, 0.0);
        for &err_ms in &[20.0f64, 45.0, 80.0, 100.0] {
            let err_frames = ((err_ms / 1000.0) * f64::from(sr)).round() as i64;
            let wrong = (true_outro as i64 + err_frames).max(0) as u64;
            let radius = phase_search_radius_ms(beat, sr);
            let refined = refine_periodic_phase(&stereo, sr, wrong, beat, 12, radius);
            let got_ms =
                (refined as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
            assert!(
                got_ms < 6.0,
                "offset {err_ms}ms → refined err {got_ms:.2}ms (wrong={wrong} true={true_outro} got={refined})"
            );

            let wrong_neg = (true_outro as i64 - err_frames).max(0) as u64;
            let refined_neg = refine_periodic_phase(&stereo, sr, wrong_neg, beat, 12, radius);
            let got_neg = (refined_neg as i64 - true_outro as i64).unsigned_abs() as f64 * 1000.0
                / f64::from(sr);
            assert!(
                got_neg < 6.0,
                "neg offset {err_ms}ms → refined err {got_neg:.2}ms"
            );
        }
        let _ = fd;
    }

    #[test]
    fn transition_trigger_not_before_analysis_outro() {
        let sr = 44_100u32;
        let bpm = 180.0;
        let outro_bars = 48u32;
        let buf = synth_track(bpm, 16, 64, 32, sr);
        let analysis = crate::analysis::analyze(&buf, "trigger.wav").expect("analyze");
        assert_eq!(analysis.outro_bars, outro_bars);

        let speed = 1.10;
        let rendered = stretch::render_track(&buf.samples, sr, sr, speed, PitchMode::Preserve)
            .expect("stretch");
        let out_frames = (rendered.len() / 2) as u64;
        let scale = position_scale(buf.frames, out_frames);
        let target_bpm = bpm * speed;
        let bar = f64::from(sr) * 60.0 / target_bpm * f64::from(BEATS_PER_BAR);
        let mapped_fd = (analysis.first_downbeat as f64 * scale).round() as u64;
        let mapped_outro = (analysis.outro_start as f64 * scale).round() as u64;
        let (_fd, trigger, end_anchored) = prepare_output_markers(
            &rendered,
            sr,
            out_frames,
            analysis.first_downbeat,
            analysis.outro_start,
            analysis.intro_bpm,
            sr,
            mapped_fd,
            mapped_outro,
            analysis.outro_bars,
            bar,
        );

        let expect = out_frames.saturating_sub((f64::from(outro_bars) * bar).round() as u64);
        let earliest = expect.saturating_sub(bar.round() as u64);
        assert!(
            trigger >= earliest,
            "intro-grid trigger before analysis outro: trigger={trigger} earliest={earliest} expect={expect}"
        );
        assert!(
            end_anchored >= earliest,
            "end-anchored before analysis outro: end={end_anchored} earliest={earliest}"
        );
        let ahead = expect.saturating_sub(trigger) as f64 / bar;
        assert!(
            ahead < 1.5,
            "trigger too early vs end−outro_bars: ahead={ahead:.2} bars"
        );
    }

    #[test]
    fn fixed_tempo_markers_remain_on_grid() {
        let sr = 44_100u32;
        let bpm = 180.0;
        let buf = synth_track(bpm, 16, 16, 16, sr);
        let speed = 1.10;
        let rendered = stretch::render_track(&buf.samples, sr, sr, speed, PitchMode::Preserve)
            .expect("stretch");
        let out_frames = (rendered.len() / 2) as u64;
        let scale = position_scale(buf.frames, out_frames);
        let target_bpm = bpm * speed;
        let beat = f64::from(sr) * 60.0 / target_bpm;
        let bar = beat * f64::from(BEATS_PER_BAR);
        let mapped_fd = (0.0 * scale).round() as u64;
        let outro_bars = 16u32;
        let mapped_outro = out_frames.saturating_sub((f64::from(outro_bars) * bar).round() as u64);
        let source_bar = f64::from(sr) * 60.0 / bpm * f64::from(BEATS_PER_BAR);
        let outro_start_in = buf
            .frames
            .saturating_sub((f64::from(outro_bars) * source_bar).round() as u64);

        let (fd_out, outro_out, end_anchored) = prepare_output_markers(
            &rendered,
            sr,
            out_frames,
            0,
            outro_start_in,
            bpm,
            sr,
            mapped_fd,
            mapped_outro,
            outro_bars,
            bar,
        );

        let fd_ms = fd_out as f64 * 1000.0 / f64::from(sr);
        assert!(fd_ms < 30.0, "first downbeat too late: {fd_ms:.1}ms");
        let expect_outro = out_frames.saturating_sub((f64::from(outro_bars) * bar).round() as u64);
        let err_ms =
            (outro_out as i64 - expect_outro as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        assert!(
            err_ms < 15.0,
            "fixed-tempo outro off: got={outro_out} expect≈{expect_outro} err={err_ms:.1}ms"
        );
        let end_err_ms = (end_anchored as i64 - expect_outro as i64).unsigned_abs() as f64 * 1000.0
            / f64::from(sr);
        assert!(
            end_err_ms < 15.0,
            "end-anchored should match on fixed tempo: err={end_err_ms:.1}ms"
        );

        let bars = ((outro_out - fd_out) as f64 / bar).round();
        let grid = fd_out + (bars * bar).round() as u64;
        let grid_err =
            (outro_out as i64 - grid as i64).unsigned_abs() as f64 * 1000.0 / f64::from(sr);
        assert!(
            grid_err < 15.0,
            "fixed tempo should keep intro/outro bar-aligned: {grid_err:.1}ms"
        );
    }

    #[test]
    fn prepare_first_live_upgrade_uses_analyzed_outro() {
        use crate::cache::{self, provisional};
        use crate::testutil::{synth_track_with_options, write_wav, SynthOptions};
        use std::time::{SystemTime, UNIX_EPOCH};

        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "funkot_first_live_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cache_dir = dir.join("cache");
        let path = dir.join("ivy_like.wav");

        let sr = 44_100u32;
        let buf = synth_track_with_options(SynthOptions {
            bpm: 180.0,
            intro_bars: 16,
            main_bars: 160,
            outro_bars: 32,
            sample_rate: sr,
            outro_mid_plateau_bars: 16,
            outro_mid_plateau_level: 0.92,
            ..SynthOptions::default()
        });
        write_wav(&path, &buf).expect("write wav");

        let prov = provisional(&buf, "ivy_like.wav");
        assert_eq!(prov.outro_bars, crate::FALLBACK_BARS);
        let real = crate::analysis::analyze(&buf, "ivy_like.wav").expect("analyze");
        assert_eq!(real.outro_bars, 48);
        assert!(real.outro_bars < prov.outro_bars);

        let options = crate::EngineOptions {
            rate: 1.0,
            pitch_mode: PitchMode::Preserve,
            fade_bars: 4,
            highpass_hz: 300.0,
            gain_normalize: false,
            random: false,
            loop_playlist: false,
            output_sample_rate: sr,
            cache_dir: cache_dir.clone(),
            head_only_secs: None,
            capture_first_live_provenance: true,
        };
        let (tx, rx) = mpsc::sync_channel::<LoaderMsg>(1);
        let shutdown = AtomicBool::new(false);
        let path_bg = path.clone();
        let opts = options.clone();
        let handle =
            thread::spawn(move || prepare_first_live(&opts, &path_bg, 0, &tx, &shutdown, None));

        let mut preview = false;
        let mut upgrade_outro = None;
        for _ in 0..8 {
            match rx.recv_timeout(Duration::from_secs(180)) {
                Ok(LoaderMsg::Ready(t, _)) if t.preview => {
                    preview = true;
                    assert_eq!(
                        t.outro_start_out, t.frames,
                        "preview must hold transitions at EOF"
                    );
                }
                Ok(LoaderMsg::Upgrade(t, _)) => {
                    assert!(!t.preview);
                    upgrade_outro = Some(t.outro_bars);
                    break;
                }
                Ok(LoaderMsg::Ready(t, _)) => {
                    upgrade_outro = Some(t.outro_bars);
                    break;
                }
                Ok(LoaderMsg::Failed { message, .. }) => panic!("prepare failed: {message}"),
                Ok(LoaderMsg::Extend { .. }) => panic!("unexpected forward-only upgrade"),
                Ok(LoaderMsg::Exhausted) => panic!("unexpected Exhausted"),
                Err(e) => panic!("recv: {e}"),
            }
        }
        assert!(
            handle.join().expect("join"),
            "prepare_first_live returned false"
        );
        assert!(preview, "expected head preview Ready");
        assert_eq!(
            upgrade_outro,
            Some(48),
            "Upgrade must use analyzed outro, not provisional {}",
            prov.outro_bars
        );
        let hash = cache::content_hash(&path).expect("hash");
        assert!(cache_dir.join(format!("{hash}.json")).is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_planner_keeps_stable_markers_on_four_bar_grid() {
        for sr in [44_100, 48_000] {
            let audio = synth_track(180.0, 16, 32, 16, sr);
            let samples = Arc::new(Pcm::from(audio.samples));
            let bar = f64::from(sr) * 60.0 / 180.0 * 4.0;
            let frames = (samples.len() / 2) as u64;
            for beats in 0..=16u64 {
                let active = PreparedTrack {
                    path: PathBuf::from("active.wav"),
                    playlist_index: 0,
                    samples: Arc::clone(&samples),
                    frames,
                    first_downbeat_out: 0,
                    outro_start_out: frames.saturating_sub(bar_to_frames(16, bar)),
                    outro_end_anchored_out: frames.saturating_sub(bar_to_frames(16, bar)),
                    intro_bars: 16,
                    outro_bars: 16,
                    gain_linear: 1.0,
                    preview: false,
                    head_only: false,
                };
                let next = PreparedTrack {
                    path: PathBuf::from("next.wav"),
                    playlist_index: 1,
                    samples: Arc::clone(&samples),
                    ..active.clone()
                };
                let base = (beats as f64 * bar / 4.0).round() as u64;
                for offset in [-1i64, 0, 1] {
                    let earliest = (base as i64 + offset).max(0) as u64;
                    let request = ManualRequest {
                        generation: 1,
                        key: manual_key(NavAction::TransitionToNext, &active, &next),
                        playhead: earliest,
                        deadline: u64::MAX,
                        active: Arc::clone(&samples),
                        target: Arc::clone(&samples),
                        bar_frames: bar,
                        sample_rate: sr,
                        target_bpm: 180.0,
                        fade_bars: 4,
                    };
                    let plan = build_manual_plan(request);
                    assert!(
                        !plan.simple,
                        "sr={sr} beat={beats} offset={offset}: {}",
                        plan.reason
                    );
                    assert_eq!(plan.reason, "four-bar sync");
                    let expect_start =
                        ((earliest as f64 / (4.0 * bar)).ceil() * 4.0 * bar).round() as u64;
                    assert_eq!(
                        plan.start, expect_start,
                        "sr={sr} beat={beats} offset={offset}"
                    );
                    assert!(plan.start >= earliest);
                    assert_eq!(plan.entry, bar_to_frames(0, bar));
                    assert_eq!(plan.fade_in_end, bar_to_frames(4, bar));
                    assert_eq!(plan.fade_out_start, bar_to_frames(4, bar));
                    assert_eq!(plan.fade_out_end, bar_to_frames(8, bar));
                }
            }
        }
    }

    fn controlled_manual_plan(
        engine: &Engine,
        action: NavAction,
        start: u64,
        entry: u64,
    ) -> ManualPlan {
        let active = engine.active.as_ref().expect("active");
        let target = match action {
            NavAction::TransitionToNext => engine.next_track.as_ref().expect("next"),
            NavAction::TransitionToPrev => engine.last_track.as_ref().expect("previous"),
            NavAction::RestartCurrent => &active.track,
            _ => panic!("not a transition"),
        };
        ManualPlan {
            generation: engine.nav_gen,
            key: manual_key(action, &active.track, target),
            start,
            entry,
            prev_nudge: 0,
            fade_in_end: 1,
            fade_out_start: 0,
            fade_out_end: 1,
            target_horizon: 1,
            simple: true,
            reason: "controlled reply",
        }
    }

    #[test]
    fn manual_reply_commits_only_on_the_exact_frame() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let start = engine.active.as_ref().unwrap().playhead + 2;
        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            start,
            7,
        )));
        engine.tick_pending_nav();
        assert!(engine.transition.is_none());
        engine.active.as_mut().unwrap().playhead = start;
        engine.tick_pending_nav();
        assert_eq!(engine.active.as_ref().unwrap().playhead, 7);
        assert!(engine.transition.is_some());
    }

    #[test]
    fn late_manual_reply_replans_without_an_intermediate_transition() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let (request_tx, request_rx) = mpsc::sync_channel(1);
        engine.manual_tx = request_tx;
        let now = engine.active.as_ref().unwrap().playhead;
        let generation = engine.nav_gen;
        engine.manual_deadline = Some(now + 32);
        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            now - 1,
            7,
        )));
        engine.tick_pending_nav();
        assert!(engine.transition.is_none());
        let replanned = request_rx.try_recv().expect("fresh work was dispatched");
        assert!(
            replanned.playhead > now,
            "the new phase search must use a future position"
        );
        assert_eq!(replanned.generation, generation);
        assert_eq!(replanned.key.action, NavAction::TransitionToNext);
        assert_eq!(
            engine.manual_deadline,
            Some(now + 32),
            "retry must not extend the deadline"
        );
        assert!(engine.manual_in_flight);
    }

    #[test]
    fn duplicate_next_keeps_the_first_plan_and_deadline() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let (request_tx, request_rx) = mpsc::sync_channel(2);
        engine.manual_tx = request_tx;
        engine.begin_nav(NavAction::TransitionToNext);
        let first = request_rx.try_recv().expect("first Next dispatched");
        let generation = engine.nav_gen;
        let deadline = engine.manual_deadline;
        let reserved = engine.next_track_path().map(Path::to_path_buf);

        engine.begin_nav(NavAction::TransitionToNext);

        assert_eq!(first.generation, generation);
        assert_eq!(engine.nav_gen, generation);
        assert_eq!(engine.manual_deadline, deadline);
        assert_eq!(engine.next_track_path().map(Path::to_path_buf), reserved);
        assert!(matches!(request_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn deadline_beats_ready_reply_once_and_records_simple_plan() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let now = engine.active.as_ref().unwrap().playhead;
        engine.manual_deadline = Some(now);
        engine.manual_action = Some(NavAction::TransitionToNext);
        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            now + 8,
            7,
        )));
        engine.tick_pending_nav();
        assert!(engine.transition.is_some());
        let diagnostic = engine
            .last_manual_plan_diagnostic()
            .expect("fallback diagnostic");
        assert!(diagnostic.simple);
        assert_eq!(diagnostic.reason, "deadline fallback");
        engine.tick_pending_nav();
        assert_eq!(engine.last_manual_plan_diagnostic().unwrap(), diagnostic);
    }

    #[test]
    fn deadline_fallback_trace_keeps_the_accepted_generation() {
        let mut engine = phase_test_engine(true, 8, 180);
        let trace_rx = engine.enable_navigation_trace(8);
        engine.begin_nav(NavAction::TransitionToNext);
        let now = engine.active.as_ref().expect("active").playhead;
        engine.manual_deadline = Some(now);
        engine.tick_pending_nav();

        let mut output = [0.0; 2];
        for _ in 0..512 {
            engine.render(&mut output);
            if engine.transition.is_none() {
                break;
            }
        }
        let trace: Vec<_> = trace_rx.try_iter().collect();
        let accepted = trace
            .iter()
            .find_map(|event| match event {
                NavigationTrace::Accepted { generation, .. } => Some(*generation),
                _ => None,
            })
            .expect("accepted request");
        let lifecycle: Vec<_> = trace
            .iter()
            .filter_map(|event| match event {
                NavigationTrace::PlanApplied {
                    generation, plan, ..
                } if *generation == accepted => Some(("plan", plan.reason)),
                NavigationTrace::TransitionStarted { generation, .. }
                    if *generation == accepted =>
                {
                    Some(("started", ""))
                }
                NavigationTrace::FadeCompleted { generation, .. } if *generation == accepted => {
                    Some(("completed", ""))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            lifecycle,
            vec![
                ("plan", "deadline fallback"),
                ("started", ""),
                ("completed", ""),
            ]
        );
        assert_ne!(engine.nav_gen, accepted, "late worker replies remain stale");
    }

    #[test]
    fn exact_ready_reply_wins_at_its_deadline() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let now = engine.active.as_ref().unwrap().playhead;
        engine.manual_deadline = Some(now);
        engine.manual_action = Some(NavAction::TransitionToNext);
        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            now,
            13,
        )));
        engine.tick_pending_nav();
        assert_eq!(engine.active.as_ref().unwrap().playhead, 13);
        assert_eq!(
            engine.last_manual_plan_diagnostic().unwrap().reason,
            "controlled reply"
        );
    }

    #[test]
    fn stale_manual_reply_after_new_generation_is_ignored() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let now = engine.active.as_ref().unwrap().playhead;
        let mut reply = controlled_manual_plan(&engine, NavAction::TransitionToNext, now, 7);
        reply.generation = engine.nav_gen.wrapping_sub(1);
        engine.pending_nav = Some(PendingNav::Planned(reply));
        engine.tick_pending_nav();
        assert!(engine.transition.is_none());
        assert!(engine.pending_nav.is_none());
    }

    #[test]
    fn forward_only_jump_during_fade_releases_pcm_and_keeps_loading() {
        let tracks = (0..5).map(|i| phase_test_track(i, 8, 16)).collect();
        let mut engine = Engine::from_prepared(EngineOptions::default(), tracks).unwrap();
        engine.retain_history = false;
        engine.set_realtime(true);
        engine.bar_frames = 2.0;
        let outgoing = Arc::downgrade(&engine.active.as_ref().unwrap().track.samples);
        engine.begin_transition(0);
        wait_future(&mut engine);
        assert!(outgoing.upgrade().is_some());
        for index in 2..=4 {
            engine.execute_jump(NavAction::JumpToNextIntro, None);
            assert_eq!(engine.current_index(), Some(index));
            if index < 4 {
                wait_future(&mut engine);
            }
        }
        for _ in 0..200 {
            if outgoing.upgrade().is_none() {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("outgoing PCM still held after interrupted fade");
    }

    #[test]
    fn forward_only_fades_match_audio_and_refill_once_per_track() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let mut reference = phase_test_engine(true, 8, 44_100);
        engine.retain_history = false;
        let (tx, rx) = mpsc::sync_channel(3);
        engine.permit_tx = Some(tx);
        for index in 1..=3 {
            for player in [&mut engine, &mut reference] {
                player.bar_frames = 2.0;
                player.active.as_mut().unwrap().playhead = 16;
                player.begin_transition(0);
                assert_eq!(player.current_index(), Some(index));
                assert!(player.prev.is_some());
                player.next_track = Some(phase_test_track(index + 1, 8, 16));
            }
            assert_eq!(rx.try_recv(), Ok(()));
            for _ in 0..4 {
                assert_eq!(engine.render_one_frame(), reference.render_one_frame());
            }
            assert!(engine.prev.is_none() && engine.last_track.is_none());
            assert!(reference.last_track.is_some());
            assert!(rx.try_recv().is_err());
        }
        engine.execute_jump(NavAction::JumpToNextIntro, None);
        assert_eq!(engine.current_index(), Some(4));
        assert!(engine.last_track.is_none());
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn history_rollover_cancels_an_accepted_previous_navigation() {
        let options = EngineOptions {
            output_sample_rate: 44_100,
            loop_playlist: false,
            ..EngineOptions::default()
        };
        let mut engine = Engine::from_prepared(
            options,
            vec![
                phase_test_track(0, 8, 16),
                phase_test_track(1, 8, 16),
                phase_test_track(2, 8, 16),
            ],
        )
        .expect("prepared history engine");
        engine.set_realtime(true);
        engine.bar_frames = 2.0;
        engine.active.as_mut().expect("active").playhead = 16;
        engine.clear_phase_align();
        let (work_tx, work_rx) = mpsc::sync_channel(2);
        let (reply_tx, reply_rx) = mpsc::sync_channel(2);
        engine.manual_tx = work_tx;
        engine.manual_rx = reply_rx;

        engine.begin_nav(NavAction::TransitionToNext);
        let _to_b = work_rx.try_recv().expect("A to B request");
        let start = engine.active.as_ref().expect("A active").playhead;
        reply_tx
            .send(controlled_manual_plan(
                &engine,
                NavAction::TransitionToNext,
                start,
                0,
            ))
            .expect("B reply");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();
        assert_eq!(engine.current_index(), Some(1));
        engine.render(&mut [0.0; 2]);
        assert_eq!(
            engine.last_track.as_ref().map(|track| track.playlist_index),
            Some(0)
        );

        wait_future(&mut engine);
        assert_eq!(
            engine.next_track.as_ref().map(|track| track.playlist_index),
            Some(2)
        );

        engine.begin_nav(NavAction::TransitionToNext);
        let _to_c = work_rx.try_recv().expect("B to C request");
        let start = engine.active.as_ref().expect("B active").playhead;
        reply_tx
            .send(controlled_manual_plan(
                &engine,
                NavAction::TransitionToNext,
                start,
                0,
            ))
            .expect("C reply");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();
        assert_eq!(engine.current_index(), Some(2));
        assert_eq!(
            engine.prev.as_ref().map(|deck| deck.track.playlist_index),
            Some(1)
        );

        let trace_rx = engine.enable_navigation_trace(8);
        engine.begin_nav(NavAction::TransitionToPrev);
        let previous_request = work_rx.try_recv().expect("C to A request");
        let accepted_generation = engine.nav_gen;
        let deadline = engine.manual_deadline.expect("accepted rewind deadline");
        assert_eq!(previous_request.key.target_index, 0);

        engine.render(&mut [0.0; 2]);
        assert_eq!(
            engine.last_track.as_ref().map(|track| track.playlist_index),
            Some(1)
        );
        reply_tx
            .send(build_manual_plan(previous_request))
            .expect("stale A reply");
        engine.poll_nav_tempo();
        assert!(
            engine.pending_nav.is_none(),
            "the A reply must not match replacement history"
        );

        let now = engine.active.as_ref().expect("C active").playhead;
        for _ in 0..=deadline.saturating_sub(now) {
            engine.render(&mut [0.0; 2]);
            if engine.transition.is_some() {
                break;
            }
        }

        assert!(
            engine.transition.is_none(),
            "history replacement must cancel the accepted rewind"
        );
        assert_eq!(engine.current_index(), Some(2));
        assert_eq!(
            engine.last_track.as_ref().map(|track| track.playlist_index),
            Some(1)
        );
        let trace: Vec<_> = trace_rx.try_iter().collect();
        assert!(trace.iter().any(|event| matches!(event,
            NavigationTrace::Accepted { generation, action: NavAction::TransitionToPrev, target_index: 0, .. }
                if *generation == accepted_generation
        )));
        assert!(!trace.iter().any(|event| matches!(event,
            NavigationTrace::PlanApplied { generation, .. } if *generation == accepted_generation
        )));
    }

    #[test]
    fn history_rollover_preserves_pending_next_and_restart() {
        for action in [NavAction::TransitionToNext, NavAction::RestartCurrent] {
            let mut engine = phase_test_engine(true, 8, 44_100);
            engine.push_history(phase_test_track(2, 8, 16));
            let (tx, _rx) = mpsc::sync_channel(1);
            engine.manual_tx = tx;
            engine.begin_nav(action);
            let generation = engine.nav_gen;
            let deadline = engine.manual_deadline;
            engine.push_history(phase_test_track(3, 8, 16));
            assert_eq!(engine.nav_gen, generation);
            assert_eq!(engine.manual_action, Some(action));
            assert_eq!(engine.manual_deadline, deadline);
        }
    }

    #[test]
    fn rejected_manual_reply_invalidates_a_delayed_duplicate() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let active = engine.active.as_mut().expect("active");
        active.track.outro_start_out = active.track.frames - 1;
        let (work_tx, _work_rx) = mpsc::sync_channel(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel(2);
        engine.manual_tx = work_tx;
        engine.manual_rx = reply_rx;
        let trace_rx = engine.enable_navigation_trace(8);
        engine.begin_nav(NavAction::TransitionToNext);
        let now = engine.active.as_ref().expect("active").playhead;
        engine.manual_deadline = Some(now + 1);
        let generation = engine.nav_gen;
        let mut invalid = controlled_manual_plan(&engine, NavAction::TransitionToNext, now, 7);
        invalid.simple = false;
        invalid.fade_out_end = u64::MAX;
        let before_index = engine.current_index();
        let before_next = engine.next_track_path().map(Path::to_path_buf);

        reply_tx.send(invalid.clone()).expect("first invalid reply");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();
        assert_eq!(engine.current_index(), before_index);
        assert_eq!(engine.next_track_path().map(Path::to_path_buf), before_next);

        engine.render(&mut [0.0; 2]);
        assert!(
            engine.transition.is_none(),
            "fixture must remain before automatic transition"
        );
        assert_eq!(engine.current_index(), before_index);
        reply_tx.send(invalid).expect("delayed duplicate");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();
        assert_eq!(
            engine.current_index(),
            before_index,
            "a rejected operation must not acquire a late fallback"
        );
        assert_eq!(engine.next_track_path().map(Path::to_path_buf), before_next);
        assert!(!trace_rx.try_iter().any(|event| matches!(event,
            NavigationTrace::PlanApplied { generation: applied, .. } if applied == generation
        )));
    }

    #[test]
    fn active_upgrade_keeps_the_requested_next_with_a_fresh_plan() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        engine.active.as_mut().unwrap().track.preview = true;
        engine.request_nav(NavAction::TransitionToNext);
        let accepted = engine.nav_gen;
        assert_eq!(engine.manual_action, Some(NavAction::TransitionToNext));
        let mut replacement = engine.active.as_ref().unwrap().track.clone();
        replacement.samples = Arc::new(Pcm::from(vec![0.1; replacement.samples.len()]));
        replacement.preview = false;
        let replacement_pcm = replacement.samples.clone();
        engine.apply_upgrade(replacement, None);
        assert!(Arc::ptr_eq(
            &engine.active.as_ref().unwrap().track.samples,
            &replacement_pcm
        ));
        assert_eq!(engine.manual_action, Some(NavAction::TransitionToNext));
        assert_ne!(
            engine.nav_gen, accepted,
            "a reply for the old samples stays stale"
        );
        assert!(engine.pending_nav.is_none());
        assert!(engine.manual_deadline.is_some());
        assert!(
            engine
                .manual_pending
                .as_ref()
                .is_some_and(|demand| demand.generation == engine.nav_gen)
                || engine.manual_in_flight
        );
    }

    #[test]
    fn next_upgrade_keeps_the_requested_next_with_a_fresh_plan() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        engine.next_track.as_mut().unwrap().preview = true;
        engine.request_nav(NavAction::TransitionToNext);
        let accepted = engine.nav_gen;
        let mut replacement = engine.next_track.as_ref().unwrap().clone();
        replacement.samples = Arc::new(Pcm::from(vec![0.1; replacement.samples.len()]));
        replacement.preview = false;
        let replacement_pcm = replacement.samples.clone();
        engine.apply_upgrade(replacement, None);
        assert!(Arc::ptr_eq(
            &engine.next_track.as_ref().unwrap().samples,
            &replacement_pcm
        ));
        assert_eq!(engine.manual_action, Some(NavAction::TransitionToNext));
        assert_ne!(engine.nav_gen, accepted);
        assert!(engine.pending_nav.is_none());
    }

    #[test]
    fn target_replacement_revocation_and_stop_invalidate_accepted_plan() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        engine.next_track.as_mut().unwrap().preview = true;
        let now = engine.active.as_ref().unwrap().playhead;
        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            now + 4,
            7,
        )));
        let before = engine.nav_gen;
        let mut replacement = engine.next_track.as_ref().unwrap().clone();
        replacement.samples = Arc::new(Pcm::from(vec![0.1; replacement.samples.len()]));
        replacement.preview = false;
        let replacement_pcm = replacement.samples.clone();
        engine.apply_upgrade(replacement, None);
        assert!(Arc::ptr_eq(
            &engine.next_track.as_ref().unwrap().samples,
            &replacement_pcm
        ));
        assert!(engine.pending_nav.is_none());
        assert_ne!(engine.nav_gen, before);

        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            now + 4,
            7,
        )));
        assert!(engine.revoke_next().is_some());
        assert!(engine.pending_nav.is_none());
        engine.stop();
        assert!(engine.pending_nav.is_none());
    }

    #[test]
    fn disconnected_worker_resolves_at_deadline_without_waiting() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let (tx, rx) = mpsc::sync_channel::<ManualPlan>(1);
        drop(tx);
        engine.manual_rx = rx;
        engine.manual_in_flight = true;
        let now = engine.active.as_ref().unwrap().playhead;
        engine.manual_deadline = Some(now);
        engine.manual_action = Some(NavAction::TransitionToNext);
        engine.poll_nav_tempo();
        assert!(!engine.manual_in_flight);
        engine.tick_pending_nav();
        assert!(engine.transition.is_some());
        assert_eq!(
            engine.last_manual_plan_diagnostic().unwrap().reason,
            "deadline fallback"
        );
    }

    #[test]
    fn consecutive_restarts_drop_a_delayed_reply_before_the_current_reply() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let (work_tx, work_rx) = mpsc::sync_channel(2);
        let (reply_tx, reply_rx) = mpsc::sync_channel(2);
        engine.manual_tx = work_tx;
        engine.manual_rx = reply_rx;
        let trace_rx = engine.enable_navigation_trace(8);

        engine.begin_nav(NavAction::RestartCurrent);
        let _first_request = work_rx.try_recv().expect("first restart request");
        let now = engine.active.as_ref().expect("active").playhead;
        let delayed = controlled_manual_plan(&engine, NavAction::RestartCurrent, now, 7);
        let first_generation = engine.nav_gen;

        engine.begin_nav(NavAction::RestartCurrent);
        let current_generation = engine.nav_gen;
        assert_ne!(current_generation, first_generation);
        reply_tx.send(delayed).expect("delayed first reply");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();
        assert_eq!(engine.current_index(), Some(0));

        let _second_request = work_rx.try_recv().expect("second restart request");
        let current = controlled_manual_plan(
            &engine,
            NavAction::RestartCurrent,
            engine.active.as_ref().expect("active").playhead,
            11,
        );
        reply_tx.send(current).expect("current restart reply");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();

        let trace: Vec<_> = trace_rx.try_iter().collect();
        assert!(!trace.iter().any(|event| matches!(
            event,
            NavigationTrace::PlanApplied { generation, .. } if *generation == first_generation
        )));
        assert!(trace.iter().any(|event| matches!(
            event,
            NavigationTrace::PlanApplied { generation, .. } if *generation == current_generation
        )));
    }

    #[test]
    fn manual_reply_identity_guard_rejects_replaced_pcm_without_cancellation() {
        for replace_active in [false, true] {
            let mut engine = phase_test_engine(true, 8, 44_100);
            let (work_tx, work_rx) = mpsc::sync_channel(1);
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            engine.manual_tx = work_tx;
            engine.manual_rx = reply_rx;
            let trace_rx = engine.enable_navigation_trace(8);

            engine.begin_nav(NavAction::TransitionToNext);
            let _request = work_rx.try_recv().expect("navigation request");
            let now = engine.active.as_ref().expect("active").playhead;
            let reply = controlled_manual_plan(&engine, NavAction::TransitionToNext, now, 7);
            let generation = engine.nav_gen;
            engine.manual_deadline = Some(now + 1);
            if replace_active {
                let active = engine.active.as_mut().expect("active");
                active.track.samples = Arc::new(Pcm::from(vec![0.0; active.track.samples.len()]));
            } else {
                let target = engine.next_track.as_mut().expect("next");
                target.samples = Arc::new(Pcm::from(vec![0.0; target.samples.len()]));
            }

            assert_eq!(
                engine.nav_gen, generation,
                "replacement did not cancel navigation"
            );
            reply_tx.send(reply).expect("identity-mismatched reply");
            engine.poll_nav_tempo();
            engine.tick_pending_nav();

            assert_eq!(engine.current_index(), Some(0));
            assert!(engine.next_track_path().is_some());
            let trace: Vec<_> = trace_rx.try_iter().collect();
            assert!(!trace.iter().any(|event| matches!(
                event,
                NavigationTrace::PlanApplied { generation: applied, .. } if *applied == generation
            )));
        }
    }

    #[test]
    fn deadline_fallback_drops_a_stale_reply_without_a_second_transition() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let (work_tx, work_rx) = mpsc::sync_channel(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        engine.manual_tx = work_tx;
        engine.manual_rx = reply_rx;
        let trace_rx = engine.enable_navigation_trace(8);

        engine.begin_nav(NavAction::TransitionToNext);
        let _request = work_rx.try_recv().expect("navigation request");
        let now = engine.active.as_ref().expect("active").playhead;
        let stale = controlled_manual_plan(&engine, NavAction::TransitionToNext, now + 8, 7);
        let accepted_generation = engine.nav_gen;
        engine.manual_deadline = Some(now);
        engine.tick_pending_nav();
        let index_after_fallback = engine.current_index();
        let queued_after_fallback = engine.next_track_path().map(Path::to_path_buf);

        reply_tx.send(stale).expect("stale reply");
        engine.poll_nav_tempo();
        engine.tick_pending_nav();
        engine.render(&mut [0.0; 2]);

        assert_eq!(engine.current_index(), index_after_fallback);
        assert_eq!(
            engine.next_track_path().map(Path::to_path_buf),
            queued_after_fallback,
        );
        let trace: Vec<_> = trace_rx.try_iter().collect();
        assert_eq!(
            trace.iter().filter(|event| matches!(
                event,
                NavigationTrace::PlanApplied { generation, .. } if *generation == accepted_generation
            )).count(),
            1,
        );
        assert_eq!(
            trace.iter().filter(|event| matches!(
                event,
                NavigationTrace::TransitionStarted { generation, .. } if *generation == accepted_generation
            )).count(),
            1,
        );
    }

    #[test]
    fn realtime_controlled_reply_uses_corrected_entry_in_output() {
        let mut engine = phase_test_engine(true, 8, 44_100);
        let mut target = vec![0.0; 1024 * 2];
        target[0] = 0.01;
        target[1] = -0.02;
        target[19 * 2] = 0.25;
        target[19 * 2 + 1] = -0.5;
        let target = Pcm::from(target);
        let expected = (target.at(19 * 2), target.at(19 * 2 + 1));
        engine.next_track.as_mut().unwrap().samples = Arc::new(target);
        let now = engine.active.as_ref().unwrap().playhead;
        engine.pending_nav = Some(PendingNav::Planned(controlled_manual_plan(
            &engine,
            NavAction::TransitionToNext,
            now,
            19,
        )));
        engine.tick_pending_nav();
        assert_eq!(engine.active.as_ref().unwrap().playhead, 19);
        assert_eq!(engine.render_one_frame(), expected);
    }
}

#[cfg(test)]
mod natural_handoff_tests {
    use super::*;

    const BAR: u64 = 4_000;

    fn handoff_options() -> EngineOptions {
        let options = EngineOptions {
            output_sample_rate: 3_000,
            rate: 1.0,
            loop_playlist: false,
            ..EngineOptions::default()
        };
        assert_eq!(options.bar_frames(), BAR as f64);
        options
    }

    fn handoff_track(index: usize, body_bars: u64, outro_bars: u32) -> PreparedTrack {
        let frames = (body_bars + u64::from(outro_bars)) * BAR;
        PreparedTrack {
            path: PathBuf::from(format!("natural-handoff-{index}.wav")),
            playlist_index: index,
            samples: Arc::new(
                (0..frames * 2)
                    .map(|frame| ((frame / 2 % 97) as f32 / 400.0) + 0.05)
                    .collect(),
            ),
            frames,
            first_downbeat_out: 0,
            outro_start_out: body_bars * BAR,
            outro_end_anchored_out: frames,
            intro_bars: 16,
            outro_bars,
            gain_linear: 1.0,
            preview: false,
            head_only: false,
        }
    }

    fn controlled_replacement() -> (PreparedSourceReplacement, SyncSender<LoaderMsg>) {
        let (activate, start) = mpsc::sync_channel::<(EngineOptions, bool)>(1);
        let (tx, rx) = mpsc::sync_channel(1);
        let (permit_tx, _permit_rx) = mpsc::sync_channel(3 + HEAD_ONLY_PREFETCH);
        let shutdown = Arc::new(AtomicBool::new(false));
        let join = thread::spawn(move || {
            let _ = start.recv();
        });
        (
            PreparedSourceReplacement {
                activate,
                shutdown,
                rx,
                permit_tx,
                join,
            },
            tx,
        )
    }

    fn engine_with_controlled_future(first: PreparedTrack) -> (Engine, SyncSender<LoaderMsg>) {
        let mut engine = Engine::from_prepared(handoff_options(), vec![first]).unwrap();
        engine.poll_events();
        engine.set_realtime(true);
        let token = engine
            .begin_future_update()
            .expect("future update in track body");
        let (replacement, messages) = controlled_replacement();
        drop(engine.commit_future_update(token, replacement));
        (engine, messages)
    }

    fn render_frames(engine: &mut Engine, frames: u64) {
        let mut out = vec![0.0; 2_000];
        let mut remaining = frames;
        while remaining > 0 {
            let frames_now = remaining.min(1_000) as usize;
            assert_eq!(engine.render(&mut out[..frames_now * 2]), frames_now);
            remaining -= frames_now as u64;
        }
    }

    fn render_until_event(engine: &mut Engine, limit: u64) -> (u64, Vec<EngineEvent>) {
        let mut out = [0.0; 2];
        for frame in 1..=limit {
            assert_eq!(engine.render(&mut out), 1);
            let events = engine.poll_events();
            if !events.is_empty() {
                return (frame, events);
            }
        }
        panic!("no engine event within {limit} frames");
    }

    #[test]
    fn a_transition_names_the_request_it_carries_out() {
        fn next_transition(engine: &mut Engine) -> (PathBuf, Option<NavAction>) {
            loop {
                let (_, events) = render_until_event(engine, 64 * BAR);
                for event in events {
                    if let EngineEvent::TransitionStarted { to, navigation, .. } = event {
                        return (to, navigation);
                    }
                }
            }
        }
        let tracks: Vec<_> = (0..3).map(|index| handoff_track(index, 24, 16)).collect();
        let paths: Vec<_> = tracks.iter().map(|track| track.path.clone()).collect();
        let mut engine = Engine::from_prepared(handoff_options(), tracks).unwrap();
        engine.poll_events();
        render_frames(&mut engine, 2 * BAR);
        engine.request_nav(NavAction::TransitionToNext);
        assert_eq!(
            next_transition(&mut engine),
            (paths[1].clone(), Some(NavAction::TransitionToNext))
        );
        assert_eq!(
            next_transition(&mut engine),
            (paths[2].clone(), None),
            "the following outro transition was not requested"
        );
    }

    #[test]
    fn future_update_after_outro_starts_on_a_bar_with_remaining_material() {
        for (release_at, expected_start, expected_fade_end) in [
            (8 * BAR + BAR / 2, 9 * BAR, 8 * BAR),
            (18 * BAR + BAR / 2, 19 * BAR, 4 * BAR),
        ] {
            for resolution in ["abort", "commit", "append"] {
                let tracks = if resolution == "append" {
                    vec![handoff_track(0, 8, 16)]
                } else {
                    vec![handoff_track(0, 8, 16), handoff_track(1, 24, 16)]
                };
                let mut engine = Engine::from_prepared(handoff_options(), tracks).unwrap();
                engine.set_realtime(true);
                engine.poll_events();
                if resolution == "append" {
                    render_frames(&mut engine, release_at);
                }
                let token = engine
                    .begin_future_update()
                    .expect("future update accepted");
                if resolution != "append" {
                    render_frames(&mut engine, release_at);
                }
                engine.poll_events();
                let messages = if resolution == "abort" {
                    engine.abort_future_update(token);
                    None
                } else {
                    let (replacement, messages) = controlled_replacement();
                    drop(engine.commit_future_update(token, replacement));
                    messages
                        .send(LoaderMsg::Ready(handoff_track(1, 24, 16), None))
                        .unwrap();
                    Some(messages)
                };
                engine.poll_events();
                assert_eq!(engine.ready_ahead(), 1, "{resolution}: successor ready");
                let (frames, events) = render_until_event(&mut engine, BAR);
                let playhead = release_at + frames - 1;
                assert!(
                    events
                        .iter()
                        .any(|event| matches!(event, EngineEvent::TransitionStarted { .. })),
                    "{resolution}: missing transition: {events:?}"
                );
                assert_eq!(
                    playhead, expected_start,
                    "{resolution}: crossfade must wait for the next outro bar line"
                );
                let transition = engine.transition.as_ref().expect("crossfade active");
                assert!(
                    !transition.simple,
                    "{resolution}: remaining bars support the full plan"
                );
                assert_eq!(
                    transition.fade_out_end, expected_fade_end,
                    "{resolution}: plan must retain the full fade pair within the remaining outro"
                );
                drop(messages);
            }
        }
    }

    #[test]
    fn future_update_after_outro_too_late_starts_successor_solo() {
        for resolution in ["abort", "commit", "append"] {
            let tracks = if resolution == "append" {
                vec![handoff_track(0, 8, 16)]
            } else {
                vec![handoff_track(0, 8, 16), handoff_track(1, 24, 16)]
            };
            let mut engine = Engine::from_prepared(handoff_options(), tracks).unwrap();
            engine.set_realtime(true);
            engine.poll_events();
            let release_at = 22 * BAR + BAR / 2;
            if resolution == "append" {
                render_frames(&mut engine, release_at);
            }
            let token = engine
                .begin_future_update()
                .expect("future update accepted");
            if resolution != "append" {
                render_frames(&mut engine, release_at);
            }
            engine.poll_events();
            let messages = if resolution == "abort" {
                engine.abort_future_update(token);
                None
            } else {
                let (replacement, messages) = controlled_replacement();
                drop(engine.commit_future_update(token, replacement));
                messages
                    .send(LoaderMsg::Ready(handoff_track(1, 24, 16), None))
                    .unwrap();
                Some(messages)
            };
            engine.poll_events();
            assert_eq!(engine.ready_ahead(), 1, "{resolution}: successor ready");
            let (frames, events) = render_until_event(&mut engine, 2 * BAR);
            assert_eq!(
                release_at + frames,
                24 * BAR,
                "{resolution}: solo handoff at EOF"
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, EngineEvent::TrackStarted { index: 1, .. })),
                "{resolution}: missing solo start: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, EngineEvent::TransitionStarted { .. })),
                "{resolution}: unexpected transition: {events:?}"
            );
            drop(messages);
        }
    }

    /// The first `bars` bars of `full`, marked the way the loader marks a preview.
    fn handoff_preview(full: &PreparedTrack, bars: u64) -> PreparedTrack {
        let frames = bars * BAR;
        PreparedTrack {
            samples: Arc::new(
                (0..frames as usize * 2)
                    .map(|sample| full.samples.at(sample))
                    .collect(),
            ),
            frames,
            outro_start_out: frames,
            outro_end_anchored_out: frames,
            outro_bars: 0,
            preview: true,
            ..full.clone()
        }
    }

    /// Plays a preview that reaches into the outro of `full` and delivers `full`
    /// at `upgrade_at`. The sender keeps the loader channel open.
    fn engine_upgraded_at(
        full: PreparedTrack,
        next: Option<PreparedTrack>,
        upgrade_at: u64,
    ) -> (Engine, SyncSender<LoaderMsg>) {
        let preview = handoff_preview(&full, full.frames / BAR - 1);
        let tracks = std::iter::once(preview).chain(next).collect();
        let mut engine = Engine::from_prepared(handoff_options(), tracks).unwrap();
        engine.set_realtime(true);
        let (messages, loader_rx) = mpsc::sync_channel(2);
        engine.loader_rx = loader_rx;
        engine.loader_exhausted = false;
        engine.poll_events();
        render_frames(&mut engine, upgrade_at);
        assert!(engine.poll_events().is_empty(), "the preview plays alone");
        messages.send(LoaderMsg::Upgrade(full, None)).unwrap();
        engine.poll_events();
        let active = engine.active.as_ref().expect("first track active");
        assert!(!active.track.preview, "full track adopted");
        assert_eq!(active.playhead, upgrade_at);
        (engine, messages)
    }

    /// Renders to the next automatic transition and returns the outgoing playhead
    /// it started at.
    fn automatic_transition_start(engine: &mut Engine, from: u64) -> u64 {
        let (frames, events) = render_until_event(engine, 40 * BAR);
        assert!(
            events.iter().any(|event| matches!(
                event,
                EngineEvent::TransitionStarted {
                    navigation: None,
                    ..
                }
            )),
            "missing transition: {events:?}"
        );
        from + frames - 1
    }

    #[test]
    fn full_track_adopted_after_its_outro_started_fades_on_a_bar_with_remaining_material() {
        for (upgrade_at, expected_start, expected_fade_end) in [
            (20 * BAR, 24 * BAR, 8 * BAR),
            (24 * BAR, 24 * BAR, 8 * BAR),
            (24 * BAR + 1, 25 * BAR, 8 * BAR),
            (28 * BAR + BAR / 2, 29 * BAR, 8 * BAR),
            (34 * BAR + BAR / 2, 35 * BAR, 4 * BAR),
        ] {
            let (mut engine, _messages) = engine_upgraded_at(
                handoff_track(0, 24, 16),
                Some(handoff_track(1, 24, 16)),
                upgrade_at,
            );
            assert_eq!(engine.ready_ahead(), 1, "successor ready first");
            let waits = engine.awaiting_next_at_outro;
            assert_eq!(
                engine.frames_until_transition(),
                Some((24 * BAR).saturating_sub(upgrade_at))
            );
            assert_eq!(
                automatic_transition_start(&mut engine, upgrade_at),
                expected_start,
                "full track at {upgrade_at}: crossfade must start on an outro bar line"
            );
            let transition = engine.transition.as_ref().expect("crossfade active");
            assert!(!transition.simple, "full track at {upgrade_at}");
            assert_eq!(waits, upgrade_at > 24 * BAR);
            assert_eq!(
                transition.fade_out_end, expected_fade_end,
                "full track at {upgrade_at}: plan must fit the remaining outro"
            );
            assert!(!engine.awaiting_next_at_outro);
        }
    }

    #[test]
    fn full_track_adopted_after_its_outro_started_waits_for_a_late_successor() {
        let upgrade_at = 28 * BAR + BAR / 2;
        let (mut engine, messages) = engine_upgraded_at(handoff_track(0, 24, 16), None, upgrade_at);
        assert!(engine.awaiting_next_at_outro);
        render_frames(&mut engine, BAR);
        messages
            .send(LoaderMsg::Ready(handoff_track(1, 24, 16), None))
            .unwrap();
        assert_eq!(
            automatic_transition_start(&mut engine, upgrade_at + BAR),
            30 * BAR
        );
    }

    #[test]
    fn full_track_adopted_too_late_for_a_fade_starts_the_successor_solo() {
        let upgrade_at = 38 * BAR + BAR / 2;
        let (mut engine, _messages) = engine_upgraded_at(
            handoff_track(0, 24, 16),
            Some(handoff_track(1, 24, 16)),
            upgrade_at,
        );
        let (frames, events) = render_until_event(&mut engine, 2 * BAR);
        assert_eq!(upgrade_at + frames, 40 * BAR, "solo handoff at EOF");
        assert!(
            matches!(
                events.as_slice(),
                [EngineEvent::TrackStarted { index: 1, .. }]
            ),
            "{events:?}"
        );
        assert!(!engine.awaiting_next_at_outro);
    }

    #[test]
    fn full_track_adopted_exactly_at_a_one_bar_outro_still_fades() {
        // The outro wait needs two bars, so it must not take over at the outro start itself.
        let (mut engine, _messages) = engine_upgraded_at(
            handoff_track(0, 24, 1),
            Some(handoff_track(1, 24, 16)),
            24 * BAR,
        );
        assert_eq!(automatic_transition_start(&mut engine, 24 * BAR), 24 * BAR);
    }

    #[test]
    fn natural_handoff_waits_for_b_own_outro_and_reports_remaining_frames() {
        for (name, release_at, expected_remaining) in [
            ("gap", 24 * BAR, 24 * BAR - 1),
            ("last A frame", 24 * BAR - 1, 24 * BAR),
        ] {
            let (mut engine, messages) = engine_with_controlled_future(handoff_track(0, 8, 16));

            render_frames(&mut engine, release_at);
            assert_eq!(
                engine.current_index(),
                (release_at < 24 * BAR).then_some(0),
                "{name} release point"
            );

            messages
                .send(LoaderMsg::Ready(handoff_track(1, 24, 16), None))
                .expect("supply B");
            engine.poll_events();
            let (_, started) = render_until_event(&mut engine, 10);
            assert!(
                started.iter().any(|event| matches!(
                    event,
                    EngineEvent::TrackStarted {
                        index: 1,
                        entry_frame_out: 0,
                        ..
                    }
                )),
                "{name}: {started:?}"
            );

            let readout = engine.frames_until_transition();
            let b_playhead_start = engine.active.as_ref().expect("B active").playhead;

            messages
                .send(LoaderMsg::Ready(handoff_track(2, 24, 16), None))
                .expect("supply C");
            engine.poll_events();
            let (frames, events) = render_until_event(&mut engine, 40 * BAR);
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, EngineEvent::TransitionStarted { .. })),
                "{name}: expected B-to-C transition, got {events:?}"
            );
            let b_transition_playhead = b_playhead_start + frames - 1;
            assert_eq!(
                b_transition_playhead,
                24 * BAR,
                "{name}: B-to-C transition began at B frame {b_transition_playhead}, before B's outro at {}; host readout was {readout:?}",
                24 * BAR
            );
            assert_eq!(
                readout,
                Some(expected_remaining),
                "{name}: the host readout is B's own remaining body"
            );
        }
    }

    /// Plays `total` tracks on an engine that keeps history. Each permit delivers
    /// one track at the next bar, so no loader thread decides what is ready.
    /// Returns every track start and whether a crossfade led into it.
    fn starts_after_navigation(
        total: usize,
        navigate: impl Fn(&mut Engine) -> bool,
    ) -> Vec<(usize, bool)> {
        let tracks = (0..2).map(|index| handoff_track(index, 24, 16)).collect();
        let mut engine = Engine::from_prepared(handoff_options(), tracks).unwrap();
        let (messages, loader_rx) = mpsc::sync_channel(8);
        let (permit_tx, permits) = mpsc::sync_channel(3);
        engine.loader_rx = loader_rx;
        engine.permit_tx = Some(permit_tx);
        engine.loader_exhausted = false;
        let mut made = 2;
        let mut navigated = false;
        let mut starts = Vec::new();
        for _ in 0..(total as u64 + 3) * 40 {
            while permits.try_recv().is_ok() {
                let message = if made < total {
                    LoaderMsg::Ready(handoff_track(made, 24, 16), None)
                } else {
                    LoaderMsg::Exhausted
                };
                made += 1;
                messages.try_send(message).unwrap();
            }
            engine.render(&mut vec![0.0; BAR as usize * 2]);
            let mut faded = false;
            for event in engine.poll_events() {
                match event {
                    EngineEvent::TransitionStarted { navigation, .. } => {
                        faded = navigation != Some(NavAction::RestartCurrent);
                    }
                    EngineEvent::TrackStarted { index, .. } => {
                        starts.push((index, std::mem::take(&mut faded)));
                    }
                    EngineEvent::Finished => return starts,
                    _ => {}
                }
            }
            navigated = navigated || navigate(&mut engine);
        }
        panic!("the playlist did not finish: {starts:?}");
    }

    #[test]
    fn restarting_during_the_first_fade_keeps_every_prepared_track() {
        let starts = starts_after_navigation(6, |engine| {
            let first_fade = engine.current_index() == Some(1) && engine.transition.is_some();
            if first_fade {
                engine.request_nav(NavAction::RestartCurrent);
            }
            first_fade
        });
        assert_eq!(
            starts,
            [
                (0, false),
                (1, true),
                (2, true),
                (3, true),
                (4, true),
                (5, true)
            ]
        );
    }

    #[test]
    fn jumping_to_the_previous_intro_keeps_every_prepared_track() {
        let starts = starts_after_navigation(7, |engine| {
            let second_track = engine.current_index() == Some(1) && engine.transition.is_none();
            if second_track {
                engine.request_nav(NavAction::JumpToPrevIntro);
            }
            second_track
        });
        assert_eq!(
            starts,
            [
                (0, false),
                (1, true),
                (0, false),
                (1, true),
                (2, true),
                (3, true),
                (4, true),
                (5, true),
                (6, true)
            ]
        );
    }

    fn engine_finishing_a_with_b_and_c() -> Engine {
        let mut engine = Engine::from_prepared(
            handoff_options(),
            vec![handoff_track(0, 24, 16), handoff_track(1, 24, 16)],
        )
        .unwrap();
        engine.poll_events();
        engine.set_realtime(true);
        engine.head_queue.push_back(handoff_track(1, 24, 16));
        let active = engine.active.as_mut().expect("A active");
        active.playhead = active.track.frames.saturating_sub(1);
        engine.awaiting_next_at_outro = true;
        engine.outro_anchor = active.track.outro_start_out;
        engine
    }

    fn assert_new_pair_phase_result(
        engine: &mut Engine,
        old_phase_sender: Option<SyncSender<(u64, u64, u64)>>,
    ) {
        assert_eq!(engine.current_index(), Some(1));
        assert_eq!(
            engine.next_track.as_ref().map(|track| track.playlist_index),
            Some(1)
        );
        if let Some(sender) = old_phase_sender {
            assert!(
                matches!(
                    sender.try_send((0, 7, 0)),
                    Err(TrySendError::Disconnected(_))
                ),
                "A-to-B receiver survived B start"
            );
        }

        assert!(
            engine.phase_align_ready.is_none(),
            "old phase result survived B start"
        );
        assert!(
            engine.phase_align_rx.is_some(),
            "B-to-C phase worker was not scheduled"
        );
        let b_outro = engine
            .active
            .as_ref()
            .expect("B active")
            .track
            .outro_start_out;
        let result = loop {
            engine.poll_phase_align();
            if let Some(result) = engine.phase_align_ready {
                break result;
            }
            assert!(
                engine.phase_align_rx.is_some(),
                "B-to-C phase worker disconnected"
            );
            thread::yield_now();
        };
        assert_eq!(result.0, b_outro, "B-to-C worker must use B's outro");
        assert_ne!(result.1, 7, "old A-to-B correction must not be reused");

        engine.active.as_mut().expect("B active").playhead = b_outro;
        engine.begin_transition(0);

        assert_eq!(engine.current_index(), Some(1));
        assert_eq!(
            engine.active.as_ref().expect("C active").playhead,
            result.1,
            "B-to-C adopted its worker correction"
        );
        assert!(engine.poll_events().iter().any(|event| matches!(
            event,
            EngineEvent::TransitionStarted {
                entry_frame_out,
                ..
            } if *entry_frame_out == result.1
        )));
    }

    #[test]
    fn natural_handoff_discards_a_ready_phase_result_before_starting_b_to_c() {
        let mut engine = engine_finishing_a_with_b_and_c();
        let b_outro = engine
            .next_track
            .as_ref()
            .expect("B queued")
            .outro_start_out;
        engine.phase_align_ready = Some((b_outro, 7, 0));

        assert_eq!(engine.render(&mut [0.0; 2]), 1);
        assert_new_pair_phase_result(&mut engine, None);
    }

    #[test]
    fn natural_handoff_discards_an_in_flight_phase_receiver_before_starting_b_to_c() {
        let mut engine = engine_finishing_a_with_b_and_c();
        let (sender, receiver) = mpsc::sync_channel(1);
        engine.phase_align_rx = Some(receiver);

        assert_eq!(engine.render(&mut [0.0; 2]), 1);
        assert_new_pair_phase_result(&mut engine, Some(sender));
    }

    #[test]
    fn first_live_without_provenance_marks_full_ready_without_hashing() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("track.wav");
        let buf = crate::testutil::synth_track(180.0, 16, 16, 16, 44_100);
        crate::testutil::write_wav_file(std::fs::File::create(&wav).unwrap(), &buf).unwrap();
        let opts = EngineOptions {
            cache_dir: dir.path().join("cache"),
            capture_first_live_provenance: false,
            ..EngineOptions::default()
        };
        let (tx, rx) = mpsc::sync_channel(4);
        let shutdown = AtomicBool::new(false);
        assert!(prepare_first_live(&opts, &wav, 0, &tx, &shutdown, None));
        let mut preview = None;
        let mut full = None;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                LoaderMsg::Ready(t, prov) => {
                    assert!(prov.is_none());
                    preview = Some(t);
                }
                LoaderMsg::Upgrade(t, prov) => {
                    assert!(prov.is_none());
                    full = Some(t);
                }
                other => panic!("unexpected msg: {:?}", std::mem::discriminant(&other)),
            }
        }
        let preview = preview.expect("preview track");
        let full = full.expect("full upgrade track");
        let mut engine = Engine::from_prepared(opts, vec![preview]).unwrap();
        assert!(!engine.is_first_live_full_ready());
        engine.apply_upgrade(full, None);
        assert!(engine.is_first_live_full_ready());
        assert!(engine.first_live_replay_observation().is_none());
        engine.stop();
    }

    #[test]
    fn wait_permit_wakes_immediately_when_stopped() {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let started = std::time::Instant::now();
        let handle = thread::spawn(move || wait_permit(&rx, &shutdown_bg));
        thread::sleep(Duration::from_millis(5));
        shutdown.store(true, Ordering::SeqCst);
        drop(tx);
        assert!(!handle.join().unwrap());
        assert!(started.elapsed() < Duration::from_millis(80));
    }

    #[test]
    fn align_phase_hypotheses_matches_per_candidate_scored() {
        let sr = 48_000u32;
        let beat_frames = f64::from(sr) * 60.0 / 198.0;
        let make = |seed: f32| {
            let frames = sr as usize * 20;
            let beat = beat_frames.round() as usize;
            let mut s = vec![0.0f32; frames * 2];
            for f in 0..frames {
                let t = (f % beat) as f32 / sr as f32;
                let k = (-t * 28.0).exp()
                    * (2.0 * std::f32::consts::PI * (60.0 + seed) * t).sin()
                    * 0.6;
                s[f * 2] = k;
                s[f * 2 + 1] = k;
            }
            s
        };
        let prev = make(0.0);
        let next = make(3.0);
        let prev_start = sr as u64 * 4;
        let nominal = sr as u64 * 2;
        let outro_end = prev_start + 3000;
        let got = align_next_entry_with_phase_hypotheses(
            &prev,
            prev_start,
            &next,
            nominal,
            prev_start,
            outro_end,
            sr,
            beat_frames,
        );
        let mut nominals = vec![nominal];
        if (prev_start as i64 - outro_end as i64).abs() >= 48 {
            nominals.push(nominal.saturating_sub(3000));
        }
        let (mut best_e, mut best_s, mut best_n) =
            align_next_entry_scored(&prev, prev_start, &next, nominal, sr, beat_frames);
        for (hi, &base) in nominals.iter().enumerate() {
            for bo in 0u32..BEATS_PER_BAR {
                if hi == 0 && bo == 0 {
                    continue;
                }
                let cand = base + (f64::from(bo) * beat_frames).round() as u64;
                let (e, s, n) =
                    align_next_entry_scored(&prev, prev_start, &next, cand, sr, beat_frames);
                if s > best_s + 0.02 {
                    best_e = e;
                    best_s = s;
                    best_n = n;
                }
            }
        }
        assert_eq!(got, (best_e, best_n));
    }
}
