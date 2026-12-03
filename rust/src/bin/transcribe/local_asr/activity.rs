//! Positive acoustic evidence for one live PCM window, independent of decoder scores.
use super::{SAMPLE_RATE, STEP_MS, features::FFT};
use std::{collections::VecDeque, ops::Range};

const SAMPLES_PER_MS: usize = SAMPLE_RATE / 1_000;
const BIN_HZ: f32 = SAMPLE_RATE as f32 / FFT as f32;
const VOICE_HZ: usize = 4_000;
const PITCH_STRIDE: usize = 4;
const PITCH_RATE: usize = SAMPLE_RATE / PITCH_STRIDE;
const MAX_LAG: usize = 58;
// Pitch is PITCH_RATE / lag; include room for interpolation, and leave index zero unused.
const ORDERS: usize = 1 + (VOICE_HZ * (MAX_LAG + 1)).div_ceil(PITCH_RATE);
type Harmonics = [f32; ORDERS];
const MIN_VOICED_FRAMES: usize = 4;
const MAX_FRAME_GAP: usize = 20 * SAMPLES_PER_MS;
const CONTRAST_WINDOW: usize = 110 * SAMPLES_PER_MS;
const EDGE_CONTEXT_MS: u64 = 180;

#[derive(Default)]
pub(super) struct Activity {
    recent: VecDeque<VoiceFrame>,
    spans: Vec<Range<u64>>,
}

struct VoiceFrame {
    center: usize,
    harmonics: Harmonics,
}

impl Activity {
    pub(super) fn observe(&mut self, pcm: &[i16], center: usize, powers: &[f32]) {
        let Some(harmonics) = harmonic_profile(pcm, center, powers) else {
            return;
        };
        // Allow one missed frame between voiced frames, but don't accumulate isolated taps.
        if self
            .recent
            .back()
            .is_some_and(|f| center - f.center > MAX_FRAME_GAP)
        {
            self.recent.clear();
        }
        while self
            .recent
            .front()
            .is_some_and(|f| center - f.center > CONTRAST_WINDOW)
        {
            self.recent.pop_front();
        }
        self.recent.push_back(VoiceFrame { center, harmonics });
        let n = self.recent.len();
        if n < MIN_VOICED_FRAMES
            || !articulation(
                &self.recent[0],
                &self.recent[1],
                &self.recent[n - 2],
                &self.recent[n - 1],
            )
        {
            return;
        }
        // Features passes only complete FFTs over real PCM. Each one observes
        // 25 ms, not just the 10 ms hop. This matters at the first and last
        // timestamp tick, where no frame centered outside the chunk can help.
        let left = self.recent[0].center - FFT / 2;
        let right = center + FFT / 2;
        let first = &pcm[left..left + FFT];
        let last = &pcm[right - FFT..right];
        // A vowel inside a frame does not support words in a flat prefix or
        // suffix of that frame. No loudness threshold; round both bounds inward.
        let flat_head = first.iter().take_while(|&&s| s == first[0]).count();
        let flat_tail = last
            .iter()
            .rev()
            .take_while(|&&s| s == last[FFT - 1])
            .count();
        let start = (left + flat_head).div_ceil(SAMPLES_PER_MS) as u64;
        let end = ((right - flat_tail) / SAMPLES_PER_MS) as u64;
        if let Some(last) = self.spans.last_mut().filter(|last| last.end >= start) {
            last.end = end;
        } else {
            self.spans.push(start..end);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub(super) fn supported_bounds(&self, decoded: Range<u64>) -> Option<Range<u64>> {
        if decoded.is_empty() {
            return None;
        }
        let first = self.spans.partition_point(|span| span.end <= decoded.start);
        let mut first_voiced = None;
        let mut last_voiced = 0;
        let mut overlap = 0;
        for span in &self.spans[first..] {
            if span.start >= decoded.end {
                break;
            }
            let start = span.start.max(decoded.start);
            let end = span.end.min(decoded.end);
            first_voiced.get_or_insert(start);
            last_voiced = end;
            overlap += end - start;
        }
        // Require real overlap, not just a nearby utterance. A short, clipped
        // timestamp can use half its own duration instead of a full 20 ms tick.
        if overlap < STEP_MS.min((decoded.end - decoded.start).div_ceil(2)) {
            return None;
        }
        // Leave room for unvoiced consonants and timestamp error, but not for an
        // open-ended segment to claim the rest of a silent window.
        Some(
            decoded
                .start
                .max(first_voiced?.saturating_sub(EDGE_CONTEXT_MS))
                ..decoded.end.min(last_voiced + EDGE_CONTEXT_MS),
        )
    }
}

fn harmonic_profile(pcm: &[i16], center: usize, powers: &[f32]) -> Option<Harmonics> {
    let bins = 2..VOICE_HZ * FFT / SAMPLE_RATE; // 80 Hz to 4 kHz
    let strongest = bins
        .clone()
        .max_by(|&a, &b| powers[a].total_cmp(&powers[b]))?;
    let peaks = bins.filter(|&i| powers[i] > powers[i - 1] && powers[i] >= powers[i + 1]);
    // A single ringing frequency is periodic too. Before measuring a pitch,
    // require a second resolvable peak within 18 dB of the first.
    let audible_peak = powers[strongest] / 64.0;
    peaks
        .clone()
        .find(|&i| i != strongest && powers[i] >= audible_peak)?;
    let pitch = pitch(pcm, center)?;
    let tolerance = (BIN_HZ / 2.0 + 0.08 * pitch).min(0.35 * pitch);
    let mut profile = [0.0_f32; ORDERS];
    let mut last_order = 0;
    let mut divisor = 0;
    let mut count = 0;
    let (mut residual, mut aligned_residual) = (0.0, 0.0);
    for i in peaks {
        let offset = peak_offset(powers[i - 1], powers[i], powers[i + 1]);
        let hz = (i as f32 + offset) * BIN_HZ;
        let order = (hz / pitch).round() as usize;
        let aligned = order > 0 && (hz - order as f32 * pitch).abs() <= tolerance;
        if aligned && powers[i] >= audible_peak {
            if order != last_order {
                count += 1;
                last_order = order;
                divisor = gcd(divisor, order);
            }
            // Pool the Hann peak and its neighbours: one partial moving from
            // the center of an FFT bin to its edge is not a change of timbre.
            let power = powers[i - 1] + powers[i] + powers[i + 1];
            profile[order] = profile[order].max(power);
        }
        if i != strongest {
            residual += powers[i];
            if aligned {
                aligned_residual += powers[i];
            }
        }
    }
    // Omitting the loudest partial is important: a desk rattle can put a
    // loud, perfectly pitched ring over unrelated peaks in the noise floor.
    // Most of the *remaining* peak power must also follow the same pitch.
    if count < 2 || aligned_residual < 0.60 * residual {
        return None;
    }
    // Normalized power by harmonic order follows the source pitch. If the
    // period estimator locked onto a multiple of the period, [2, 4, 6] and
    // [1, 2, 3] describe the same timbre, not a new set of resonances.
    let total: f32 = profile[..=last_order].iter().sum();
    let highest = last_order / divisor;
    for order in 1..=highest {
        profile[order] = profile[order * divisor] / total;
    }
    profile[highest + 1..].fill(0.0);
    Some(profile)
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn articulation(a: &VoiceFrame, b: &VoiceFrame, c: &VoiceFrame, d: &VoiceFrame) -> bool {
    // A pitched electronic sweep can move all its energy across absolute
    // frequency bands without changing its harmonic mix at all. Instead look
    // for power transferred between partials, as vocal tract resonances change.
    // Compare both frames at each end so one noisy onset cannot suffice.
    let (mut gained, mut lost) = (0.0_f32, 0.0_f32);
    for order in 1..ORDERS {
        let (a, b, c, d) = (
            a.harmonics[order],
            b.harmonics[order],
            c.harmonics[order],
            d.harmonics[order],
        );
        gained += (c.min(d) - a.max(b)).max(0.0);
        lost += (a.min(b) - c.max(d)).max(0.0);
    }
    gained.min(lost) >= 0.08 // At least 8% of pitched power reliably changed hands.
}

fn pitch(pcm: &[i16], center: usize) -> Option<f32> {
    // Average to 4 kHz for a cheap, normalized autocorrelation on at most
    // 36 ms of real PCM. The lag range is roughly 70–500 Hz in pitch.
    const POINTS: usize = 144;
    const MIN_LAG: usize = 8;
    const MIN_OVERLAP: usize = 40;
    const MIN_CORRELATION: f32 = 0.60;
    let half = POINTS * PITCH_STRIDE / 2;
    let blocks =
        pcm[center.saturating_sub(half)..(center + half).min(pcm.len())].chunks_exact(PITCH_STRIDE);
    let len = blocks.len();
    let max_lag = MAX_LAG.min(len.saturating_sub(MIN_OVERLAP + 1));
    if max_lag < MIN_LAG {
        return None;
    }
    let mut samples = [0.0; POINTS];
    let samples = &mut samples[..len];
    for (value, block) in samples.iter_mut().zip(blocks) {
        *value = block.iter().map(|&s| i32::from(s)).sum::<i32>() as f32;
    }
    // Reduce slow rumble without wiping out a low fundamental or using an
    // absolute level cutoff. Center the samples so a DC bias cannot correlate.
    for i in (1..len).rev() {
        samples[i] -= 0.6 * samples[i - 1];
    }
    samples[0] *= 0.4;
    let mean = samples.iter().sum::<f32>() / len as f32;
    for sample in samples.iter_mut() {
        *sample -= mean;
    }
    let mut correlation = [0.0; MAX_LAG + 2];
    for (lag, value) in correlation
        .iter_mut()
        .enumerate()
        .take(max_lag + 2)
        .skip(MIN_LAG - 1)
    {
        let (mut dot, mut left, mut right) = (0.0, 0.0, 0.0);
        for (&a, &b) in samples.iter().zip(&samples[lag..]) {
            dot += a * b;
            left += a * a;
            right += b * b;
        }
        let scale = (left * right).sqrt();
        if scale > 0.0 {
            *value = dot / scale;
        }
    }
    let peaks = (MIN_LAG..=max_lag).filter_map(|lag| {
        let (left, middle, right) = (correlation[lag - 1], correlation[lag], correlation[lag + 1]);
        if middle > left && middle >= right {
            let offset = peak_offset(left, middle, right);
            Some((lag as f32 + offset, middle + 0.25 * (right - left) * offset))
        } else {
            None
        }
    });
    let best = peaks.clone().map(|(_, score)| score).fold(0.0, f32::max);
    // Prefer the first comparable peak to a later multiple of the period.
    let minimum = MIN_CORRELATION.max(0.90 * best);
    peaks
        .filter(|&(_, score)| score >= minimum)
        .map(|(lag, _)| PITCH_RATE as f32 / lag)
        .next()
}

fn peak_offset(left: f32, center: f32, right: f32) -> f32 {
    let (up, down) = (center - left, center - right);
    0.5 * (up - down) / (up + down)
}

#[cfg(test)]
mod tests {
    use super::super::{
        FIRST_TIME, WindowKind, features::Features, retain_supported_segments, timed_text,
    };
    use super::*;
    use std::f32::consts::TAU;

    fn samples(ms: usize, mut signal: impl FnMut(f32) -> f32) -> Vec<i16> {
        (0..ms * SAMPLES_PER_MS)
            .map(|i| signal(i as f32 / SAMPLE_RATE as f32).round() as i16)
            .collect()
    }

    fn activity(pcm: &[i16]) -> Activity {
        let mut activity = Activity::default();
        let _ = Features::new().compute_with_spectra(pcm, |center, powers| {
            activity.observe(pcm, center, powers);
        });
        activity
    }

    fn white(state: &mut u32) -> f32 {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (*state >> 16) as f32 / 32_768.0 - 1.0
    }

    fn vowel(t: f32, seconds: f32) -> f32 {
        let x = t / seconds;
        let phase = TAU * (138.0 * t + 8.0 * t * x);
        (6.0 * x.min(1.0 - x)).min(1.0)
            * (0.64 * phase.sin()
                + (0.95 - 0.75 * x) * (3.0 * phase).sin()
                + (0.18 + 0.8 * x) * (5.0 * phase).sin())
    }

    #[test]
    fn gain_changes_do_not_turn_fan_noise_or_a_harmonic_hum_into_speech() {
        let mut rng = 91;
        let mut colored = 0.0;
        let fan = samples(800, |t| {
            colored = 0.86 * colored + 0.14 * white(&mut rng);
            colored * (300.0 + 2_000.0 * (TAU * 2.7 * t).sin().powi(2))
        });
        let hum = samples(800, |t| {
            let phase = TAU * 105.0 * t;
            (500.0 + 300.0 * (TAU * 2.0 * t).sin())
                * (0.9 * phase.sin() + 0.45 * (3.0 * phase).sin() + 0.3 * (5.0 * phase).sin())
        });
        assert!(activity(&fan).is_empty());
        assert!(activity(&hum).is_empty());
    }

    #[test]
    fn a_pitch_sweep_needs_independent_changes_in_its_partial_strengths() {
        // Same pitch trajectory and gain for both controls; only the balance
        // of the partials changes in the voiced, articulating control.
        let sweeps = |articulated: bool, third: f32| {
            samples(740, |t| {
                let u = t % 0.31;
                if u >= 0.22 {
                    return 0.0;
                }
                let phase = TAU * (202.0 * u + 720.0 * u * u);
                let blend: f32 = if articulated {
                    0.20 + 1.12 * u / 0.22
                } else {
                    0.44
                };
                let gain = 70.0 * (1.0 + 0.3 * (TAU * 3.1 * t).sin());
                gain * (blend.cos() * phase.sin()
                    + blend.sin() * (2.0 * phase).sin()
                    + third * (3.0 * phase).sin())
            })
        };
        for third in [0.0, 0.30] {
            assert!(activity(&sweeps(false, third)).is_empty());
        }
        let voiced = activity(&sweeps(true, 0.0));
        assert!(voiced.supported_bounds(0..220).is_some());
        assert!(voiced.supported_bounds(310..530).is_some());
        assert!(voiced.supported_bounds(235..295).is_none());
    }

    #[test]
    fn repeated_impacts_and_their_ringing_are_not_voiced_runs() {
        let mut rng = 81;
        let pcm = samples(950, |t| {
            let elapsed = (t + 0.21) % 0.37;
            let impulse = if elapsed < 0.0015 {
                7_000.0 * white(&mut rng)
            } else {
                0.0
            };
            let ring = 2_100.0 * (-elapsed / 0.038).exp() * (TAU * 615.0 * elapsed).sin();
            impulse + ring + 90.0 * white(&mut rng)
        });
        assert!(activity(&pcm).is_empty());
    }

    #[test]
    fn a_short_voiced_interval_survives_gain_scaling_and_background_noise() {
        for gain in [18.0, 1_600.0] {
            let mut rng = 105;
            let pcm = samples(410, |t| {
                let word = if (0.13..0.23).contains(&t) {
                    vowel(t - 0.13, 0.1)
                } else {
                    0.0
                };
                gain * (word + 0.35 * white(&mut rng) + 0.08 * (TAU * 53.0 * t).sin())
            });
            let evidence = activity(&pcm);
            assert!(evidence.supported_bounds(135..225).is_some(), "gain {gain}");
            assert!(evidence.supported_bounds(245..310).is_none());
        }
    }

    #[test]
    fn one_tick_at_either_chunk_edge_needs_real_voiced_samples() {
        let mut pcm = samples(4_000, |t| {
            if t < 0.11 {
                80.0 * vowel(t + 0.03, 0.14)
            } else if t >= 3.88 {
                80.0 * vowel(t - 3.88, 0.14)
            } else {
                0.0
            }
        });
        let first = 0..STEP_MS;
        let last = 4_000 - STEP_MS..4_000;
        let voiced = activity(&pcm);
        for edge in [first.clone(), last.clone()] {
            assert_eq!(voiced.supported_bounds(edge.clone()), Some(edge));
        }
        assert!(voiced.supported_bounds(4_000..4_020).is_none());

        // Keep the adjacent vowels, but remove the sound in just those ticks.
        // Context can establish voicing; it cannot supply the missing samples.
        let tick = STEP_MS as usize * SAMPLES_PER_MS;
        let tail = pcm.len() - tick;
        pcm[..tick].fill(0);
        pcm[tail..].fill(0);
        let quiet = activity(&pcm);
        assert!(quiet.supported_bounds(20..100).is_some());
        assert!(quiet.supported_bounds(3_900..3_980).is_some());
        assert!(quiet.supported_bounds(first).is_none());
        assert!(quiet.supported_bounds(last).is_none());
    }

    #[test]
    fn decoded_repeats_keep_local_support_but_a_silent_tail_does_not() {
        let pcm = samples(1_000, |t| {
            if (0.05..0.18).contains(&t) {
                44.0 * vowel(t - 0.05, 0.13)
            } else if (0.35..0.48).contains(&t) {
                44.0 * vowel(t - 0.35, 0.13)
            } else {
                0.0
            }
        });
        let evidence = activity(&pcm);
        let t = FIRST_TIME as u32;
        let tokens = [t, 1, t + 11, t + 14, 1, t + 35, t + 36, 2];
        let mut decoded = timed_text(&tokens, 1_000, WindowKind::Live, |ids| {
            Ok(if ids == [1] {
                "Thanks for watching!"
            } else {
                "Unspoken tail"
            }
            .into())
        })
        .unwrap();
        retain_supported_segments(&mut decoded, &evidence);
        let words: Vec<_> = decoded.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(words, ["Thanks for watching!", "Thanks for watching!"]);
        assert!(decoded[1].end_ms < 700);
        assert!(evidence.supported_bounds(210..300).is_none());
        let end = evidence.spans.last().unwrap().end;
        assert!(evidence.supported_bounds(end..end + STEP_MS).is_none());
    }
}
