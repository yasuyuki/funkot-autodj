//! Incremental equivalent of the default Signalsmith exact + rubato pipeline.
use super::*;

/// Keep one stretch state through the final flush. The consumer sees only
/// delay-compensated output, never the padding used by either filter.
pub(crate) fn render(
    input: Vec<f32>,
    rate: u32,
    output_rate: u32,
    speed: f64,
    mut progress: impl FnMut(&[f32], usize) -> Result<()>,
) -> Result<Vec<f32>> {
    let n = input.len() / 2;
    let m = (n as f64 / speed).round() as usize;
    let fallback = |x| render_track_owned(x, rate, output_rate, speed, PitchMode::Preserve);
    if rate == 0
        || output_rate == 0
        || !speed.is_finite()
        || speed <= 0.0
        || (speed - 1.0).abs() < 1e-12
    {
        return fallback(input);
    }
    let mut stretch = signalsmith_stretch::Stretch::preset_default(2, rate);
    let (il, ol) = (stretch.input_latency(), stretch.output_latency());
    // presetDefault configures a 30 ms analysis hop. Only split at these
    // boundaries so each input offset is rounded on the original track grid.
    let hop = (rate as f64 * 0.03) as usize;
    if hop == 0 || n < il || m < 2 * ol || n < m / hop {
        return fallback(input);
    }
    let mut fft = if rate == output_rate {
        None
    } else {
        Some(
            Fft::<f32>::new(
                rate as usize,
                output_rate as usize,
                1024,
                2,
                FixedSync::Input,
            )
            .map_err(|e| Error::Stretch(e.to_string()))?,
        )
    };
    let mut skip = fft.as_ref().map_or(0, |r| r.output_delay());
    let target = fft
        .as_ref()
        .map_or(m, |r| (r.resample_ratio() * m as f64).ceil() as usize);
    let mut out = Vec::with_capacity(2 * target);
    let mut pending = Vec::new();
    let mut padded = Vec::new();
    // exact() divides two Sample values before promoting the ratio to double.
    stretch.seek(&input[..2 * il], (n as f32 / m as f32) as f64);
    let (mut a, mut b) = (0usize, 0usize);
    let mut folded = false;
    while b < m {
        let end = (b + hop).min(m);
        let next = if end == m {
            n
        } else {
            ((end as f32 * n as f32 / m as f32).round() as usize).min(n)
        };
        let src = &input[2 * (a + il).min(n)..2 * (next + il).min(n)];
        let src = if next + il > n {
            padded.clear();
            padded.extend_from_slice(src);
            padded.resize(2 * (next - a), 0.0);
            &padded[..]
        } else {
            src
        };
        let start = pending.len();
        pending.resize(start + 2 * (end - b), 0.0);
        stretch.process(src, &mut pending[start..]);
        (a, b) = (next, end);
        if !folded {
            if b < 2 * ol {
                continue;
            }
            for i in 0..ol {
                for c in 0..2 {
                    pending[2 * (ol + i) + c] -= pending[2 * (ol - 1 - i) + c];
                }
            }
            pending.drain(..2 * ol);
            folded = true;
        }
        if b == m {
            let pos = pending.len();
            pending.resize(pos + 2 * ol, 0.0);
            stretch.flush(&mut pending[pos..]);
        }
        let old = out.len();
        if let Some(r) = &mut fft {
            while out.len() < 2 * target {
                let k = r.input_frames_next();
                if pending.len() < 2 * k {
                    if b != m {
                        break;
                    }
                    pending.resize(2 * k, 0.0);
                }
                let buf = InterleavedSlice::new(&pending[..2 * k], 2, k)
                    .map_err(|e| Error::Stretch(e.to_string()))?;
                let v = r
                    .process(&buf, None)
                    .map_err(|e| Error::Stretch(e.to_string()))?
                    .take_data();
                let trim = skip.min(v.len() / 2);
                skip -= trim;
                let count = (v.len() - 2 * trim).min(2 * target - out.len());
                out.extend_from_slice(&v[2 * trim..2 * trim + count]);
                pending.drain(..2 * k);
            }
        } else {
            out.append(&mut pending);
        }
        if !out[old..].iter().all(|s| s.is_finite()) {
            return Err(Error::Stretch("non-finite streaming output".into()));
        }
        if b < m && out.len() > old {
            progress(&out, target)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_matches_exact_including_tail() {
        for (rate, dst) in [
            (44100, 48000),
            (48000, 48000),
            (8000, 48000),
            (48000, 44100),
        ] {
            let x: Vec<_> = (0..2 * (rate * 3 + 37))
                .map(|i| (i as f32 * 0.037).sin())
                .collect();
            for speed in [0.93, 1.1000170441637396] {
                let expected = render_track(&x, rate, dst, speed, PitchMode::Preserve).unwrap();
                let mut seen = 0;
                let actual = render(x.clone(), rate, dst, speed, |chunk, _| {
                    assert!(chunk.len() > seen && chunk.len() < expected.len());
                    seen = chunk.len();
                    Ok(())
                })
                .unwrap();
                assert!(seen > 0);
                assert_eq!(actual.len(), expected.len());
                assert!(
                    actual == expected,
                    "{rate} -> {dst} speed {speed}, first diff {:?}",
                    actual.iter().zip(&expected).position(|(a, b)| a != b)
                );
            }
        }
    }
}
