//! Run the live People analysis on timed, source-local excerpts of saved recordings.

use audio_capture::catchup::{Part, Recording, Track, VoiceClip, VoiceTurn, VoiceWork, recording};
use audio_capture::voice_models::{
    Analyzer, MAX_ANALYSIS_SAMPLES, MIN_EXCERPT_SAMPLES, SAMPLE_RATE,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek};
use std::path::Path;

#[cfg(test)]
mod tests;

// After verifying each selected file's encoded digest, decode its excerpts in
// one pass. The budget includes discarded PCM, not just input to the model.
const DECODE_BYTES: u64 = 240 * SAMPLE_RATE as u64 * 2;
const ATTEMPTS: usize = 24;
const CAPTURE_PER_SAMPLE: u64 = 3; // 48 kHz capture clock, 16 kHz mono PCM16 decoder

#[derive(Debug)]
pub(super) struct ReplaySkip {
    pub message: String,
    pub retry: bool,
}

impl ReplaySkip {
    fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: true,
        }
    }
}

#[derive(Clone, Copy)]
enum Format {
    Wav,
    Flac,
    Opus,
}

impl Format {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("wav") {
            Some(Self::Wav)
        } else if ext.eq_ignore_ascii_case("flac") {
            Some(Self::Flac)
        } else if ext.eq_ignore_ascii_case("opus") {
            Some(Self::Opus)
        } else {
            None
        } // MP3 encoder/decoder delay is not an exact capture offset.
    }
}

#[derive(Clone, Copy)]
struct Excerpt<'a> {
    ordinal: u16,
    label: &'a str,
    part: &'a Part,
    format: Format,
    first: u64,  // absolute capture frame corresponding to `sample`
    sample: u64, // local 16 kHz index in this part (past codec pre-skip)
    stop: u64,   // exclusive local sample index
}

enum Reject {
    NoTiming,
    NoSource,
    Format,
    Short,
}

fn writer_stem(record: &Recording, track: &Track, part: &Part, ordinal: u16) -> bool {
    let Some(name) = part.file.path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !recording::is_audio(name) {
        return false;
    }
    // is_audio validated the rotation grammar. Strip only its final numeric
    // suffixes; a source's actual label may contain other numbers or "part".
    fn trim_part(name: &str, separator: char) -> &str {
        name.rsplit_once(separator)
            .filter(|(_, tail)| {
                tail.split_at_checked(4).is_some_and(|(part, n)| {
                    part.eq_ignore_ascii_case("part")
                        && !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                })
            })
            .map_or(name, |(base, _)| base)
    }
    let (stem, _) = name.rsplit_once('.').unwrap();
    let base = trim_part(trim_part(stem, '_'), '-');
    let Some((source, id)) = base.rsplit_once('-') else {
        return false;
    };
    let Some((label, slot)) = source.rsplit_once('-') else {
        return false;
    };
    id == record.recording
        && label.eq_ignore_ascii_case(&track.label)
        && slot.parse::<u32>() == Ok(u32::from(ordinal) + 1)
}

fn passage<'a>(record: &'a Recording, turn: &VoiceTurn) -> Result<Excerpt<'a>, Reject> {
    if turn.first >= turn.end
        || turn.first < record.first
        || turn.end > record.end
        || !crate::local_asr::has_spoken_text(&turn.text)
    {
        return Err(Reject::NoTiming);
    }
    let ordinal = turn.ordinal.ok_or(Reject::NoSource)?;
    let mut hits = record.tracks.iter().filter(|t| t.ordinal == Some(ordinal));
    let track = hits.next().ok_or(Reject::NoSource)?;
    if hits.next().is_some() {
        return Err(Reject::NoSource);
    }
    let saved_clock = record.session.is_empty() && record.spans.is_empty() && turn.batch;
    if track.uncertain && !saved_clock {
        return Err(Reject::NoTiming);
    }
    // Check the full passage, not just the first analysis-sized portion. A
    // speaker inferred on one side of a cut must not label a passage spanning it.
    let gap = track.gaps.partition_point(|&(_, end)| end <= turn.first);
    if track.gaps.get(gap).is_some_and(|&(a, _)| a < turn.end) {
        return Err(Reject::NoTiming);
    }
    let saved = if saved_clock {
        // batch_bounds anchored this cue in the saved stream, not on a live clock.
        turn.first - record.first
    } else {
        let i = record.spans.partition_point(|s| s.end <= turn.first);
        let span = record
            .spans
            .get(i)
            .filter(|s| s.first <= turn.first && turn.end <= s.end)
            .ok_or(Reject::NoTiming)?;
        span.saved
            .checked_add(turn.first - span.first)
            .ok_or(Reject::NoTiming)?
    };
    let i = track
        .parts
        .partition_point(|p| p.saved_start <= saved)
        .checked_sub(1)
        .ok_or(Reject::NoTiming)?;
    let part = &track.parts[i];
    let local = saved - part.saved_start;
    let stop = local
        .checked_add(turn.end - turn.first)
        .filter(|&end| end <= part.frames)
        .ok_or(Reject::NoTiming)?;
    if saved_clock && !writer_stem(record, track, part, ordinal) {
        return Err(Reject::NoSource);
    }
    let format = Format::from_path(&part.file.path).ok_or(Reject::Format)?;
    // Round *inwards on this file's grid*, not on the global capture grid. A
    // recording can start at frame 1 or a new part just after a pause.
    let sample = local.div_ceil(CAPTURE_PER_SAMPLE);
    let stop = stop / CAPTURE_PER_SAMPLE;
    if stop.saturating_sub(sample) < MIN_EXCERPT_SAMPLES as u64 {
        return Err(Reject::Short);
    }
    let aligned = sample
        .checked_mul(CAPTURE_PER_SAMPLE)
        .ok_or(Reject::NoTiming)?;
    let first = turn
        .first
        .checked_add(aligned - local)
        .ok_or(Reject::NoTiming)?;
    Ok(Excerpt {
        ordinal,
        label: &track.label,
        part,
        format,
        first,
        sample,
        stop,
    })
}

#[derive(Default)]
struct Counts {
    passages: usize,
    no_timing: usize,
    no_source: usize,
    unsupported: usize,
    short: usize,
    limited: bool,
    checked: usize,
    unreadable_format: usize,
}

impl Counts {
    fn empty(&self) -> ReplaySkip {
        let reason = if self.passages == 0 {
            "There are no timed transcript passages."
        } else if self.limited {
            "No clean voice example was found within this recording's analysis limit."
        } else if self.checked != 0 {
            "The recorded speech did not yield a clear example of one voice."
        } else if self.unreadable_format != 0 {
            "The decoded audio did not match the saved timing."
        } else if self.no_source == self.passages {
            "No passage has a separate audio track for its source."
        } else if self.unsupported == self.passages {
            "This audio format cannot be timed precisely enough for People."
        } else if self.short == self.passages {
            "The speech passages are too short for a voice example."
        } else {
            "No speech passage could be matched to uninterrupted audio from one source."
        };
        ReplaySkip {
            message: reason.to_owned(),
            retry: false,
        }
    }
}

#[derive(Default)]
struct Lane<'a> {
    spans: Vec<Excerpt<'a>>,
    index: usize,
    selected: usize,
}

impl<'a> Lane<'a> {
    fn next(
        &mut self,
        cursors: &BTreeMap<&Path, u64>,
        available: u64,
        counts: &mut Counts,
    ) -> Option<(Excerpt<'a>, u64)> {
        while let Some(&span) = self.spans.get(self.index) {
            let previous = cursors
                .get(span.part.file.path.as_path())
                .copied()
                .unwrap_or(0);
            let sample = previous.max(span.sample);
            if span.stop.saturating_sub(sample) >= MIN_EXCERPT_SAMPLES as u64 {
                let stop = span
                    .stop
                    .min(sample.saturating_add(MAX_ANALYSIS_SAMPLES as u64))
                    .min(previous.saturating_add(available));
                if stop.saturating_sub(sample) >= MIN_EXCERPT_SAMPLES as u64 {
                    let advance = (sample - span.sample).checked_mul(CAPTURE_PER_SAMPLE)?;
                    let first = span.first.checked_add(advance)?;
                    return Some((
                        Excerpt {
                            first,
                            sample,
                            stop,
                            ..span
                        },
                        stop - previous,
                    ));
                }
                // A later rotation starts at byte zero and can still be affordable.
                counts.limited = true;
            }
            self.index += 1;
        }
        None
    }
}

fn plan<'a>(record: &'a Recording, turns: &[VoiceTurn], counts: &mut Counts) -> Vec<Excerpt<'a>> {
    let mut lanes: BTreeMap<u16, Lane<'a>> = BTreeMap::new();
    counts.passages = turns.len();
    for turn in turns {
        match passage(record, turn) {
            Ok(span) => lanes.entry(span.ordinal).or_default().spans.push(span),
            Err(Reject::NoTiming) => counts.no_timing += 1,
            Err(Reject::NoSource) => counts.no_source += 1,
            Err(Reject::Format) => counts.unsupported += 1,
            Err(Reject::Short) => counts.short += 1,
        }
    }
    for lane in lanes.values_mut() {
        lane.spans
            .sort_unstable_by_key(|s| (s.first, s.sample, s.stop));
    }
    let mut chosen = Vec::new();
    let mut cursors = BTreeMap::new();
    let mut available = DECODE_BYTES / 2;
    loop {
        // Each source gets one turn before any gets two. Among equally served
        // sources, prefer the cheaper read so one late cue cannot starve others.
        let candidate = lanes
            .iter_mut()
            .filter_map(|(&ordinal, lane)| {
                let (item, cost) = lane.next(&cursors, available, counts)?;
                Some(((lane.selected, cost, ordinal), item))
            })
            .min_by_key(|&(key, _)| key);
        let Some(((_, cost, ordinal), item)) = candidate else {
            break;
        };
        if chosen.len() == ATTEMPTS {
            counts.limited = true;
            break;
        }
        available -= cost;
        cursors.insert(item.part.file.path.as_path(), item.stop);
        lanes.get_mut(&ordinal).unwrap().selected += 1;
        chosen.push(item);
    }
    // Read each file just once, in increasing order, regardless of selection order.
    chosen.sort_unstable_by(|a, b| {
        a.part
            .file
            .path
            .cmp(&b.part.file.path)
            .then(a.sample.cmp(&b.sample))
    });
    chosen
}

fn transfer(
    reader: &mut dyn Read,
    mut bytes: u64,
    scratch: &mut [u8],
    mut chunk: impl FnMut(&[u8]),
) -> io::Result<()> {
    while bytes != 0 {
        let take = bytes.min(scratch.len() as u64) as usize;
        reader.read_exact(&mut scratch[..take])?;
        chunk(&scratch[..take]);
        bytes -= take as u64;
    }
    Ok(())
}

fn io_skip(part: &Part, e: impl std::fmt::Display) -> ReplaySkip {
    ReplaySkip::retry(format!(
        "{} could not be read for People: {e}",
        part.file.path.display()
    ))
}

// Recognize the native writer's layouts before trusting a decoder's clock.
// For Ogg this reads at most 301 bytes (page header, laces, identification).
fn exact_format(file: &mut std::fs::File, format: Format) -> io::Result<bool> {
    match format {
        Format::Wav => {
            let mut h = [0; 24];
            file.read_exact(&mut h)?;
            Ok(&h[..4] == b"RIFF" && &h[8..16] == b"WAVEfmt " && h[20..22] == [1, 0])
        }
        Format::Flac => {
            let mut magic = [0; 4];
            file.read_exact(&mut magic)?;
            Ok(&magic == b"fLaC")
        }
        Format::Opus => {
            let mut page = [0; 27];
            file.read_exact(&mut page)?;
            if !page.starts_with(b"OggS") || page[4] != 0 || page[5] & 2 == 0 {
                return Ok(false);
            }
            let mut laces = [0u8; 255];
            let n = usize::from(page[26]);
            file.read_exact(&mut laces[..n])?;
            if n == 0 || laces[0] < 19 {
                return Ok(false);
            }
            let mut head = [0u8; 19];
            file.read_exact(&mut head)?;
            // The recorder's encoder delay is on the 16 kHz grid. The decoder
            // already trims this and the end granule: do not subtract it again.
            Ok(head.starts_with(b"OpusHead")
                && head[8] == 1
                && matches!(head[9], 1 | 2)
                && head[18] == 0
                && u16::from_le_bytes([head[10], head[11]]) % 3 == 0)
        }
    }
}

fn decode(
    planned: &[Excerpt<'_>],
    counts: &mut Counts,
    mut visit: impl FnMut(&Excerpt<'_>, &[i16]) -> Result<(), ReplaySkip>,
) -> Result<(), ReplaySkip> {
    let mut scratch = [0u8; 8192];
    let mut pcm = Vec::new();
    for group in planned.chunk_by(|a, b| a.part.file.path == b.part.file.path) {
        let item = &group[0];
        let part = item.part;
        let mut file = part.file.open().map_err(ReplaySkip::retry)?;
        // Size and timestamp are discovery hints, not proof that these are the
        // imported bytes. Keep this writer/deletion-denying handle through decode.
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest).map_err(|e| io_skip(part, e))?;
        if format!("{:x}", digest.finalize()) != part.sha256 {
            return Err(ReplaySkip::retry(format!(
                "{} has changed since it was imported; its audio does not match the library's SHA-256.",
                part.file.path.display()
            )));
        }
        file.rewind().map_err(|e| io_skip(part, e))?;
        match exact_format(&mut file, item.format) {
            Ok(true) => {}
            Ok(false) => {
                counts.unreadable_format += 1;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                counts.unreadable_format += 1;
                continue;
            }
            Err(e) => return Err(io_skip(part, e)),
        }
        let (mut reader, _) =
            crate::video::PcmReader::open_local(&file).map_err(|e| io_skip(part, e))?;
        let mut cursor = 0;
        for item in group {
            // The planner reserved both of these byte ranges before opening any file.
            let skip = (item.sample - cursor) * 2;
            let samples = (item.stop - item.sample) as usize;
            pcm.clear();
            pcm.reserve(samples);
            let read = transfer(&mut reader, skip, &mut scratch, |_| {}).and_then(|()| {
                transfer(&mut reader, samples as u64 * 2, &mut scratch, |bytes| {
                    pcm.extend(
                        bytes
                            .chunks_exact(2)
                            .map(|b| i16::from_le_bytes([b[0], b[1]])),
                    );
                })
            });
            if let Err(e) = read {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    counts.unreadable_format += 1;
                    break;
                }
                return Err(io_skip(part, e));
            }
            cursor = item.stop;
            counts.checked += 1;
            visit(item, &pcm)?;
        }
    }
    Ok(())
}

pub(super) fn analyze(
    record: &Recording,
    work: &VoiceWork,
    analyzer: &mut Analyzer,
) -> Result<Vec<VoiceClip>, ReplaySkip> {
    let mut counts = Counts::default();
    let planned = plan(record, &work.turns, &mut counts);
    let mut clips = Vec::new();
    decode(&planned, &mut counts, |item, pcm| {
        if let Some((first, end, voice)) = crate::live::analyze_voice_pcm(analyzer, pcm, item.first)
            .map_err(|e| {
                ReplaySkip::retry(format!(
                    "The local People model could not analyze this excerpt: {e}"
                ))
            })?
        {
            clips.push(VoiceClip {
                ordinal: item.ordinal,
                label: item.label.to_owned(),
                first,
                end,
                pcm: voice.pcm,
                embedding: voice.embedding,
                quality: voice.quality,
            });
        }
        Ok(())
    })?;
    if clips.is_empty() {
        return Err(counts.empty());
    }
    clips.sort_unstable_by_key(|clip| (clip.first, clip.ordinal, clip.end));
    Ok(clips)
}
