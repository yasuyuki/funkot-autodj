//! Bars, tempo regions and phrase boundaries of a whole track.
//!
//! [`crate::analysis::analyze`] looks at the head and the tail only and lays
//! one constant-tempo grid from each. That grid is wrong in the middle of the
//! many Funkot tracks that drop to about 130-150 BPM and come back, so this
//! module first finds where the tempo holds, gives every such region its own
//! bar grid, and only then looks for the bars where the arrangement changes.
//!
//! Nothing here is read by `analyze()` or stored in the cache.
//!
//! # Bar phase
//!
//! The first region keeps [`TrackAnalysis::first_downbeat`]. A later region
//! has no such marker, and its beats alone do not say which of them opens a
//! bar. When the tempo is back at that of the first region, so are its drums:
//! the phase is the one that lines up the two rhythm patterns. At another
//! tempo the drums resemble the first region's less, but arrangements still
//! change on bar lines, so the phase is the one, out of the eight half beats in
//! a bar, that both together make most probable. [`TempoRegion::phase_confidence`] says how clear that was.
//!
//! The grid of a region follows the tempo measured over all of it, not
//! [`TrackAnalysis::intro_bpm`]: 0.05 BPM off is half a beat after 300 bars.
//! A region also ends where the pulse jumps at an unchanged tempo, as it does
//! at an edit.
//!
//! # Boundaries
//!
//! Change at a bar line is the distance between the mean features before and
//! after it. Boundaries are the segmentation that maximizes the change it
//! collects, with a cost for phrase lengths that are not a multiple of 16
//! bars. The cost only breaks near-ties: a clear change after an extra four
//! bars still wins.
//!
//! For unit windows of `w` bars this distance is Foote's checkerboard novelty
//! over a Euclidean self-similarity matrix, computed from prefix sums. No
//! bar-by-bar matrix is held, so memory stays linear in track length.
//!
//! # Limits
//!
//! - A tempo held for less than about 12 s is not a region of its own. The bars
//!   after it are found again; those inside it are not reliable.
//! - Tempos are read between 80 and 215 BPM. A stretch whose drums play on
//!   every half beat may be read at twice its tempo, giving two bars for one.
//! - A region at another tempo has its bars right about as often as its phase
//!   confidence says. Below 0.5 they are a guess.
//! - Later regions follow the first one's downbeat, so a wrong
//!   `first_downbeat` carries over to them.

use rustfft::num_complex::Complex64;
use rustfft::FftPlanner;

use crate::decode::AudioBuffer;
use crate::features::{aggregate_bar, track_frame_summaries, BarFeatures, FrameSummary, STFT_HOP};
use crate::{Error, Result, TrackAnalysis, BEATS_PER_BAR};

/// Half-beat positions in a bar.
const SLOTS_PER_BAR: usize = 2 * BEATS_PER_BAR as usize;

const TEMPO_MIN_BPM: f64 = 80.0;
const TEMPO_MAX_BPM: f64 = 215.0;
const TEMPO_STEP_BPM: f64 = 0.5;
const TEMPO_WINDOW_SECS: f64 = 8.0;
const TEMPO_HOP_SECS: f64 = 1.0;
const TEMPO_FFT: usize = 8192;
/// Cost of moving one BPM between neighbouring tempo windows, and its cap.
/// The cap lets the tempo jump, as it does at an abrupt slowdown.
const TEMPO_SLOPE_COST: f64 = 0.04;
const TEMPO_JUMP_COST: f64 = 0.35;
/// Windows this close to the region's median belong to the same region.
const REGION_BPM_TOLERANCE: f64 = 3.0;
/// Shorter stretches are treated as part of a tempo change.
const REGION_MIN_WINDOWS: usize = 12;
/// Tempo windows overlap a change, so fits stay this far from region edges.
const REGION_EDGE_SECS: f64 = 2.0;
/// Bars per pulse reading when looking for a jump of the pulse, and the share
/// of the pulse that a second pulse must win back.
const JUMP_BLOCK_BARS: usize = 8;
const JUMP_MIN_GAIN: f64 = 0.07;
const JUMP_BPM_STEP: f64 = 0.025;
/// Agreement of the drums that moving the bar lines must win back.
const SLIP_MIN_GAIN: f64 = 0.045;
/// How far before the drum marker the pulse of [`onset_strength`] usually is.
/// It depends on where in the attack the marker sits, which is the same
/// throughout a track, so the first region's own lead is used unless it is out
/// of range, which means that the marker is not on a beat.
const ONSET_LEAD_SECS: f64 = 0.022;
const ONSET_LEAD_MAX_SECS: f64 = 0.07;
/// Regions this close to the first region's tempo have its drum pattern.
const SAME_TEMPO_BPM: f64 = 1.0;
const PATTERN_STEPS: usize = 12 * SLOTS_PER_BAR;
/// Correlation lead over the next phase at which a pattern match is certain,
/// and below which it is ignored.
const PATTERN_CLEAR_LEAD: f64 = 0.1;
const PATTERN_MIN_LEAD: f64 = 0.04;

/// Bars on each side of a bar line whose mean features are compared.
const CHANGE_WINDOWS_BARS: [usize; 3] = [4, 8, 16];
/// The same comparison on the half-beat grid, for choosing the bar phase:
/// two windows whose peaks vote, and those that score whole segmentations.
const PHASE_VOTE_WINDOWS: [usize; 2] = [8, 16];
const PHASE_SEGMENT_WINDOWS: [usize; 3] = [8, 16, 32];
/// Weights that turn votes and segmentation score into a probability, fitted
/// on stretches of constant-tempo tracks where the phase is known.
const PHASE_VOTE_WEIGHTS: [f64; 2] = [1.66, 1.48];
const PHASE_SEGMENT_WEIGHT: f64 = 2.41;
/// Shorter stretches hold fewer changes: the same log odds were right less
/// often there, about in proportion to the length.
const PHASE_FULL_BARS: usize = 64;
/// Weight of the drums' agreement with the first region at another tempo,
/// fitted on regions whose phase the arrangement alone makes clear.
const PHASE_PATTERN_WEIGHT: f64 = 40.0;
const PATTERN_FULL_BARS: usize = 16;
/// Change a boundary must collect, relative to the track's strong changes.
const MIN_CHANGE: f64 = 0.4;
const UNCOUNTED_COST: f64 = 0.25;

/// One bar. Bars are contiguous: each ends where the next one starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StructureBar {
    pub start: u64,
    pub end: u64,
    /// Index into [`TrackStructure::tempo_regions`]; `None` while the tempo
    /// is changing, where the bar lines are only an even division.
    pub region: Option<usize>,
}

/// A stretch of constant tempo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempoRegion {
    pub bpm: f64,
    /// `0.0..=1.0`: how clearly this region's bar lines stand out from the
    /// other half beats. In the first region it checks the given downbeat.
    pub phase_confidence: f64,
}

/// A bar line where the arrangement changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhraseBoundary {
    /// Index of the first bar of the new phrase.
    pub bar: usize,
    pub frame: u64,
    /// `0.0..=1.0`: size of the change relative to the strong changes of the
    /// same track, reduced when the bar phase around it is not established.
    /// It ranks boundaries; it is not a probability.
    pub confidence: f64,
}

/// The bars between two boundaries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Phrase {
    pub first_bar: usize,
    pub bars: usize,
    /// The earlier phrase this one repeats most closely, and how closely
    /// (cosine similarity of standardized bars, compared bar by bar).
    pub most_similar_earlier: Option<(usize, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackStructure {
    pub bars: Vec<StructureBar>,
    pub tempo_regions: Vec<TempoRegion>,
    /// Inner boundaries in track order; the track's own ends are not listed.
    pub boundaries: Vec<PhraseBoundary>,
    pub phrases: Vec<Phrase>,
}

/// Find the bars and phrases of a decoded track. `analysis` must describe the
/// same `buffer`; its `first_downbeat` and `intro_bpm` anchor the grid.
pub fn analyze_structure(buffer: &AudioBuffer, analysis: &TrackAnalysis) -> Result<TrackStructure> {
    if buffer.sample_rate == 0 || buffer.sample_rate != analysis.sample_rate {
        return Err(Error::Analysis(
            "structure: analysis is for another sample rate".into(),
        ));
    }
    let frames = track_frame_summaries(buffer);
    let grid = track_grid(&frames, buffer, analysis)?;
    let feats: Vec<BarFeatures> = grid
        .bars
        .iter()
        .map(|b| aggregate_bar(&frames, b.start as i64, b.end as i64, None))
        .collect();
    drop(frames);

    let rows = standardized_rows(&feats);
    let change = relative_change(&rows, &CHANGE_WINDOWS_BARS);
    // Bars are counted reliably inside a region only, so a phrase that touches
    // a tempo change may well seem to have an odd length.
    let uncounted: Vec<bool> = (0..grid.bars.len())
        .map(|i| {
            let near = &grid.bars[i.saturating_sub(1)..(i + 2).min(grid.bars.len())];
            near.iter()
                .any(|b| b.region.is_none() || b.region != grid.bars[i].region)
        })
        .collect();
    let (_, cuts) = segment(&change, &uncounted);
    let boundaries = cuts
        .iter()
        .map(|&bar| {
            let phase = grid.bars[bar]
                .region
                .map_or(0.0, |r| grid.regions[r].phase_confidence);
            PhraseBoundary {
                bar,
                frame: grid.bars[bar].start,
                confidence: change[bar].min(1.0) * phase,
            }
        })
        .collect();
    let phrases = phrases(&rows, &cuts);
    Ok(TrackStructure {
        bars: grid.bars,
        tempo_regions: grid.regions,
        boundaries,
        phrases,
    })
}

struct Grid {
    bars: Vec<StructureBar>,
    regions: Vec<TempoRegion>,
}

/// Onset strength per STFT frame: rises in log low-band plus log high-band
/// energy, each scaled to unit deviation over the track.
fn onset_strength(frames: &[FrameSummary]) -> Vec<f64> {
    let mut out = vec![0.0; frames.len()];
    for band in [
        |f: &FrameSummary| f.low_energy,
        |f: &FrameSummary| f.high_energy,
    ] {
        let floor = frames.iter().map(band).fold(0.0, f64::max) * 1e-4 + 1e-12;
        let level: Vec<f64> = frames.iter().map(|f| (band(f) + floor).log10()).collect();
        let rise: Vec<f64> = (0..level.len())
            .map(|i| {
                if i == 0 {
                    0.0
                } else {
                    (level[i] - level[i - 1]).max(0.0)
                }
            })
            .collect();
        let (_, sd) = mean_sd(rise.iter().copied());
        if sd > 0.0 {
            out.iter_mut().zip(&rise).for_each(|(o, r)| *o += r / sd);
        }
    }
    out
}

fn mean_sd(values: impl Iterator<Item = f64> + Clone) -> (f64, f64) {
    let n = values.clone().count().max(1) as f64;
    let mean = values.clone().sum::<f64>() / n;
    let var = values.map(|v| (v - mean) * (v - mean)).sum::<f64>() / n;
    (mean, var.sqrt())
}

fn tempo_bpm(i: usize) -> f64 {
    TEMPO_MIN_BPM + i as f64 * TEMPO_STEP_BPM
}

/// Tempo of each [`TEMPO_HOP_SECS`] window: the smoothest path through the
/// spectrum of `onset`, reading beat, half-beat and quarter-beat pulses.
fn tempo_path(onset: &[f64], rate: f64) -> Vec<f64> {
    let window = ((TEMPO_WINDOW_SECS * rate) as usize).min(TEMPO_FFT);
    let n_bpm = ((TEMPO_MAX_BPM - TEMPO_MIN_BPM) / TEMPO_STEP_BPM) as usize + 1;
    let n_win = (onset.len() as f64 / (TEMPO_HOP_SECS * rate)) as usize;
    let fft = FftPlanner::<f64>::new().plan_fft_forward(TEMPO_FFT);
    let mut buf = vec![Complex64::default(); TEMPO_FFT];

    let mut score = vec![0.0f64; n_bpm];
    let mut back: Vec<Vec<u16>> = Vec::with_capacity(n_win);
    for w in 0..n_win {
        let first = (w as f64 * TEMPO_HOP_SECS * rate) as i64 - window as i64 / 2;
        let at = |k: usize| {
            usize::try_from(first + k as i64)
                .ok()
                .and_then(|i| onset.get(i))
                .copied()
                .unwrap_or(0.0)
        };
        let mean = (0..window).map(at).sum::<f64>() / window as f64;
        buf.fill(Complex64::default());
        for (k, b) in buf.iter_mut().enumerate().take(window) {
            let hann = 0.5 - 0.5 * (std::f64::consts::TAU * k as f64 / window as f64).cos();
            b.re = (at(k) - mean) * hann;
        }
        fft.process(&mut buf);
        let magnitude = |hz: f64| {
            let x = hz * TEMPO_FFT as f64 / rate;
            let i = x as usize;
            buf[i].norm() + (buf[i + 1].norm() - buf[i].norm()) * (x - i as f64)
        };
        let mut row: Vec<f64> = (0..n_bpm)
            .map(|i| {
                [1.0, 2.0, 4.0]
                    .iter()
                    .map(|h| magnitude(tempo_bpm(i) / 60.0 * h))
                    .sum()
            })
            .collect();
        let norm = row.iter().map(|v| v * v).sum::<f64>().sqrt();
        if norm > 0.0 {
            row.iter_mut().for_each(|v| *v /= norm);
        }

        let mut next = vec![0.0; n_bpm];
        let mut from = vec![0u16; n_bpm];
        for (i, value) in next.iter_mut().enumerate() {
            let mut best = (f64::NEG_INFINITY, 0);
            for (k, s) in score.iter().enumerate() {
                let distance = k.abs_diff(i) as f64 * TEMPO_STEP_BPM;
                let total = s - (distance * TEMPO_SLOPE_COST).min(TEMPO_JUMP_COST);
                if total > best.0 {
                    best = (total, k);
                }
            }
            *value = best.0 + row[i];
            from[i] = best.1 as u16;
        }
        score = next;
        back.push(from);
    }

    let mut at = (0..n_bpm)
        .max_by(|&a, &b| score[a].total_cmp(&score[b]))
        .unwrap_or(0);
    let mut path = vec![0.0; n_win];
    for w in (0..n_win).rev() {
        path[w] = tempo_bpm(at);
        at = back[w][at] as usize;
    }
    path
}

/// Window ranges of steady tempo, with their median.
fn steady_ranges(path: &[f64]) -> Vec<(usize, usize, f64)> {
    let median = |w: &[f64]| {
        let mut v = w.to_vec();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (i, &bpm) in path.iter().enumerate() {
        match runs.last_mut() {
            Some((s, e)) if (median(&path[*s..*e]) - bpm).abs() <= REGION_BPM_TOLERANCE => {
                *e = i + 1
            }
            _ => runs.push((i, i + 1)),
        }
    }
    runs.into_iter()
        .filter(|(s, e)| e - s >= REGION_MIN_WINDOWS)
        .map(|(s, e)| (s, e, median(&path[s..e])))
        .collect()
}

/// Strength and phase of the half-beat pulse at `bpm` in `onset[from..to]`.
fn pulse_sum(onset: &[f64], from: usize, to: usize, bpm: f64, rate: f64) -> Complex64 {
    let angle = -std::f64::consts::TAU * bpm / 30.0 / rate;
    let step = Complex64::from_polar(1.0, angle);
    let mut turn = Complex64::from_polar(1.0, angle * from as f64);
    let mut sum = Complex64::default();
    for v in &onset[from..to] {
        sum += turn * *v;
        turn *= step;
    }
    sum
}

/// Tempo near `bpm` whose half-beat pulse fits `onset[from..to]` best, and
/// the position of one pulse, in onset samples.
fn fit_half_beats(onset: &[f64], from: usize, to: usize, bpm: f64, rate: f64) -> (f64, f64) {
    let (best, sum) = (-100..=100)
        .map(|i| bpm + f64::from(i) * 0.01)
        .map(|b| (b, pulse_sum(onset, from, to, b, rate)))
        .max_by(|a, b| a.1.norm().total_cmp(&b.1.norm()))
        .unwrap_or((bpm, Complex64::default()));
    let half_beat = 30.0 / best * rate;
    (
        best,
        (-sum.arg() / std::f64::consts::TAU).rem_euclid(1.0) * half_beat,
    )
}

/// Probability of each half beat of a bar being its first, from where the
/// arrangement changes on the half-beat grid that starts at `start`, and from
/// how the drums agree with those of the first region.
fn phase_probabilities(
    frames: &[FrameSummary],
    start: f64,
    half_beat: f64,
    end: f64,
    agreement: &[f64; SLOTS_PER_BAR],
) -> [f64; SLOTS_PER_BAR] {
    let n = ((end - start) / half_beat).max(0.0) as usize;
    let feats: Vec<BarFeatures> = (0..n)
        .map(|i| {
            let at = |i: usize| (start + i as f64 * half_beat).round() as i64;
            aggregate_bar(frames, at(i), at(i + 1), None)
        })
        .collect();
    let rows = standardize(feats.iter().map(level_and_pitch).collect());
    let mut log_odds = [0.0; SLOTS_PER_BAR];
    for (window, weight) in PHASE_VOTE_WINDOWS.into_iter().zip(PHASE_VOTE_WEIGHTS) {
        let change = change_at(&rows, window);
        let mut votes = [0.0; SLOTS_PER_BAR];
        for i in 1..n.saturating_sub(1) {
            let near = &change[i.saturating_sub(SLOTS_PER_BAR)..(i + SLOTS_PER_BAR + 1).min(n)];
            if change[i] > 0.0 && near.iter().all(|&c| c <= change[i]) {
                votes[i % SLOTS_PER_BAR] += change[i] * change[i];
            }
        }
        let total: f64 = votes.iter().sum();
        if total > 0.0 {
            for (o, v) in log_odds.iter_mut().zip(votes) {
                *o += weight * (v / total + 0.02).ln();
            }
        }
    }
    let change = relative_change(&rows, &PHASE_SEGMENT_WINDOWS);
    for (slot, o) in log_odds.iter_mut().enumerate() {
        let lines: Vec<f64> = change
            .iter()
            .skip(slot)
            .step_by(SLOTS_PER_BAR)
            .copied()
            .collect();
        *o += PHASE_SEGMENT_WEIGHT * segment(&lines, &vec![false; lines.len()]).0;
    }
    let certainty = |full_bars: usize| (n as f64 / (full_bars * SLOTS_PER_BAR) as f64).min(1.0);
    let (change, drums) = (certainty(PHASE_FULL_BARS), certainty(PATTERN_FULL_BARS));
    for (o, a) in log_odds.iter_mut().zip(agreement) {
        *o = *o * change + PHASE_PATTERN_WEIGHT * drums * a;
    }
    let top = log_odds.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let odds = log_odds.map(|o| (o - top).exp());
    let total: f64 = odds.iter().sum();
    odds.map(|o| o / total)
}

fn pattern_step(at: usize, line: f64, bar: f64) -> usize {
    let step = ((at as f64 - line) / bar).rem_euclid(1.0) * PATTERN_STEPS as f64;
    (step as usize).min(PATTERN_STEPS - 1)
}

/// Mean onset strength at each step of a bar. Positions are onset samples.
fn rhythm_pattern(
    onset: &[f64],
    line: f64,
    bar: f64,
    from: usize,
    to: usize,
) -> [f64; PATTERN_STEPS] {
    let mut sum = [0.0; PATTERN_STEPS];
    let mut count = [0usize; PATTERN_STEPS];
    for (i, v) in onset.iter().enumerate().take(to).skip(from) {
        let step = pattern_step(i, line, bar);
        sum[step] += v;
        count[step] += 1;
    }
    for (s, c) in sum.iter_mut().zip(count) {
        *s /= c.max(1) as f64;
    }
    let (mean, sd) = mean_sd(sum.iter().copied());
    sum.map(|s| if sd > 0.0 { (s - mean) / sd } else { 0.0 })
}

/// Correlation of `reference` with `pattern` moved to each half beat.
fn pattern_agreement(
    reference: &[f64; PATTERN_STEPS],
    pattern: &[f64; PATTERN_STEPS],
) -> [f64; SLOTS_PER_BAR] {
    let steps = PATTERN_STEPS / SLOTS_PER_BAR;
    std::array::from_fn(|slot| {
        let dot: f64 = (0..PATTERN_STEPS)
            .map(|i| reference[i] * pattern[(i + slot * steps) % PATTERN_STEPS])
            .sum();
        dot / PATTERN_STEPS as f64
    })
}

/// The slot with the highest score, and its lead over the next best one.
fn clear_best(scores: &[f64; SLOTS_PER_BAR]) -> (usize, f64) {
    let mut order: Vec<usize> = (0..SLOTS_PER_BAR).collect();
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
    (order[0], scores[order[0]] - scores[order[1]])
}

/// One tempo with one pulse. Positions are onset samples.
#[derive(Clone, Copy)]
struct PulseFit {
    from: usize,
    to: usize,
    bpm: f64,
    half_beat: f64,
    pulse: f64,
}

/// Fit `from..to`, split wherever the pulse or its place in the bar jumps.
fn fit_pulses(onset: &[f64], from: usize, to: usize, bpm: f64, rate: f64, out: &mut Vec<PulseFit>) {
    if let Some((at, before, after)) = pulse_jump(onset, from, to, bpm, rate) {
        fit_pulses(onset, from, at, before, rate, out);
        fit_pulses(onset, at, to, after, rate, out);
        return;
    }
    let (fitted, pulse) = fit_half_beats(onset, from, to, bpm, rate);
    let fit = PulseFit {
        from,
        to,
        bpm: fitted,
        half_beat: 30.0 / fitted * rate,
        pulse,
    };
    if let Some(at) = bar_slip(onset, &fit) {
        fit_pulses(onset, from, at, fitted, rate, out);
        fit_pulses(onset, at, to, fitted, rate, out);
    } else {
        out.push(fit);
    }
}

/// Edges of the [`JUMP_BLOCK_BARS`] blocks in `from..to`, and the inner edges
/// that leave enough on both sides to compare.
fn jump_blocks(from: usize, to: usize, half_beat: f64) -> (Vec<usize>, std::ops::Range<usize>) {
    const MIN_BLOCKS: usize = 2;
    let block = (JUMP_BLOCK_BARS * SLOTS_PER_BAR) as f64 * half_beat;
    let blocks = ((to - from) as f64 / block) as usize;
    let edges = (0..=blocks)
        .map(|k| from + (k as f64 * block) as usize)
        .collect();
    (edges, MIN_BLOCKS..(blocks + 1).saturating_sub(MIN_BLOCKS))
}

/// Where two pulses, each at its own tempo, explain `from..to` much better
/// than one, and those tempos.
fn pulse_jump(
    onset: &[f64],
    from: usize,
    to: usize,
    bpm: f64,
    rate: f64,
) -> Option<(usize, f64, f64)> {
    let (edges, inner) = jump_blocks(from, to, 30.0 / bpm * rate);
    if inner.is_empty() {
        return None;
    }
    let mut whole = 0.0f64;
    let mut before = vec![(0.0f64, bpm); edges.len()];
    let mut after = before.clone();
    let steps = (REGION_BPM_TOLERANCE / JUMP_BPM_STEP) as i32;
    for step in -steps..=steps {
        let bpm = bpm + f64::from(step) * JUMP_BPM_STEP;
        let readings: Vec<Complex64> = edges
            .windows(2)
            .map(|e| pulse_sum(onset, e[0], e[1], bpm, rate))
            .collect();
        let sum: Complex64 = readings.iter().sum();
        whole = whole.max(sum.norm());
        for k in inner.clone() {
            let head: Complex64 = readings[..k].iter().sum();
            if head.norm() > before[k].0 {
                before[k] = (head.norm(), bpm);
            }
            if (sum - head).norm() > after[k].0 {
                after[k] = ((sum - head).norm(), bpm);
            }
        }
    }
    let k =
        inner.max_by(|&a, &b| (before[a].0 + after[a].0).total_cmp(&(before[b].0 + after[b].0)))?;
    let split = before[k].0 + after[k].0;
    (split - whole > JUMP_MIN_GAIN * split).then(|| (edges[k], before[k].1, after[k].1))
}

/// Where the drums move to other half beats of the bar while the pulse runs
/// on, as after a cut of whole beats.
fn bar_slip(onset: &[f64], fit: &PulseFit) -> Option<usize> {
    let (edges, inner) = jump_blocks(fit.from, fit.to, fit.half_beat);
    let bar = fit.half_beat * SLOTS_PER_BAR as f64;
    let blocks: Vec<[f64; PATTERN_STEPS]> = edges
        .windows(2)
        .map(|e| rhythm_pattern(onset, fit.pulse, bar, e[0], e[1]))
        .collect();
    let sum = |blocks: &[[f64; PATTERN_STEPS]]| -> [f64; PATTERN_STEPS] {
        std::array::from_fn(|i| blocks.iter().map(|b| b[i]).sum())
    };
    let most = (blocks.len() * blocks.len()) as f64;
    let (gain, at) = inner
        .map(|k| {
            let (a, b) = (sum(&blocks[..k]), sum(&blocks[k..]));
            let agreement = pattern_agreement(&a, &b);
            let slipped = agreement[1..]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            // Scaled so that a clean slip in the middle gains 1.
            (4.0 * (slipped - agreement[0]) / most, edges[k])
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    (gain > SLIP_MIN_GAIN).then_some(at)
}

/// Where between two fits the onsets stop following the drums of the first
/// and start following those of the second.
fn change_point(onset: &[f64], a: &PulseFit, b: &PulseFit, reach: usize) -> usize {
    let follows = |fit: &PulseFit| {
        let bar = fit.half_beat * SLOTS_PER_BAR as f64;
        let pattern = rhythm_pattern(onset, fit.pulse, bar, fit.from, fit.to);
        let pulse = fit.pulse;
        move |i: usize| pattern[pattern_step(i, pulse, bar)]
    };
    let (first, second) = (follows(a), follows(b));
    let from = a.to.saturating_sub(reach);
    let to = (b.from + reach).min(onset.len());
    let mut sum = 0.0;
    let mut best = (0.0, from);
    for (i, v) in onset.iter().enumerate().take(to).skip(from) {
        sum += v * (first(i) - second(i));
        if sum > best.0 {
            best = (sum, i + 1);
        }
    }
    best.1
}

fn track_grid(
    frames: &[FrameSummary],
    buffer: &AudioBuffer,
    analysis: &TrackAnalysis,
) -> Result<Grid> {
    let sr = f64::from(buffer.sample_rate);
    let rate = sr / STFT_HOP as f64;
    let total = buffer.frames as f64;
    let first_downbeat = analysis.first_downbeat as f64;
    let onset = onset_strength(frames);
    let origin = frames.first().map_or(0.0, |f| f.center as f64);
    let to_frame = |hop: f64| origin + hop * STFT_HOP as f64;
    let to_hop = |frame: f64| (frame - origin) / STFT_HOP as f64;
    if onset.iter().all(|&v| v == 0.0) {
        return Err(Error::Analysis("structure: no onsets".into()));
    }
    let ranges = steady_ranges(&tempo_path(&onset, rate));

    let edge = REGION_EDGE_SECS * rate;
    let mut fits: Vec<PulseFit> = Vec::new();
    for (r, &(from, to, bpm)) in ranges.iter().enumerate() {
        let window = |w: usize| w as f64 * TEMPO_HOP_SECS * rate;
        let start = if r == 0 {
            to_hop(first_downbeat).max(0.0)
        } else {
            window(from) + edge
        };
        let end = if r + 1 == ranges.len() {
            onset.len() as f64
        } else {
            window(to) - edge
        };
        if end - start >= edge {
            fit_pulses(
                &onset,
                start as usize,
                (end as usize).min(onset.len()),
                bpm,
                rate,
                &mut fits,
            );
        }
    }
    let Some(&first) = fits.first() else {
        return Err(Error::Analysis("structure: no steady tempo".into()));
    };

    let changes: Vec<f64> = fits
        .windows(2)
        .map(|f| {
            // A split inside a steady range is only known to the block.
            let block = (JUMP_BLOCK_BARS * SLOTS_PER_BAR) as f64 * f[0].half_beat;
            let reach = if f[0].to == f[1].from {
                block
            } else {
                2.0 * edge
            };
            change_point(&onset, &f[0], &f[1], reach as usize) as f64
        })
        .collect();
    let pattern = |fit: &PulseFit, line: f64| {
        rhythm_pattern(
            &onset,
            line,
            fit.half_beat * SLOTS_PER_BAR as f64,
            fit.from,
            fit.to,
        )
    };
    let nearest_pulse = |fit: &PulseFit, hop: f64, lead: f64| {
        let pulse = fit.pulse + lead;
        pulse + ((hop - pulse) / fit.half_beat).round() * fit.half_beat
    };
    let first_line = to_hop(first_downbeat);
    let first_lead = first_line - nearest_pulse(&first, first_line, 0.0);
    let first_pattern = pattern(&first, first_line);
    let lead = if (0.0..ONSET_LEAD_MAX_SECS * rate).contains(&first_lead) {
        first_lead
    } else {
        ONSET_LEAD_SECS * rate
    };

    let mut regions: Vec<TempoRegion> = Vec::new();
    let mut bars: Vec<StructureBar> = Vec::new();
    for (r, fit) in fits.iter().enumerate() {
        let bar = fit.half_beat * SLOTS_PER_BAR as f64;
        let probabilities = |line: f64, agreement: &[f64; SLOTS_PER_BAR]| {
            phase_probabilities(
                frames,
                to_frame(line),
                fit.half_beat * STFT_HOP as f64,
                to_frame(fit.to as f64),
                agreement,
            )
        };
        let (mut line, phase_confidence) = if r == 0 {
            (
                first_line,
                probabilities(first_line, &[0.0; SLOTS_PER_BAR])[0],
            )
        } else {
            let same_tempo = (fit.bpm - first.bpm).abs() < SAME_TEMPO_BPM;
            let lead = if same_tempo { first_lead } else { lead };
            let line = nearest_pulse(fit, fit.from as f64 + fit.half_beat, lead);
            let agreement = pattern_agreement(&first_pattern, &pattern(fit, line));
            let (slot, clear) = clear_best(&agreement);
            if same_tempo && clear >= PATTERN_MIN_LEAD {
                (
                    line + slot as f64 * fit.half_beat,
                    (clear / PATTERN_CLEAR_LEAD).min(1.0),
                )
            } else {
                let p = probabilities(line, &agreement);
                let (slot, _) = clear_best(&p);
                (line + slot as f64 * fit.half_beat, p[slot])
            }
        };

        // Lines this close to a change still belong to the grid they are on.
        let slack = fit.half_beat;
        if let Some(open) = r.checked_sub(1).and_then(|c| changes.get(c)) {
            line += ((open - slack - line) / bar).ceil() * bar;
            if let Some(last) = bars.last_mut() {
                let gap = line - to_hop(last.end as f64);
                let start = to_frame(line).round() as u64;
                if gap.abs() < fit.half_beat / 2.0 {
                    last.end = start;
                } else {
                    let old = last.end;
                    let usual = (bar + fits[r - 1].half_beat * SLOTS_PER_BAR as f64) / 2.0;
                    let count = (gap / usual).round().max(1.0) as u64;
                    let at = |k: u64| old + (start - old) * k / count;
                    bars.extend((0..count).map(|k| StructureBar {
                        start: at(k),
                        end: at(k + 1),
                        region: None,
                    }));
                }
            }
        }
        let bar_line = |k: usize| to_frame(line + k as f64 * bar).round();
        let mut k = 0;
        loop {
            let keep = match changes.get(r) {
                Some(&change) => line + (k + 1) as f64 * bar <= change + slack,
                None => bar_line(k) + bar * STFT_HOP as f64 / 2.0 < total,
            };
            if !keep {
                break;
            }
            bars.push(StructureBar {
                start: bar_line(k) as u64,
                end: bar_line(k + 1).min(total) as u64,
                region: Some(r),
            });
            k += 1;
        }
        regions.push(TempoRegion {
            bpm: fit.bpm,
            phase_confidence,
        });
    }
    if bars.is_empty() {
        return Err(Error::Analysis("structure: no bars".into()));
    }
    Ok(Grid { bars, regions })
}

fn level_and_pitch(f: &BarFeatures) -> Vec<Vec<f64>> {
    vec![
        f.band_energy_db.to_vec(),
        f.chroma.iter().map(|c| c.sqrt()).collect(),
    ]
}

/// Bars as rows of standardized features: band levels, pitch classes, rhythm
/// pattern, each group weighted the same whatever its width.
fn standardized_rows(feats: &[BarFeatures]) -> Vec<Vec<f64>> {
    standardize(
        feats
            .iter()
            .map(|f| {
                let mut groups = level_and_pitch(f);
                groups.push(
                    f.rhythm_low
                        .iter()
                        .chain(&f.rhythm_high)
                        .map(|r| r.sqrt())
                        .collect(),
                );
                groups
            })
            .collect(),
    )
}

/// Raw features differ in scale by orders of magnitude, so distances are
/// only meaningful after scaling each dimension over the track.
fn standardize(rows: Vec<Vec<Vec<f64>>>) -> Vec<Vec<f64>> {
    let widths: Vec<usize> = rows
        .first()
        .map_or(Vec::new(), |r| r.iter().map(Vec::len).collect());
    let mut flat: Vec<Vec<f64>> = rows.into_iter().map(|r| r.concat()).collect();
    let mut dim = 0;
    for width in widths {
        for _ in 0..width {
            let (mean, sd) = mean_sd(flat.iter().map(|r| r[dim]));
            for row in &mut flat {
                row[dim] =
                    ((row[dim] - mean) / (sd + 1e-3)).clamp(-3.0, 3.0) / (width as f64).sqrt();
            }
            dim += 1;
        }
    }
    flat
}

/// Distance between the mean rows of the `window` rows before and after each
/// row's start. Near the ends the window shrinks and the distance with it.
fn change_at(rows: &[Vec<f64>], window: usize) -> Vec<f64> {
    let n = rows.len();
    let dim = rows.first().map_or(0, Vec::len);
    let mut sums = vec![vec![0.0; dim]; n + 1];
    for (i, row) in rows.iter().enumerate() {
        for d in 0..dim {
            sums[i + 1][d] = sums[i][d] + row[d];
        }
    }
    (0..n)
        .map(|i| {
            let w = window.min(i).min(n - i);
            if w < 2 {
                return 0.0;
            }
            let square: f64 = (0..dim)
                .map(|d| (sums[i + w][d] - 2.0 * sums[i][d] + sums[i - w][d]) / w as f64)
                .map(|v| v * v)
                .sum();
            (square * w as f64 / window as f64).sqrt()
        })
        .collect()
}

/// Change at each row's start; 1.0 is the track's 95th percentile.
fn relative_change(rows: &[Vec<f64>], windows: &[usize]) -> Vec<f64> {
    let mut change = vec![0.0; rows.len()];
    for &window in windows {
        change
            .iter_mut()
            .zip(change_at(rows, window))
            .for_each(|(c, v)| *c += v);
    }
    let mut sorted = change.clone();
    sorted.sort_by(f64::total_cmp);
    let strong = sorted.get(sorted.len() * 95 / 100).copied().unwrap_or(0.0);
    if strong > 1e-9 {
        change.iter_mut().for_each(|c| *c /= strong);
    } else {
        change.fill(0.0);
    }
    change
}

/// What a phrase length costs, in units of relative change.
fn length_cost(bars: usize) -> f64 {
    match bars {
        b if b % 16 == 0 => 0.0,
        b if b % 8 == 0 => 0.15,
        b if b % 4 == 0 => 0.375,
        b if b % 2 == 0 => 0.75,
        _ => 1.05,
    }
}

/// Best segmentation: its score and the first bars of every phrase but the
/// first. The last phrase is free of cost: tracks are often cut short of one.
/// Unless it is short, a phrase with an `uncounted` bar costs at most
/// [`UNCOUNTED_COST`].
fn segment(change: &[f64], uncounted: &[bool]) -> (f64, Vec<usize>) {
    let n = change.len();
    let mut last_uncounted = None;
    let mut best = vec![0.0; n + 1];
    let mut from = vec![0usize; n + 1];
    for t in 1..=n {
        if uncounted[t - 1] {
            last_uncounted = Some(t - 1);
        }
        let mut top = (f64::NEG_INFINITY, 0);
        for (u, b) in best.iter().enumerate().take(t) {
            let capped = t - u > 8 && last_uncounted.is_some_and(|l| l >= u);
            let most = if capped { UNCOUNTED_COST } else { f64::MAX };
            let score = b - if t < n {
                length_cost(t - u).min(most)
            } else {
                0.0
            };
            if score > top.0 {
                top = (score, u);
            }
        }
        best[t] = top.0 + if t < n { change[t] - MIN_CHANGE } else { 0.0 };
        from[t] = top.1;
    }
    let mut cuts = Vec::new();
    let mut t = from[n];
    while t > 0 {
        cuts.push(t);
        t = from[t];
    }
    cuts.reverse();
    (best[n], cuts)
}

fn phrases(rows: &[Vec<f64>], cuts: &[usize]) -> Vec<Phrase> {
    let mut edges = vec![0];
    edges.extend_from_slice(cuts);
    edges.push(rows.len());
    let similarity = |a: usize, b: usize, bars: usize| {
        let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
        for (x, y) in rows[a..a + bars]
            .iter()
            .flatten()
            .zip(rows[b..b + bars].iter().flatten())
        {
            ab += x * y;
            aa += x * x;
            bb += y * y;
        }
        if aa > 0.0 && bb > 0.0 {
            ab / (aa * bb).sqrt()
        } else {
            0.0
        }
    };
    edges
        .windows(2)
        .enumerate()
        .map(|(i, e)| Phrase {
            first_bar: e[0],
            bars: e[1] - e[0],
            most_similar_earlier: (0..i)
                .map(|k| {
                    let common = (e[1] - e[0]).min(edges[k + 1] - edges[k]);
                    (k, similarity(edges[k], e[0], common))
                })
                .max_by(|a, b| a.1.total_cmp(&b.1)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::analyze;

    const SR: u32 = 44_100;

    /// One phrase: its tempo at the first and after the last bar, its length,
    /// and which chord and drum pattern it plays.
    #[derive(Clone, Copy)]
    struct Part {
        bpm: (f64, f64),
        bars: usize,
        chord: usize,
        slow_drums: bool,
    }

    fn part(bpm: f64, bars: usize, chord: usize) -> Part {
        Part {
            bpm: (bpm, bpm),
            bars,
            chord,
            slow_drums: bpm < 170.0,
        }
    }

    struct Track {
        buffer: AudioBuffer,
        lines: Vec<u64>,
        phrase_bars: Vec<usize>,
    }

    fn add_hit(mono: &mut [f32], at: f64, secs: f64, amp: f64, wave: impl Fn(f64) -> f64) {
        let sr = f64::from(SR);
        for i in 0..(secs * sr) as usize {
            if let Some(s) = mono.get_mut(at as usize + i) {
                let t = i as f64 / sr;
                *s += (amp * (1.0 - t / secs) * wave(t)) as f32;
            }
        }
    }

    /// Kick on every beat, bass on some of the half beats between, a hat on
    /// every half beat and a snare at the end of the bar, so that a bar can
    /// be told from its own shift by a half beat or a beat.
    fn synth(parts: &[Part]) -> Track {
        let sr = f64::from(SR);
        let mut lines = vec![0.0];
        let mut phrase_bars = vec![0];
        let mut tempo = Vec::new();
        for p in parts {
            for b in 0..p.bars {
                let bpm = p.bpm.0 + (p.bpm.1 - p.bpm.0) * b as f64 / p.bars as f64;
                tempo.push((*p, bpm));
                lines.push(lines[lines.len() - 1] + 240.0 / bpm * sr);
            }
            phrase_bars.push(phrase_bars[phrase_bars.len() - 1] + p.bars);
        }
        let mut mono = vec![0.0f32; lines[lines.len() - 1] as usize];
        let sine = |hz: f64| move |t: f64| (std::f64::consts::TAU * hz * t).sin();
        for (i, (p, bpm)) in tempo.iter().enumerate() {
            let slot = 30.0 / bpm * sr;
            let at = |s: f64| lines[i] + s * slot;
            let (kicks, basses): (&[f64], &[f64]) = if p.slow_drums {
                (&[0.0, 3.0, 4.0], &[2.0, 6.0, 7.0])
            } else {
                (&[0.0, 2.0, 4.0, 6.0], &[1.0, 3.0, 7.0])
            };
            for &s in kicks {
                add_hit(&mut mono, at(s), 0.09, 0.6, sine(60.0));
            }
            for &s in basses {
                add_hit(&mut mono, at(s), 0.12, 0.3, sine(110.0));
            }
            for s in 0..8 {
                add_hit(&mut mono, at(f64::from(s)), 0.02, 0.1, sine(7000.0));
            }
            add_hit(&mut mono, at(7.5), 0.05, 0.2, sine(2500.0));
            for k in [0.0, 4.0, 7.0] {
                let hz = 220.0 * 2f64.powf((5.0 * p.chord as f64 % 12.0 + k) / 12.0);
                for s in 0..8 {
                    add_hit(&mut mono, at(f64::from(s)), 25.0 / bpm, 0.08, sine(hz));
                }
            }
        }
        let samples: Vec<f32> = mono.iter().flat_map(|&s| [s, s]).collect();
        Track {
            buffer: AudioBuffer {
                sample_rate: SR,
                frames: mono.len() as u64,
                samples,
            },
            lines: lines.iter().map(|&l| l as u64).collect(),
            phrase_bars,
        }
    }

    fn structure(track: &Track) -> TrackStructure {
        let analysis = analyze(&track.buffer, "synthetic").expect("analyze");
        analyze_structure(&track.buffer, &analysis).expect("structure")
    }

    /// Every bar of a steady region starts on a true bar line, and bars
    /// neither overlap nor leave a gap.
    fn assert_on_true_lines(track: &Track, found: &TrackStructure) {
        let tolerance = u64::from(SR) * 30 / 1000;
        for pair in found.bars.windows(2) {
            assert!(pair[0].start < pair[0].end);
            assert_eq!(pair[0].end, pair[1].start);
        }
        for bar in found.bars.iter().filter(|b| b.region.is_some()) {
            let off = track
                .lines
                .iter()
                .map(|l| l.abs_diff(bar.start))
                .min()
                .unwrap();
            assert!(
                off <= tolerance,
                "bar at {:.2}s is {off} frames off",
                bar.start as f64 / f64::from(SR)
            );
        }
        let unsteady = found.bars.iter().filter(|b| b.region.is_none()).count();
        assert!(
            unsteady * 10 < found.bars.len(),
            "{unsteady} bars without a tempo"
        );
    }

    fn assert_boundary_near(track: &Track, found: &TrackStructure, phrase: usize) {
        let line = track.lines[track.phrase_bars[phrase]];
        let half_bar = u64::from(SR) * 2 / 3;
        assert!(
            found
                .boundaries
                .iter()
                .any(|b| b.frame.abs_diff(line) < half_bar),
            "no boundary at phrase {phrase}, {:.1}s: {:?}",
            line as f64 / f64::from(SR),
            found
                .boundaries
                .iter()
                .map(|b| b.frame as f64 / f64::from(SR))
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn finds_phrases_of_uneven_length() {
        let track = synth(&[
            part(180.0, 16, 0),
            part(180.0, 16, 1),
            part(180.0, 4, 2),
            part(180.0, 16, 3),
            part(180.0, 8, 4),
            part(180.0, 16, 1),
            part(180.0, 16, 0),
        ]);
        let found = structure(&track);
        assert_eq!(found.tempo_regions.len(), 1);
        assert_on_true_lines(&track, &found);
        let bars: Vec<usize> = found.boundaries.iter().map(|b| b.bar).collect();
        assert_eq!(bars, [16, 32, 36, 52, 60, 76]);
        assert!(
            found.boundaries.iter().all(|b| b.confidence > 0.3),
            "{:?}",
            found.boundaries
        );
        assert_eq!(found.phrases[5].most_similar_earlier.map(|m| m.0), Some(1));
        assert_eq!(found.phrases[6].most_similar_earlier.map(|m| m.0), Some(0));
    }

    /// Bars on their true lines, none lost or added, every phrase found.
    fn assert_follows(parts: &[Part], bpm: &[f64]) {
        let track = synth(parts);
        let found = structure(&track);
        let mut regions: Vec<f64> = found.tempo_regions.iter().map(|r| r.bpm.round()).collect();
        regions.dedup();
        assert_eq!(regions, bpm);
        assert_on_true_lines(&track, &found);
        assert_eq!(found.bars.len(), track.lines.len() - 1, "{bpm:?}");
        for phrase in 1..parts.len() {
            assert_boundary_near(&track, &found, phrase);
        }
    }

    #[test]
    fn follows_an_abrupt_tempo_change_and_back() {
        std::thread::scope(|s| {
            // 177 is close enough to 180 to look like one tempo at first.
            for slow in [110.0, 130.0, 135.0, 150.0, 170.0, 177.0, 200.0] {
                s.spawn(move || {
                    let slowed = |bars, chord| Part {
                        slow_drums: true,
                        ..part(slow, bars, chord)
                    };
                    let parts = [
                        part(180.0, 16, 0),
                        part(180.0, 16, 1),
                        part(180.0, 16, 2),
                        slowed(16, 3),
                        slowed(16, 4),
                        slowed(16, 5),
                        slowed(8, 6),
                        part(180.0, 16, 2),
                        part(180.0, 16, 1),
                        part(180.0, 16, 0),
                    ];
                    assert_follows(&parts, &[180.0, slow, 180.0]);
                });
            }
        });
    }

    #[test]
    fn follows_tempo_changes_that_do_not_return_or_repeat() {
        let head = [part(180.0, 16, 0), part(180.0, 16, 1)];
        let slow = [part(130.0, 16, 3), part(130.0, 16, 4)];
        let tail = [part(180.0, 16, 2), part(180.0, 16, 0)];
        assert_follows(&[head, slow].concat(), &[180.0, 130.0]);
        assert_follows(&[slow, head, tail].concat(), &[130.0, 180.0]);
        assert_follows(
            &[head, slow, head, slow, tail].concat(),
            &[180.0, 130.0, 180.0, 130.0, 180.0],
        );
    }

    /// A slowdown of a few bars is too short to measure, but the bars after it
    /// must not keep the grid from before it.
    #[test]
    fn finds_the_bars_again_after_a_short_slowdown() {
        for bars in [1, 2, 4] {
            let track = synth(&[
                part(180.0, 16, 0),
                part(180.0, 16, 1),
                part(180.0, 16, 2),
                part(130.0, bars, 3),
                part(180.0, 16, 2),
                part(180.0, 16, 1),
                part(180.0, 16, 0),
            ]);
            let found = structure(&track);
            assert_eq!(found.tempo_regions.len(), 2, "{bars} bars");
            for bar in (0..46).chain(51 + bars..96 + bars) {
                let line = track.lines[bar];
                let off = found
                    .bars
                    .iter()
                    .map(|b| b.start.abs_diff(line))
                    .min()
                    .unwrap();
                assert!(
                    off < u64::from(SR) * 30 / 1000,
                    "{bars} bars, bar {bar}: {off} frames off"
                );
            }
        }
    }

    #[test]
    fn follows_a_gradual_tempo_change() {
        let ramp = |from, to| Part {
            bpm: (from, to),
            bars: 8,
            chord: 6,
            slow_drums: true,
        };
        let track = synth(&[
            part(180.0, 16, 0),
            part(180.0, 16, 1),
            ramp(180.0, 130.0),
            part(130.0, 16, 3),
            part(130.0, 16, 4),
            part(130.0, 16, 5),
            ramp(130.0, 180.0),
            part(180.0, 16, 1),
            part(180.0, 16, 0),
        ]);
        let found = structure(&track);
        let long: Vec<f64> = (0..found.tempo_regions.len())
            .filter(|&r| found.bars.iter().filter(|b| b.region == Some(r)).count() >= 16)
            .map(|r| found.tempo_regions[r].bpm.round())
            .collect();
        assert_eq!(long, [180.0, 130.0, 180.0]);
        // Lines are only claimed where the tempo holds.
        for p in [0, 1, 3, 4, 5, 7, 8] {
            for &line in &track.lines[track.phrase_bars[p] + 2..track.phrase_bars[p + 1] - 2] {
                let off = found
                    .bars
                    .iter()
                    .map(|b| b.start.abs_diff(line))
                    .min()
                    .unwrap();
                assert!(
                    off < u64::from(SR) * 30 / 1000,
                    "phrase {p}: {off} frames off"
                );
            }
        }
    }

    #[test]
    fn follows_a_pulse_jump_at_the_same_tempo() {
        let head = synth(&[part(180.0, 16, 0), part(180.0, 16, 1), part(180.0, 16, 2)]);
        let tail = synth(&[part(180.0, 16, 3), part(180.0, 16, 2), part(180.0, 16, 0)]);
        // A beat and a quarter of silence, as from a careless edit.
        let gap = u64::from(SR) * 60 / 180 * 5 / 4;
        let mut samples = head.buffer.samples.clone();
        samples.extend(vec![0.0; gap as usize * 2]);
        samples.extend(&tail.buffer.samples);
        let shift = head.buffer.frames + gap;
        let track = Track {
            buffer: AudioBuffer {
                sample_rate: SR,
                frames: samples.len() as u64 / 2,
                samples,
            },
            lines: head
                .lines
                .iter()
                .copied()
                .chain(tail.lines.iter().map(|l| l + shift))
                .collect(),
            phrase_bars: head.phrase_bars,
        };
        let found = structure(&track);
        assert_eq!(found.tempo_regions.len(), 2);
        assert_on_true_lines(&track, &found);
    }

    #[test]
    fn claims_no_boundary_where_nothing_changes() {
        let track = synth(&[part(180.0, 64, 0)]);
        let found = structure(&track);
        assert!(
            found.boundaries.iter().all(|b| b.confidence < 0.3),
            "{:?}",
            found.boundaries
        );
        assert_eq!(
            found.phrases.iter().map(|p| p.bars).sum::<usize>(),
            found.bars.len()
        );
    }

    #[test]
    fn rejects_an_analysis_of_other_audio_and_silence() {
        let track = synth(&[part(180.0, 32, 0)]);
        let mut analysis = analyze(&track.buffer, "synthetic").expect("analyze");
        let silence = AudioBuffer {
            sample_rate: SR,
            frames: track.buffer.frames,
            samples: vec![0.0; track.buffer.samples.len()],
        };
        assert!(analyze_structure(&silence, &analysis).is_err());
        analysis.sample_rate = 48_000;
        assert!(analyze_structure(&track.buffer, &analysis).is_err());
    }
}
