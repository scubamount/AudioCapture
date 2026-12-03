//! Local People inference on caller-authorized, source-local PCM. Nothing here acquires audio,
//! installs weights, stores a print, or participates in ASR.

mod activity;
mod verified;

use std::ops::Range;

use alkove_core::timbre::{self, Center, Timbre};
use alkove_core::{Cue, FOCUS, Focus};

pub use verified::{
    MODEL_ID, ModelAsset, PACK_ASSETS, model_status, model_status_details, pack_dir,
};

pub const SAMPLE_RATE: usize = alkove_core::RATE as usize;
/// Maximum number of mono PCM16 samples supplied to a single analysis (four seconds).
pub const MAX_ANALYSIS_SAMPLES: usize = 4 * SAMPLE_RATE;
/// Minimum evidence length: two disjoint comparisons of at least 600 ms each.
pub const MIN_EXCERPT_SAMPLES: usize = 2 * MIN_MATCH_SAMPLES;
pub const MAX_EXCERPT_SAMPLES: usize = 3 * SAMPLE_RATE;
pub const EMBEDDING_DIM: usize = timbre::DIM;
const MIN_MATCH_SAMPLES: usize = SAMPLE_RATE * 3 / 5;
const SAME_PRINT_COSINE: f64 = 0.99999;

pub struct VoiceObservation {
    /// Start sample in the original, contiguous 16 kHz input.
    pub offset: usize,
    /// The original source samples at that offset, without Cue/Focus processing or gain.
    pub pcm: Vec<i16>,
    /// Unit-normalized 192D Timbre identity vector, not the separate Focus conditioning vector.
    pub embedding: Vec<f32>,
    /// Local evidence rank in [0, 1]; not a calibrated probability that a sample has one speaker.
    pub quality: f64,
}

pub struct Analyzer {
    cue: Cue,
    timbre: Timbre,
    samples: Vec<f32>,
}

impl Analyzer {
    pub fn load() -> Result<Self, String> {
        let pack = verified::Pack::installed()?;
        // An incomplete set must not be reported as a working People installation. Focus
        // itself is neither loaded nor run while collecting raw evidence.
        pack.check_asset(&verified::FOCUS_ASSET)?;
        let cue = Cue::new(&pack.load(&verified::CUE_ASSET)?)
            .map_err(|error| format!("Cannot initialize Alkove Cue: {error}"))?;
        Ok(Self {
            cue,
            timbre: load_timbre(&pack)?,
            samples: Vec::new(),
        })
    }

    /// Examine one source's 16 kHz window. Abstention is normal: these checks cannot distinguish
    /// every pair of voices or detect every overlap, and never determine a person's name.
    pub fn analyze(&mut self, pcm16: &[i16]) -> Result<Option<VoiceObservation>, String> {
        if pcm16.len() > MAX_ANALYSIS_SAMPLES {
            return Err(
                "People can check up to four seconds of a recording at a time (16 kHz mono)."
                    .into(),
            );
        }
        let min_window = self.timbre.min().max(MIN_MATCH_SAMPLES);
        if pcm16.len() < 2 * min_window {
            return Ok(None);
        }
        self.samples.clear();
        self.samples.extend(pcm16.iter().copied().map(pcm_float));
        let Some(speech) = activity::detect(&mut self.cue, &self.samples)? else {
            return Ok(None);
        };
        let start = speech.span.start;
        let end = speech.span.end.min(start + MAX_EXCERPT_SAMPLES);
        let Some(windows) = subwindows(end - start, min_window) else {
            return Ok(None);
        };
        // Preserve the earliest excerpt but consider voiced evidence beyond it. The tail's
        // witness may share its end with the excerpt, but is disjoint from the first window.
        let remainder = speech.span.end - end;
        let witness =
            (remainder > 0).then(|| speech.span.end - min_window.max(remainder)..speech.span.end);
        let mut raw_quality = 1.0_f64;
        for part in windows
            .clone()
            .map(|part| start + part.start..start + part.end)
            .chain(witness.clone())
        {
            let Some(quality) = speech.quality(&self.samples, part) else {
                return Ok(None);
            };
            raw_quality = raw_quality.min(quality);
        }

        let Some((centers, mut agreement)) =
            matching_centers(&mut self.timbre, &self.samples[start..end], windows)?
        else {
            return Ok(None);
        };
        if let Some(part) = witness {
            let Some(tail) = measure(&mut self.timbre, &self.samples[part])? else {
                return Ok(None);
            };
            for center in &centers {
                let Some(score) = match_score(center, &tail) else {
                    return Ok(None);
                };
                agreement = agreement.min(score);
            }
        }
        let Some(embedding) = pooled(&centers, |center| &center.id) else {
            return Ok(None);
        };
        Ok(Some(VoiceObservation {
            offset: start,
            pcm: pcm16[start..end].to_vec(),
            embedding,
            quality: raw_quality.min(agreement),
        }))
    }
}

/// Audition one explicitly requested stored excerpt using its known Timbre ID. The separate
/// Focus print is recovered from this evidence only if its recomputed ID agrees with the known
/// ID. This is an aligned preview, not guaranteed separation, and never replaces raw audio.
pub fn isolate_clip(pcm: &[i16], embedding: &[f32]) -> Result<Vec<i16>, String> {
    if !(MIN_EXCERPT_SAMPLES..=MAX_EXCERPT_SAMPLES).contains(&pcm.len()) {
        return Err("Focus needs an original People excerpt between 1.2 and 3 seconds".into());
    }
    let Some(known_norm_sq) = norm_sq(embedding).filter(|n| (n - 1.0).abs() <= 0.002) else {
        return Err("Focus needs the selected excerpt's unit 192-value Timbre ID".into());
    };
    let pack = verified::Pack::installed()?;
    let mut timbre = load_timbre(&pack)?;
    let samples: Vec<f32> = pcm.iter().copied().map(pcm_float).collect();
    let windows = subwindows(samples.len(), timbre.min().max(MIN_MATCH_SAMPLES))
        .ok_or("The selected excerpt is too short for independent Timbre evidence")?;
    let (centers, _) = matching_centers(&mut timbre, &samples, windows)?
        .ok_or("The selected excerpt does not have a repeatable Timbre print")?;
    let print = focus_print(&centers, embedding, known_norm_sq)?;
    let mut focus = Focus::new(&pack.load(&verified::FOCUS_ASSET)?)
        .map_err(|error| format!("Cannot initialize Alkove Focus: {error}"))?;
    focus.set_print(Some(&print));
    render_aligned(&samples, focus.lag(), |input, output| {
        focus.step(input, output)
    })
}

fn focus_print(
    centers: &[Center],
    known: &[f32],
    known_norm_sq: f64,
) -> Result<Vec<f32>, &'static str> {
    let id = pooled(centers, |center| &center.id)
        .ok_or("The selected excerpt has no usable Timbre ID")?;
    if timbre::dot(known, &id) < SAME_PRINT_COSINE * known_norm_sq.sqrt() {
        return Err("The selected excerpt does not match its stored Timbre ID");
    }
    pooled(centers, |center| &center.embedding)
        .ok_or("The selected excerpt has no usable Focus print")
}

fn load_timbre(pack: &verified::Pack) -> Result<Timbre, String> {
    Timbre::new(&pack.load(&verified::TIMBRE_ASSET)?)
        .map_err(|error| format!("Cannot initialize Alkove Timbre: {error}"))
}

fn pcm_float(sample: i16) -> f32 {
    f32::from(sample) / 32_768.0
}

fn subwindows(
    len: usize,
    min: usize,
) -> Option<impl ExactSizeIterator<Item = Range<usize>> + Clone> {
    if len < 2 * min {
        return None;
    }
    // A third disjoint check catches many transitions that agree at both endpoints.
    let count = if len >= 3 * min { 3 } else { 2 };
    Some((0..count).map(move |index| index * len / count..(index + 1) * len / count))
}

fn matching_centers(
    timbre: &mut Timbre,
    pcm: &[f32],
    windows: impl ExactSizeIterator<Item = Range<usize>>,
) -> Result<Option<(Vec<Center>, f64)>, String> {
    let mut centers = Vec::with_capacity(windows.len());
    let mut agreement = 1.0_f64;
    for part in windows {
        let Some(center) = measure(timbre, &pcm[part])? else {
            return Ok(None);
        };
        for previous in &centers {
            let Some(score) = match_score(previous, &center) else {
                return Ok(None);
            };
            agreement = agreement.min(score);
        }
        centers.push(center);
    }
    Ok(Some((centers, agreement)))
}

fn measure(timbre: &mut Timbre, pcm: &[f32]) -> Result<Option<Center>, String> {
    let mut center = timbre
        .window(pcm)
        .map_err(|error| format!("Alkove Timbre: {error}"))?;
    if !normalize(&mut center.id) || norm_sq(&center.embedding).is_none() {
        return Ok(None);
    }
    Ok(Some(center))
}

fn match_score(a: &Center, b: &Center) -> Option<f64> {
    use timbre::{Level, threshold};
    let strict = threshold(Level::Strict, a.seconds, b.seconds).max(threshold(
        Level::Strict,
        b.seconds,
        a.seconds,
    ));
    let score = timbre::dot(&a.id, &b.id);
    (score >= strict).then_some(score.min(1.0))
}

fn pooled(centers: &[Center], values: impl Fn(&Center) -> &[f32]) -> Option<Vec<f32>> {
    let mut sum = vec![0.0; EMBEDDING_DIM];
    for center in centers {
        for (out, &value) in sum.iter_mut().zip(values(center)) {
            *out += value;
        }
    }
    normalize(&mut sum).then_some(sum)
}

fn norm_sq(values: &[f32]) -> Option<f64> {
    if values.len() != EMBEDDING_DIM {
        return None;
    }
    let squared = values
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>();
    (squared.is_finite() && squared > 0.0).then_some(squared)
}

fn normalize(values: &mut [f32]) -> bool {
    let Some(squared) = norm_sq(values) else {
        return false;
    };
    let norm = squared.sqrt();
    for value in values {
        *value = (f64::from(*value) / norm) as f32;
    }
    true
}

fn render_aligned(
    pcm: &[f32],
    lag: usize,
    mut step: impl FnMut(&[f32], &mut [f32]),
) -> Result<Vec<i16>, String> {
    let end = pcm.len() + lag;
    let mut audio = Vec::with_capacity(pcm.len());
    let mut padded = [0.0; FOCUS.chunk];
    let mut out = [0.0; FOCUS.chunk];
    for at in (0..end).step_by(FOCUS.chunk) {
        let chunk = &pcm[at.min(pcm.len())..(at + FOCUS.chunk).min(pcm.len())];
        if chunk.len() == FOCUS.chunk {
            step(chunk, &mut out);
        } else {
            padded[..chunk.len()].copy_from_slice(chunk);
            padded[chunk.len()..].fill(0.0);
            step(&padded, &mut out);
        }
        let first = lag.saturating_sub(at);
        let last = (end - at).min(FOCUS.chunk);
        if first < last {
            for &sample in &out[first..last] {
                if !sample.is_finite() {
                    return Err("Alkove Focus produced a non-finite audio sample".into());
                }
                audio.push((sample * 32_768.0).round() as i16);
            }
        }
    }
    Ok(audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_audio_cannot_supply_two_disjoint_embedded_subwindows() {
        assert!(subwindows(MIN_EXCERPT_SAMPLES - 1, MIN_MATCH_SAMPLES).is_none());
        for len in [MIN_EXCERPT_SAMPLES, MAX_EXCERPT_SAMPLES - 1] {
            let parts: Vec<_> = subwindows(len, MIN_MATCH_SAMPLES).unwrap().collect();
            assert!(parts.len() >= 2);
            assert_eq!(parts[0].start, 0);
            assert_eq!(parts.last().unwrap().end, len);
            assert!(parts.windows(2).all(|pair| pair[0].end == pair[1].start));
            assert!(parts.iter().all(|part| part.len() >= MIN_MATCH_SAMPLES));
        }
    }

    #[test]
    fn incompatible_subwindow_is_not_accepted_as_the_same_voice() {
        let one_hot = |at| {
            let mut id = vec![0.0; EMBEDDING_DIM];
            id[at] = 1.0;
            Center {
                id,
                embedding: Vec::new(),
                seconds: 1.0,
            }
        };
        let first = one_hot(4);
        assert_eq!(match_score(&first, &one_hot(4)), Some(1.0));
        assert_eq!(match_score(&first, &one_hot(129)), None);
        let mut unusable = first.id;
        unusable[32] = f32::INFINITY;
        assert!(!normalize(&mut unusable));
    }

    #[test]
    fn only_the_selected_id_unlocks_its_distinct_focus_conditioning_vector() {
        let mut identity = vec![0.0; EMBEDDING_DIM];
        identity[19] = 1.0;
        let mut conditioning = vec![0.0; EMBEDDING_DIM];
        conditioning[94] = 1.0;
        let centers = [Center {
            id: identity.clone(),
            embedding: conditioning.clone(),
            seconds: 1.3,
        }];
        assert_eq!(focus_print(&centers, &identity, 1.0).unwrap(), conditioning);
        assert!(focus_print(&centers, &conditioning, 1.0).is_err());
    }

    #[test]
    fn focus_alignment_keeps_first_and_last_sample_of_a_partial_hop() {
        let mut original = vec![0_i16; FOCUS.chunk + 7];
        original[0] = i16::MIN;
        original[FOCUS.chunk - 1] = 1701;
        *original.last_mut().unwrap() = i16::MAX;
        let pcm: Vec<_> = original.iter().copied().map(pcm_float).collect();
        let mut delayed = [0.0; FOCUS.chunk];
        let result = render_aligned(&pcm, FOCUS.chunk, |input, output| {
            output.copy_from_slice(&delayed);
            delayed.copy_from_slice(input);
        })
        .unwrap();
        assert_eq!(result, original);
    }
}
