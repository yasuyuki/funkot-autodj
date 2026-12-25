//! Prepared audio held as 16-bit integers.
//!
//! A prepared track stays resident for as long as it plays or waits to play,
//! so it is stored at half the size of `f32`. Each track carries its own scale,
//! set by its peak, so samples above full scale survive and quiet tracks keep
//! the full 16-bit resolution. Reading gives `f32` back for mixing; the
//! rounding error is at most half a step, about 96 dB below the track's peak.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    data: Vec<i16>,
    /// The value of one integer step.
    scale: f32,
}

impl Pcm {
    pub fn from_f32(samples: &[f32]) -> Self {
        let peak = samples
            .iter()
            .filter(|s| s.is_finite())
            .fold(0.0f32, |peak, s| peak.max(s.abs()));
        let scale = if peak > 0.0 {
            peak / f32::from(i16::MAX)
        } else {
            1.0 / f32::from(i16::MAX)
        };
        let data = samples
            .iter()
            .map(|&s| {
                let s = if s.is_finite() { s } else { 0.0 };
                (s / scale)
                    .round()
                    .clamp(-f32::from(i16::MAX), f32::from(i16::MAX)) as i16
            })
            .collect();
        Self { data, scale }
    }

    /// Interleaved samples, not frames.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    #[inline]
    pub fn at(&self, index: usize) -> f32 {
        f32::from(self.data[index]) * self.scale
    }

    #[inline]
    pub fn get(&self, index: usize) -> Option<f32> {
        self.data.get(index).map(|&s| f32::from(s) * self.scale)
    }

    /// Writes `gain` times the samples from `start` into `dst`.
    #[inline]
    pub fn read_into(&self, start: usize, dst: &mut [f32], gain: f32) {
        // Same rounding as `at(i) * gain`, so block and per-frame reads agree bit for bit.
        let end = start + dst.len();
        for (d, &s) in dst.iter_mut().zip(&self.data[start..end]) {
            *d = f32::from(s) * self.scale * gain;
        }
    }

    pub fn to_f32(&self, range: Range<usize>) -> Vec<f32> {
        self.data[range]
            .iter()
            .map(|&s| f32::from(s) * self.scale)
            .collect()
    }

    pub fn to_vec(&self) -> Vec<f32> {
        self.to_f32(0..self.data.len())
    }

    /// Rewrites the samples as `f32` and stores them again, for tests that
    /// shape a prepared track by hand.
    #[cfg(any(test, feature = "testutil"))]
    pub fn edit(&mut self, f: impl FnOnce(&mut [f32])) {
        let mut samples = self.to_vec();
        f(&mut samples);
        *self = Self::from_f32(&samples);
    }

    /// The stored integers and the value of one step, for content hashes.
    pub fn raw(&self) -> (&[i16], f32) {
        (&self.data, self.scale)
    }
}

/// Interleaved stereo that analysis reads a window at a time, whether it is
/// held as `f32` or as [`Pcm`].
pub trait Interleaved {
    /// Interleaved samples, not frames.
    fn sample_count(&self) -> usize;
    fn window(&self, range: Range<usize>) -> Cow<'_, [f32]>;
}

impl Interleaved for [f32] {
    fn sample_count(&self) -> usize {
        self.len()
    }
    fn window(&self, range: Range<usize>) -> Cow<'_, [f32]> {
        Cow::Borrowed(&self[range])
    }
}

impl Interleaved for Vec<f32> {
    fn sample_count(&self) -> usize {
        self.len()
    }
    fn window(&self, range: Range<usize>) -> Cow<'_, [f32]> {
        Cow::Borrowed(&self[range])
    }
}

impl Interleaved for Pcm {
    fn sample_count(&self) -> usize {
        self.len()
    }
    fn window(&self, range: Range<usize>) -> Cow<'_, [f32]> {
        Cow::Owned(self.to_f32(range))
    }
}

impl<T: Interleaved + ?Sized> Interleaved for Arc<T> {
    fn sample_count(&self) -> usize {
        (**self).sample_count()
    }
    fn window(&self, range: Range<usize>) -> Cow<'_, [f32]> {
        (**self).window(range)
    }
}

impl FromIterator<f32> for Pcm {
    fn from_iter<I: IntoIterator<Item = f32>>(iter: I) -> Self {
        Self::from_f32(&iter.into_iter().collect::<Vec<_>>())
    }
}

impl From<Vec<f32>> for Pcm {
    fn from(samples: Vec<f32>) -> Self {
        Self::from_f32(&samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_error_is_within_half_a_step_of_the_peak() {
        let samples: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.013).sin() * 1.7).collect();
        let pcm = Pcm::from_f32(&samples);
        let peak = samples.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        let step = peak / f32::from(i16::MAX);
        for (i, &s) in samples.iter().enumerate() {
            assert!(
                (pcm.at(i) - s).abs() <= step * 0.5 + f32::EPSILON * peak,
                "sample {i}"
            );
        }
        assert_eq!(pcm.len(), samples.len());
    }

    #[test]
    fn samples_above_full_scale_are_kept() {
        let pcm = Pcm::from_f32(&[1.25, -1.25, 0.5]);
        assert!((pcm.at(0) - 1.25).abs() < 1e-4);
        assert!((pcm.at(1) + 1.25).abs() < 1e-4);
    }

    #[test]
    fn silence_and_non_finite_samples_read_as_zero() {
        let pcm = Pcm::from_f32(&[0.0, f32::NAN, f32::INFINITY, 0.0]);
        assert_eq!(pcm.to_vec(), vec![0.0; 4]);
    }

    #[test]
    fn read_into_applies_gain() {
        let pcm = Pcm::from_f32(&[0.5, -0.25, 1.0, 0.0]);
        let mut out = [0.0f32; 2];
        pcm.read_into(1, &mut out, 2.0);
        assert!((out[0] + 0.5).abs() < 1e-4 && (out[1] - 2.0).abs() < 1e-4);
    }
}
