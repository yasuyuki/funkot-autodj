// The element layout and the adaptive prediction follow Symphonia's
// symphonia-codec-alac 0.6.1, Copyright (c) 2019-2026 The Project Symphonia
// Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fast path for the ALAC packets found in practice: one mono or stereo
//! compressed element, 16–24 bit.
//!
//! [`PacketDecoder::decode`] returns `None` for anything else, including a
//! packet it finds damaged, and the caller hands that packet to Symphonia.
//! Every accepted packet decodes to the same samples as Symphonia.

const TAG_SCE: u32 = 0;
const TAG_CPE: u32 = 1;
const MAX_FRAME_LENGTH: usize = 4096 * 16;

pub(crate) struct PacketDecoder {
    frame_length: usize,
    bit_depth: u32,
    pb: u32,
    mb: u32,
    kb: u32,
    channels: usize,
    planes: [Vec<i32>; 2],
    tail: Vec<u16>,
}

impl PacketDecoder {
    /// `cookie` is the codec's extra data. Only the bare 24-byte form is
    /// accepted: it is what ISO BMFF demuxing yields for mono and stereo.
    pub(crate) fn new(cookie: &[u8]) -> Option<Self> {
        let cookie: &[u8; 24] = cookie.try_into().ok()?;
        let frame_length = u32::from_be_bytes(cookie[..4].try_into().ok()?) as usize;
        let (version, bit_depth, channels) = (cookie[4], u32::from(cookie[5]), cookie[9]);
        if version != 0
            || !(16..=24).contains(&bit_depth)
            || !(1..=2).contains(&channels)
            || !(1..=MAX_FRAME_LENGTH).contains(&frame_length)
        {
            return None;
        }
        Some(Self {
            frame_length,
            bit_depth,
            pb: u32::from(cookie[6]),
            mb: u32::from(cookie[7]),
            kb: u32::from(cookie[8]),
            channels: usize::from(channels),
            planes: [vec![0; frame_length], vec![0; frame_length]],
            tail: vec![0; frame_length * 2],
        })
    }

    /// Append the packet to `out` as interleaved stereo. `out` is untouched
    /// when the result is `None`.
    pub(crate) fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Option<()> {
        let mut bits = Bits {
            data: packet,
            pos: 0,
        };
        let stereo = self.channels == 2;
        if bits.read(3) != if stereo { TAG_CPE } else { TAG_SCE } {
            return None;
        }
        bits.read(4); // element instance
        if bits.read(12) != 0 {
            return None;
        }
        let partial = bits.read(1) == 1;
        let shift = 8 * bits.read(2);
        let uncompressed = bits.read(1) == 1;
        if uncompressed || shift >= self.bit_depth {
            return None;
        }
        let frames = if partial {
            bits.read(32) as usize
        } else {
            self.frame_length
        };
        if frames > self.frame_length {
            return None;
        }
        let bps = self.bit_depth - shift + u32::from(stereo);
        let mix_shift = bits.read(8);
        let mix_weight = bits.read(8) as u8 as i8;
        if mix_shift > 31 || (!stereo && (mix_shift != 0 || mix_weight != 0)) {
            return None;
        }

        let mut predictors = [Predictor::default(); 2];
        for p in &mut predictors[..self.channels] {
            *p = Predictor::read(&mut bits, self.pb)?;
        }
        let tail = &mut self.tail[..if shift > 0 { frames * self.channels } else { 0 }];
        for v in tail.iter_mut() {
            *v = bits.read(shift) as u16;
        }
        for (p, plane) in predictors.iter_mut().zip(&mut self.planes[..self.channels]) {
            let plane = &mut plane[..frames];
            read_residuals(&mut bits, plane, p.pb_factor, self.mb, self.kb, bps);
            p.run(plane, bps);
        }
        if bits.pos > packet.len() * 8 {
            return None;
        }

        let [left, right] = &mut self.planes;
        let (left, right) = (&mut left[..frames], &mut right[..frames]);
        if stereo && mix_weight != 0 {
            let weight = i32::from(mix_weight);
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                *l = l
                    .wrapping_add(*r)
                    .wrapping_sub(r.wrapping_mul(weight) >> mix_shift);
                *r = l.wrapping_sub(*r);
            }
        }
        if shift > 0 {
            for (c, plane) in [&mut *left, &mut *right][..self.channels]
                .iter_mut()
                .enumerate()
            {
                for (s, v) in plane
                    .iter_mut()
                    .zip(tail[c..].iter().step_by(self.channels))
                {
                    *s = (*s << shift) | i32::from(*v);
                }
            }
        }
        // Wrap to the bit depth as the 32-bit output buffer of Symphonia does.
        let up = 32 - self.bit_depth;
        let sample = |s: i32| (s << up) as f32 * (1.0 / 2_147_483_648.0);
        if stereo {
            out.extend(
                left.iter()
                    .zip(&*right)
                    .flat_map(|(&l, &r)| [sample(l), sample(r)]),
            );
        } else {
            out.extend(left.iter().flat_map(|&s| [sample(s); 2]));
        }
        Some(())
    }
}

/// MSB-first bit reader. Reads past the end yield zeros; the caller compares
/// `pos` with the packet length once at the end.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    /// The next bits, left-aligned; at least 57 are valid.
    #[inline(always)]
    fn peek(&self) -> u64 {
        let at = self.pos >> 3;
        let word = match self.data.get(at..at + 8) {
            Some(b) => u64::from_be_bytes(b.try_into().unwrap()),
            None => {
                let mut b = [0u8; 8];
                let rest = self.data.get(at..).unwrap_or(&[]);
                b[..rest.len()].copy_from_slice(rest);
                u64::from_be_bytes(b)
            }
        };
        word << (self.pos & 7)
    }

    /// `n` must be in `1..=32`.
    #[inline(always)]
    fn read(&mut self, n: u32) -> u32 {
        let v = (self.peek() >> (64 - n)) as u32;
        self.pos += n as usize;
        v
    }

    #[inline(always)]
    fn rice(&mut self, k: u32, bps: u32) -> u32 {
        let word = self.peek();
        let prefix = (!word).leading_zeros();
        if prefix > 8 {
            self.pos += 9 + bps as usize;
            return ((word << 9) >> (64 - bps)) as u32;
        }
        let word = word << (prefix + 1);
        self.pos += prefix as usize + 1;
        if k < 2 {
            return prefix * k;
        }
        let base = (prefix << k) - prefix;
        let suffix = (word >> (64 - k)) as u32;
        // A suffix below 2 is coded in one bit less.
        self.pos += k as usize - usize::from(suffix < 2);
        base + suffix.saturating_sub(1)
    }
}

fn read_residuals(bits: &mut Bits, out: &mut [i32], pb: u32, mb: u32, kb: u32, bps: u32) {
    let mut mean = mb;
    let mut sign_toggle = 0;
    let mut i = 0;
    while i < out.len() {
        let k = (31 - ((mean >> 9) + 3).leading_zeros()).min(kb);
        let val = bits.rice(k, bps).wrapping_add(sign_toggle);
        out[i] = (val >> 1) as i32 ^ -((val & 1) as i32);
        i += 1;
        sign_toggle = 0;
        mean = if val > 0xffff {
            0xffff
        } else {
            mean.wrapping_add(pb.wrapping_mul(val))
                .wrapping_sub(pb.wrapping_mul(mean) >> 9)
        };
        if mean < 128 && i < out.len() {
            let k = (mean.leading_zeros() - 24 + ((mean + 16) >> 6)).min(kb);
            let zeros = bits.rice(k, 16);
            sign_toggle = u32::from(zeros < 0xffff);
            mean = 0;
            let end = (i + zeros as usize).min(out.len());
            out[i..end].fill(0);
            i = end;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Predictor {
    mode: u32,
    shift: u32,
    pb_factor: u32,
    order: usize,
    /// Oldest sample first, the reverse of the bitstream order.
    coeffs: [i32; 32],
}

impl Predictor {
    fn read(bits: &mut Bits, pb: u32) -> Option<Self> {
        let mode = bits.read(4);
        let shift = bits.read(4);
        let pb_factor = (bits.read(3) * pb) >> 2;
        let order = bits.read(5) as usize;
        if mode != 0 && mode != 15 {
            return None;
        }
        let mut coeffs = [0; 32];
        for c in coeffs[..order].iter_mut().rev() {
            *c = i32::from(bits.read(16) as u16 as i16);
        }
        Some(Self {
            mode,
            shift,
            pb_factor,
            order,
            coeffs,
        })
    }

    fn run(&mut self, out: &mut [i32], bps: u32) {
        if self.order == 0 {
            return;
        }
        let clip = 32 - bps;
        if self.order == 31 || self.mode == 15 {
            accumulate(out, clip);
        }
        let warm = out.len().min(self.order + 1);
        accumulate(&mut out[..warm], clip);
        match self.order {
            4 => self.fir_fixed::<4>(out, clip),
            5 => self.fir_fixed::<5>(out, clip),
            6 => self.fir_fixed::<6>(out, clip),
            7 => self.fir_fixed::<7>(out, clip),
            8 => self.fir_fixed::<8>(out, clip),
            _ => fir(&mut self.coeffs[..self.order], self.shift, out, clip),
        }
    }

    /// [`fir`] for the orders encoders use, without its unpredictable break.
    ///
    /// Each step moves the residual towards zero by a magnitude that is never
    /// negative, so "the loop has not stopped before tap `j`" is the same as
    /// "the magnitudes before `j` sum to less than the residual". With at most
    /// eight taps and 25-bit samples that sum fits an `i32`.
    fn fir_fixed<const N: usize>(&mut self, out: &mut [i32], clip: u32) {
        let mut coeffs: [i32; N] = self.coeffs[..N].try_into().unwrap();
        let shift = self.shift;
        let round = (1 << shift) >> 1;
        let Some((past, rest)) = out.split_at_mut_checked(N + 1) else {
            return;
        };
        let mut base = past[0];
        let mut past: [i32; N] = past[1..].try_into().unwrap();
        for s in rest {
            let residual = *s;
            let diff = past.map(|p| base.wrapping_sub(p));
            let mut sum = round;
            for j in 0..N {
                sum = coeffs[j]
                    .wrapping_mul(diff[j].wrapping_neg())
                    .wrapping_add(sum);
            }
            *s = (residual.wrapping_add(base).wrapping_add(sum >> shift) << clip) >> clip;

            let direction = residual.signum();
            // `>>` floors, so a negative residual moves by the ceiling.
            let bias = (residual >> 31) & ((1 << shift) - 1);
            let left = residual.wrapping_abs();
            let mut moved = 0i32;
            for j in 0..N {
                let running = -i32::from(moved < left);
                coeffs[j] = coeffs[j].wrapping_sub((diff[j].signum() * direction) & running);
                let step = diff[j].wrapping_abs().wrapping_add(bias) >> shift;
                moved = moved.wrapping_add(step.wrapping_mul(1 + j as i32));
            }

            base = past[0];
            for j in 1..N {
                past[j - 1] = past[j];
            }
            past[N - 1] = *s;
        }
    }
}

fn accumulate(out: &mut [i32], clip: u32) {
    for i in 1..out.len() {
        out[i] = (out[i].wrapping_add(out[i - 1]) << clip) >> clip;
    }
}

/// Adaptive prediction for any order.
fn fir(coeffs: &mut [i32], shift: u32, out: &mut [i32], clip: u32) {
    let order = coeffs.len();
    let round = (1 << shift) >> 1;
    for i in order + 1..out.len() {
        let (past, rest) = out.split_at_mut(i);
        let past = &past[i - order - 1..];
        let base = past[0];
        let past = &past[1..][..order];
        let mut residual = rest[0];
        let mut sum = round;
        for (c, s) in coeffs.iter().zip(past) {
            sum = c.wrapping_mul(s.wrapping_sub(base)).wrapping_add(sum);
        }
        rest[0] = (residual.wrapping_add(base).wrapping_add(sum >> shift) << clip) >> clip;
        if residual == 0 {
            continue;
        }
        let direction = residual.signum();
        for (j, (c, s)) in coeffs.iter_mut().zip(past).enumerate() {
            let diff = base.wrapping_sub(*s);
            let sign = diff.signum().wrapping_mul(direction);
            *c = c.wrapping_sub(sign);
            let step = sign.wrapping_mul(diff) >> shift;
            residual = residual.wrapping_sub((1 + j as i32).wrapping_mul(step));
            if residual.wrapping_mul(direction) <= 0 {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::codecs::audio::well_known::CODEC_ID_ALAC;
    use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
    use symphonia::core::codecs::registry::RegisterableAudioDecoder;
    use symphonia::core::packet::PacketRef;
    use symphonia::core::units::{Duration, Timestamp};
    use symphonia::default::codecs::AlacDecoder;

    const FRAME_LENGTH: u32 = 512;

    struct Rng(u64);

    impl Rng {
        /// Uniform in `0..n`.
        fn below(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 32) % u64::from(n)) as u32
        }
    }

    #[derive(Default)]
    struct Writer(Vec<bool>);

    impl Writer {
        fn put(&mut self, value: u32, bits: u32) {
            self.0.extend((0..bits).rev().map(|b| value >> b & 1 == 1));
        }

        fn bytes(self) -> Vec<u8> {
            self.0
                .chunks(8)
                .map(|c| {
                    c.iter()
                        .enumerate()
                        .fold(0, |b, (i, &bit)| b | u8::from(bit) << (7 - i))
                })
                .collect()
        }
    }

    fn cookie(bit_depth: u8, channels: u8) -> Vec<u8> {
        let mut c = FRAME_LENGTH.to_be_bytes().to_vec();
        c.extend([0, bit_depth, 40, 10, 14, channels, 0, 255]);
        c.extend([0; 8]);
        c.extend(44_100u32.to_be_bytes());
        c
    }

    /// A packet with a valid header. Any bit string is a valid residual
    /// stream, so the residuals are random; `zeros` thins out the ones, which
    /// shrinks the values and brings up runs of zeros.
    fn packet(rng: &mut Rng, bit_depth: u8, channels: u8, order: u32, zeros: bool) -> Vec<u8> {
        let mut w = Writer::default();
        w.put(u32::from(channels == 2), 3);
        w.put(0, 4 + 12);
        let partial = rng.below(4) == 0;
        w.put(u32::from(partial), 1);
        let shift = if bit_depth > 16 { rng.below(2) } else { 0 };
        w.put(shift, 2);
        w.put(0, 1);
        let frames = if partial {
            rng.below(FRAME_LENGTH + 1)
        } else {
            FRAME_LENGTH
        };
        if partial {
            w.put(frames, 32);
        }
        w.put(if channels == 2 { rng.below(8) } else { 0 }, 8);
        w.put(
            if channels == 2 {
                rng.below(7).wrapping_sub(3) & 0xff
            } else {
                0
            },
            8,
        );
        for _ in 0..channels {
            w.put(if rng.below(8) == 0 { 15 } else { 0 }, 4);
            w.put(6 + rng.below(6), 4);
            w.put(1 + rng.below(7), 3);
            w.put(order, 5);
            for _ in 0..order {
                w.put(rng.below(2048).wrapping_sub(1024) & 0xffff, 16);
            }
        }
        for _ in 0..frames * u32::from(channels) * 40 {
            let one = if zeros {
                rng.below(8) == 0
            } else {
                rng.below(2) == 0
            };
            w.0.push(one);
        }
        w.bytes()
    }

    fn reference(cookie: &[u8]) -> Box<dyn AudioDecoder> {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_ALAC)
            .with_extra_data(cookie.into());
        AlacDecoder::try_registry_new(&params, &AudioDecoderOptions::default()).unwrap()
    }

    fn reference_decode(decoder: &mut dyn AudioDecoder, data: &[u8]) -> Option<Vec<f32>> {
        let packet = PacketRef::new(
            0,
            Timestamp::ZERO,
            Duration::from(u64::from(FRAME_LENGTH)),
            data,
        );
        let decoded = decoder.decode_ref(&packet).ok()?;
        let mut samples = Vec::new();
        decoded.copy_to_vec_interleaved(&mut samples);
        if decoded.spec().channels().count() == 1 {
            samples = samples.iter().flat_map(|&s| [s; 2]).collect();
        }
        Some(samples)
    }

    #[test]
    fn accepted_packets_decode_exactly_like_symphonia() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for (bit_depth, channels) in [(16, 1), (16, 2), (20, 2), (24, 1), (24, 2)] {
            let cookie = cookie(bit_depth, channels);
            let mut fast = PacketDecoder::new(&cookie).unwrap();
            let mut slow = reference(&cookie);
            for order in 0..32 {
                for case in 0..6 {
                    let data = packet(&mut rng, bit_depth, channels, order, case % 2 == 0);
                    let mut got = Vec::new();
                    fast.decode(&data, &mut got)
                        .expect("a well-formed packet takes the fast path");
                    let want = reference_decode(&mut *slow, &data).unwrap();
                    assert!(
                        got.iter()
                            .map(|s| s.to_bits())
                            .eq(want.iter().map(|s| s.to_bits())),
                        "{bit_depth}-bit {channels}ch order {order} case {case}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_cut_packet_gets_the_same_answer_as_symphonia() {
        let mut rng = Rng(7);
        let cookie = cookie(16, 2);
        let mut fast = PacketDecoder::new(&cookie).unwrap();
        let mut slow = reference(&cookie);
        let data = packet(&mut rng, 16, 2, 8, false);
        let mut refused = 0;
        for len in 0..data.len() {
            let mut out = vec![0.5];
            let accepted = fast.decode(&data[..len], &mut out).is_some();
            let want = reference_decode(&mut *slow, &data[..len]);
            assert_eq!(accepted, want.is_some(), "{len} bytes");
            // A refused packet leaves no samples behind.
            assert_eq!(out[1..], want.unwrap_or_default(), "{len} bytes");
            refused += usize::from(!accepted);
        }
        assert!(
            refused > 40,
            "the header alone is longer than {refused} bytes"
        );
    }

    #[test]
    fn unusual_streams_are_left_to_symphonia() {
        let mut rng = Rng(7);
        let mut fast = PacketDecoder::new(&cookie(16, 2)).unwrap();
        let mut uncompressed = packet(&mut rng, 16, 2, 8, false);
        uncompressed[2] |= 0x02;
        assert!(fast.decode(&uncompressed, &mut Vec::new()).is_none());
        for refused in [cookie(32, 2), cookie(16, 6), vec![0; 10]] {
            assert!(PacketDecoder::new(&refused).is_none());
        }
    }
}
