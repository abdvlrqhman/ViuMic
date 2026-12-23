//! Clock-drift correction. The mic and the cable run on separate clocks (measured: a laptop mic
//! 54 ppm slower than VB-CABLE), so the output buffer slowly drains until the voice cuts out, or
//! fills until audio must be dropped. This inserts or drops single, crossfaded samples to hold
//! the buffer at its target instead. Adds no delay.

use crate::HOP;
use anyhow::Result;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, FixedAsync, Resampler, Slip};

/// Smoothing of the measured buffer level, per hop (~2 s): device callbacks jitter by 10 ms.
const SMOOTH: f32 = 0.005;
/// Speed change per sample of error: closes an error in ~10 s, slow enough not to oscillate.
const GAIN: f32 = 2e-6;
/// Largest speed change (0.1%). Real clocks differ by far less.
const MAX: f32 = 1e-3;

pub(crate) struct DriftCorrector {
    slip: Slip<f32>,
    /// Smoothed distance from the target level, in samples.
    error: f32,
    out: Vec<f32>,
}

impl DriftCorrector {
    pub(crate) fn new() -> Result<Self> {
        let slip = Slip::new(HOP, 1, FixedAsync::Input)?;
        Ok(Self {
            out: vec![0.0; slip.output_frames_max()],
            slip,
            error: 0.0,
        })
    }

    /// `missing`: how many samples the output buffer is short of its target right now (negative
    /// when it holds too many). Returns the hop, a sample longer or shorter when needed.
    pub(crate) fn run(&mut self, hop: &[f32; HOP], missing: f32) -> Result<&[f32]> {
        self.error += SMOOTH * (missing - self.error);
        let ratio = 1.0 + (self.error * GAIN).clamp(-MAX, MAX) as f64;
        self.slip.set_resample_ratio(ratio, false)?;
        let frames = self.out.len();
        let input = InterleavedSlice::new(&hop[..], 1, HOP)?;
        let mut output = InterleavedSlice::new_mut(&mut self.out, 1, frames)?;
        let (_, written) = self.slip.process_into_buffer(&input, &mut output, None)?;
        Ok(&self.out[..written])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PRIME_START, Player, SAMPLE_RATE, Shared, headroom, target_headroom};
    use rtrb::RingBuffer;
    use std::sync::atomic::Ordering::Relaxed;

    /// 15 minutes of a mic feeding an output whose clock is `ppm` faster, both with uneven
    /// callbacks. Returns the engine state and the largest jump between two output samples.
    fn play(ppm: f64, correct: bool) -> (Shared, f32) {
        let sh = Shared::default();
        sh.prime.store(PRIME_START as u32, Relaxed);
        let (mut tx, rx) = RingBuffer::<f32>::new(SAMPLE_RATE as usize);
        let mut player = Player { rx, priming: true };
        let mut drift = DriftCorrector::new().unwrap();
        let mut rng = 1u32;
        let mut jitter = || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (rng >> 16) as f64 / 65536.0 * 0.003
        };
        let hop_s = HOP as f64 / SAMPLE_RATE as f64;
        let step = std::f32::consts::TAU * 200.0 / SAMPLE_RATE as f32;
        let (mut phase, mut last, mut jump) = (0f32, 0f32, 0f32);
        let (mut pulls, mut pulled_at) = (0u32, 0.0);
        let mut next_pull = 0.004;
        for k in 0..90_000 {
            let now = k as f64 * hop_s + jitter();
            while next_pull <= now {
                player.fill(&sh, HOP, |_, s| {
                    // The very first sample after priming starts mid-wave; skip silence.
                    if last != 0.0 || s.abs() < 0.03 {
                        jump = jump.max((s - last).abs());
                    }
                    last = s;
                });
                pulled_at = next_pull;
                pulls += 1;
                next_pull = 0.004 + pulls as f64 * hop_s / (1.0 + ppm * 1e-6) + jitter();
            }
            let hop: [f32; HOP] = std::array::from_fn(|_| {
                phase = (phase + step) % std::f32::consts::TAU;
                0.5 * phase.sin()
            });
            let queued = tx.buffer().capacity() - tx.slots();
            let missing = target_headroom(&sh) - headroom(queued, (now - pulled_at) as f32);
            let out = if correct {
                drift.run(&hop, missing).unwrap()
            } else {
                &hop
            };
            for &s in out {
                tx.push(s).unwrap();
            }
            sh.buffered.fetch_max(queued as u32, Relaxed);
        }
        (sh, jump)
    }

    #[test]
    fn drifting_clocks_never_cut_the_voice() {
        for ppm in [-300.0, -54.0, 0.0, 54.0, 300.0] {
            let (sh, jump) = play(ppm, true);
            assert_eq!(
                sh.underruns.load(Relaxed),
                0,
                "{ppm} ppm: the voice was cut"
            );
            let most = sh.buffered.load(Relaxed) as usize;
            assert!(most <= PRIME_START + 2 * HOP, "{ppm} ppm: {most} queued");
            // A 200 Hz sine at 0.5 moves at most 0.0131 per sample: more would be a click.
            assert!(jump < 0.027, "{ppm} ppm: jump of {jump}");
        }
        // The bug this fixes, at the drift measured on a real laptop.
        assert!(play(54.0, false).0.underruns.load(Relaxed) > 0);
    }
}
