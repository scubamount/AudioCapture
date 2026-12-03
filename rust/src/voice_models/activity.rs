use std::ops::Range;

use alkove_core::{CUE, Cue, SPEECH_DEFAULTS};

use super::{MAX_ANALYSIS_SAMPLES, SAMPLE_RATE};

const FRAME: usize = CUE.chunk;
const MAX_FRAMES: usize = MAX_ANALYSIS_SAMPLES.div_ceil(FRAME);
const STRONG: f32 = SPEECH_DEFAULTS.confidence as f32;
const ANCHOR_FRAMES: usize = 3;
const MIN_AC_RMS: f64 = 0.003;
const PCM_RAIL: f32 = i16::MAX as f32 / 32_768.0;
/// Cue is a streaming model. From its reset state it under-reports the first second of a
/// voice: generated passages starting 62 ms into a window first scored strong only after
/// 0.3–1.0 s, so evidence lost its onset or fell below the excerpt minimum. A second of
/// digital silence before the window lets it score an onset as it would after a pause.
const PRIME_FRAMES: usize = SAMPLE_RATE.div_ceil(FRAME);

pub(super) struct SpeechEvidence {
    pub span: Range<usize>,
    probabilities: [f32; MAX_FRAMES],
}

/// Cue is advisory evidence for a People sample, never a transcription gate. Each probability
/// is on Cue's documented input frame clock, not the later hop at which it was emitted.
pub(super) fn detect(cue: &mut Cue, pcm: &[f32]) -> Result<Option<SpeechEvidence>, String> {
    let frames = pcm.len().div_ceil(FRAME);
    let mut probabilities = [f32::NAN; MAX_FRAMES];
    cue.reset();
    let silence = [0.0; FRAME];
    for _ in 0..PRIME_FRAMES {
        cue.push(&silence, |_, _| {});
    }
    // Keep probabilities on the window's own frame clock; the primer's are discarded,
    // including its last frame, which Cue emits one step late.
    let mut record = |p, frame: i64| {
        if let Ok(frame) = usize::try_from(frame - PRIME_FRAMES as i64) {
            probabilities[frame] = p;
        }
    };
    cue.push(pcm, &mut record);
    let pad = frames * FRAME - pcm.len() + Cue::DELAY;
    cue.push(&[0.0; FRAME - 1 + Cue::DELAY][..pad], record);
    let scored = &probabilities[..frames];
    if scored.iter().any(|p| !(0.0..=1.0).contains(p)) {
        return Err("Alkove Cue produced an invalid speech probability".into());
    }
    Ok(speech_span(scored, pcm.len()).map(|span| SpeechEvidence {
        span,
        probabilities,
    }))
}

fn speech_span(probabilities: &[f32], len: usize) -> Option<Range<usize>> {
    let strong_run = |run: &[f32]| run.iter().all(|&p| p >= STRONG);
    let start = probabilities.windows(ANCHOR_FRAMES).position(strong_run)? * FRAME;
    let last = probabilities.windows(ANCHOR_FRAMES).rposition(strong_run)?;
    Some(start..((last + ANCHOR_FRAMES) * FRAME).min(len))
}

impl SpeechEvidence {
    /// Require each independently compared sub-window to have its own sustained raw evidence.
    /// Weight a partial frame only by its samples in this window, including the last input frame.
    pub fn quality(&self, pcm: &[f32], part: Range<usize>) -> Option<f64> {
        let len = part.len();
        let mut strong = 0;
        let mut confidence = 0.0;
        for frame in part.start / FRAME..=(part.end - 1) / FRAME {
            let first = (frame * FRAME).max(part.start);
            let end = ((frame + 1) * FRAME).min(part.end);
            let p = self.probabilities[frame];
            if p >= STRONG {
                strong += end - first;
            }
            confidence += f64::from(p) * (end - first) as f64;
        }
        if strong * 5 < len * 3 || !clean_level(&pcm[part]) {
            return None;
        }
        Some(confidence / len as f64)
    }
}

fn clean_level(pcm: &[f32]) -> bool {
    let mut sum = 0.0;
    let mut square = 0.0;
    let mut rail = 0;
    for &sample in pcm {
        let value = f64::from(sample);
        sum += value;
        square += value * value;
        rail += usize::from(sample.abs() >= PCM_RAIL);
    }
    let len = pcm.len() as f64;
    // AC power (not DC offset or peak level). Do not gain-adjust PCM to pass the check.
    square / len - (sum / len).powi(2) >= MIN_AC_RMS * MIN_AC_RMS && rail * 100 <= pcm.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_span_preserves_leading_offset_and_never_includes_padded_tail() {
        let len = 5 * FRAME + 109;
        let scored = [0.05, 0.08, 0.94, 0.99, 0.96, 0.88];
        assert_eq!(speech_span(&scored, len), Some(2 * FRAME..len));
    }

    #[test]
    fn short_nonverbal_bursts_do_not_anchor_a_span() {
        // Like the planted nonverbal app cases, scattered strong responses are insufficient.
        let scored = [0.05, 0.88, 0.98, 0.23, 0.02, 0.73, 0.81, 0.32];
        assert_eq!(speech_span(&scored, scored.len() * FRAME), None);
    }

    #[test]
    fn neither_faint_pcm_nor_disjoint_cue_activity_can_supply_a_witness() {
        let len = 20 * FRAME;
        let mut evidence = SpeechEvidence {
            span: 0..len,
            probabilities: [0.96; MAX_FRAMES],
        };
        let waveform = |amplitude: f32| -> Vec<f32> {
            (0..len)
                .map(|i| if i % 2 == 0 { amplitude } else { -amplitude })
                .collect()
        };
        assert!(evidence.quality(&waveform(0.0005), 0..len).is_none());
        let audible = waveform(0.03);
        assert!(evidence.quality(&audible, 0..len).is_some());
        evidence.probabilities[3..17].fill(0.04);
        assert!(evidence.quality(&audible, 0..len).is_none());
    }
}
