use super::*;
use audio_capture::catchup::{FileStamp, Span};
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const SECOND: u64 = 48_000;

fn part(name: &str, seq: u32, saved_start: u64, frames: u64) -> Part {
    Part {
        file: FileStamp {
            path: PathBuf::from(name),
            bytes: 0,
            modified: 0,
        },
        seq,
        saved_start,
        frames,
        sha256: String::new(),
    }
}
fn track(ordinal: u16, label: &str, frames: u64) -> Track {
    Track {
        ordinal: Some(ordinal),
        label: label.into(),
        parts: vec![part(
            &format!("{label}-{}-31.wav", ordinal + 1),
            0,
            0,
            frames,
        )],
        gap_frames: 0,
        gaps: vec![],
        uncertain: false,
    }
}
fn recording(first: u64, frames: u64, tracks: Vec<Track>) -> Recording {
    Recording {
        folder: PathBuf::new(),
        recording: "31".into(),
        session: "capture".into(),
        first,
        end: first + frames,
        started_at: 0,
        ended_at: 0,
        title: "Recording".into(),
        complete: true,
        tracks,
        overlaps: vec![],
        spans: vec![Span {
            first,
            end: first + frames,
            saved: 0,
        }],
        folders: vec![],
    }
}
fn turn(source: Option<u16>, first: u64, end: u64, batch: bool) -> VoiceTurn {
    VoiceTurn {
        ordinal: source,
        first,
        end,
        text: "This passage contains speech.".into(),
        batch,
    }
}
fn planned<'a>(r: &'a Recording, turns: &[VoiceTurn]) -> (Vec<Excerpt<'a>>, Counts) {
    let mut counts = Counts::default();
    let p = plan(r, turns, &mut counts);
    (p, counts)
}

#[test]
fn starts_at_frame_zero_but_never_learns_from_zero_length_or_unspoken_text() {
    let r = recording(0, 4 * SECOND, vec![track(0, "Program", 4 * SECOND)]);
    let mut unspoken = turn(Some(0), 0, 2 * SECOND, false);
    unspoken.text = " ... ".into();
    let (p, c) = planned(
        &r,
        &[
            turn(Some(0), 0, 0, false),
            unspoken,
            turn(Some(0), 0, 2 * SECOND, false),
        ],
    );
    assert_eq!(p.len(), 1);
    assert_eq!((p[0].first, p[0].sample, p[0].stop), (0, 0, 32_000));
    assert_eq!(c.no_timing, 2);
}

#[test]
fn refuses_crossings_instead_of_attributing_a_whole_turn_to_one_side() {
    let start = 1001;
    let mut t = track(0, "Program", 6 * SECOND);
    t.parts[0].frames = 2 * SECOND;
    t.parts
        .push(part("Program-1-31-part001.wav", 1, 2 * SECOND, 3 * SECOND));
    t.gaps.push((start + SECOND, start + SECOND + 180));
    let mut mix = track(1, "Combined", 5 * SECOND);
    mix.ordinal = None;
    let mut uncertain = track(2, "Microphone", 5 * SECOND);
    uncertain.uncertain = true;
    let mut r = recording(start, 6 * SECOND, vec![t, mix, uncertain]);
    r.spans = vec![
        Span {
            first: start,
            end: start + 3 * SECOND,
            saved: 0,
        },
        Span {
            first: start + 4 * SECOND,
            end: r.end,
            saved: 3 * SECOND,
        },
    ];
    let cases = [
        turn(Some(0), start, start + 2 * SECOND, false), // source gap
        turn(Some(0), start + SECOND + 200, start + 3 * SECOND, false), // rotation
        turn(Some(0), start + 2 * SECOND, start + 5 * SECOND, false), // pause
        turn(Some(2), start, start + 2 * SECOND, false), // unbounded timing
        turn(None, start, start + 2 * SECOND, true),     // mix, even for a batch
        turn(Some(1), start, start + 2 * SECOND, false), // no such stem
        turn(Some(0), start + 4 * SECOND, r.end + 1, false), // outside recording
    ];
    let (p, c) = planned(&r, &cases);
    assert!(p.is_empty());
    assert_eq!((c.no_timing, c.no_source), (5, 2));
    let (p, _) = planned(&r, &[turn(Some(0), start + 4 * SECOND, r.end, false)]);
    assert_eq!(
        (p[0].sample, p[0].stop, p[0].first),
        (16_000, 48_000, start + 4 * SECOND)
    );
    assert_eq!(p[0].part.seq, 1);
}

#[test]
fn unmapped_batch_uses_only_its_named_unique_stem_and_never_a_live_turn() {
    let mut t = track(1, "Program audio", 3 * SECOND);
    t.parts[0] = part("Program audio-2-31-part001.flac", 1, SECOND, 2 * SECOND);
    t.uncertain = true; // no timeline was available; the batch used the saved-file clock
    let mut r = recording(0, 3 * SECOND, vec![t]);
    r.session.clear();
    r.spans.clear();
    let a = SECOND + 1;
    let b = 3 * SECOND - 1;
    let (p, c) = planned(&r, &[turn(Some(1), a, b, true), turn(Some(1), a, b, false)]);
    assert_eq!(p.len(), 1);
    assert_eq!(
        (p[0].first, p[0].sample, p[0].stop),
        (SECOND + 3, 1, 31_999)
    );
    assert_eq!(c.no_timing, 1);
    for name in [
        "Program audio-1-31-part001.wav",
        "Program audio-2-extra-1-31.wav",
        "Combined-31.wav",
        "Program audio-2-30.wav",
        "unrelated.wav",
    ] {
        r.tracks[0].parts[0].file.path = name.into();
        let (p, c) = planned(&r, &[turn(Some(1), a, b, true)]);
        assert!(p.is_empty(), "{name}");
        assert_eq!(c.no_source, 1);
    }
    r.tracks[0].parts[0].file.path = "Program audio-2-31-part001.mp3".into();
    let (p, c) = planned(&r, &[turn(Some(1), a, b, true)]);
    assert!(p.is_empty());
    assert_eq!(c.unsupported, 1);
    assert!(!c.empty().retry);
}

#[test]
fn respects_total_decoder_and_inference_budgets_and_gives_each_source_a_turn() {
    let end = 3600 * SECOND;
    let mut r = recording(
        0,
        end,
        vec![
            track(0, "Program", end),
            track(1, "Microphone", end),
            track(2, "Line", end),
        ],
    );
    let passages = [
        turn(Some(0), 0, end, false),
        turn(Some(1), 0, end, false),
        turn(Some(2), end - 2 * SECOND, end, false),
    ];
    let (p, c) = planned(&r, &passages);
    assert_eq!(p.len(), ATTEMPTS);
    assert_eq!(p.iter().filter(|e| e.ordinal == 0).count(), ATTEMPTS / 2);
    assert_eq!(p.iter().filter(|e| e.ordinal == 1).count(), ATTEMPTS / 2);
    assert!(
        p.iter()
            .all(|e| e.ordinal != 2 && e.stop - e.sample <= MAX_ANALYSIS_SAMPLES as u64)
    );
    assert!(c.limited);
    let mut decoded = 0;
    for group in p.chunk_by(|a, b| a.ordinal == b.ordinal) {
        for slots in group.windows(2) {
            assert!(slots[0].stop <= slots[1].sample);
        }
        decoded += group.last().unwrap().stop * 2;
    }
    assert!(decoded <= DECODE_BYTES);
    // A different rotation at the far end of the same recording starts with
    // decoder position zero. It still qualifies without traversing the first file.
    r.tracks[2].parts[0].frames = end - 3 * SECOND;
    r.tracks[2].parts.push(part(
        "Line-3-31-part001.wav",
        1,
        end - 3 * SECOND,
        3 * SECOND,
    ));
    let (p, _) = planned(&r, &passages);
    assert!(
        p.iter()
            .any(|e| e.ordinal == 2 && e.part.seq == 1 && e.sample == 16_000)
    );
}

#[test]
fn includes_discarded_prefixes_in_the_limit_and_does_not_read_late_passages() {
    let frames = 3600 * SECOND;
    let r = recording(
        0,
        frames,
        vec![track(0, "Program", frames), track(1, "Microphone", frames)],
    );
    let (p, c) = planned(
        &r,
        &[
            turn(Some(0), 236 * SECOND, 240 * SECOND, false),
            turn(Some(1), 235 * SECOND, 239 * SECOND, false),
        ],
    );
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].ordinal, 1); // cheaper of two otherwise unrepresented sources
    assert_eq!(p[0].stop * 2, 239 * 16_000 * 2);
    assert!(c.limited);
    let (p, c) = planned(&r, &[turn(Some(0), frames - 3 * SECOND, frames, false)]);
    assert!(p.is_empty() && c.limited);
    assert!(c.empty().message.contains("analysis limit"));
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "catchup-voice-replay-{}-{}-{}",
            std::process::id(),
            audio_capture::archive::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn create(&self, ext: &str, frames: usize) -> (Recording, PathBuf) {
        let path = self.0.join(format!("Microphone-1-31.{ext}"));
        let rate = if ext == "wav" { 16_000 } else { 48_000 };
        let mut writer = audio_capture::encode::Writer::open(&path, ext, rate, 1, 48, 5).unwrap();
        let signal = (0..frames)
            .flat_map(|n| {
                let wave = (n as f32 * 0.03).sin() * (0.15 + 0.1 * (n as f32 * 0.0009).sin());
                [wave, wave]
            })
            .collect::<Vec<_>>();
        writer.write(&signal).unwrap();
        writer.finish().unwrap();
        let mut t = track(0, "Microphone", frames as u64);
        t.parts[0].file = FileStamp::new(path.clone(), &path.metadata().unwrap());
        t.parts[0].sha256 = audio_capture::archive::sha256_file(&path).unwrap();
        (recording(1001, frames as u64, vec![t]), path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn decodes_the_exact_saved_wav_and_opus_slice_without_reapplying_codec_delay() {
    let f = Fixture::new();
    for ext in ["wav", "opus"] {
        let (r, path) = f.create(ext, 120_003);
        let (mut reference, _) =
            crate::video::PcmReader::open_local(&File::open(&path).unwrap()).unwrap();
        let mut all = Vec::new();
        reference.read_to_end(&mut all).unwrap();
        // The recorder's Ogg granule trims both encoder delay and its padded final packet.
        if ext == "opus" {
            assert_eq!(all.len(), 40_001 * 2);
        }
        let (p, mut c) = planned(&r, &[turn(Some(0), r.first + 48_001, r.end, false)]);
        assert_eq!(
            (p[0].first, p[0].sample, p[0].stop),
            (r.first + 48_003, 16_001, 40_001)
        );
        let mut received = Vec::new();
        decode(&p, &mut c, |e, pcm| {
            assert_eq!(e.first, r.first + 48_003);
            received.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
            Ok(())
        })
        .unwrap();
        assert_eq!(c.checked, 1);
        assert_eq!(received.as_slice(), &all[16_001 * 2..40_001 * 2], "{ext}");
    }
}

#[test]
fn locked_or_replaced_file_is_retryable_without_analyzing_another_version() {
    let f = Fixture::new();
    let (r, path) = f.create("wav", 96_000);
    let (p, mut c) = planned(&r, &[turn(Some(0), r.first, r.end, false)]);
    let writer = OpenOptions::new().write(true).open(&path).unwrap();
    assert!(
        decode(&p, &mut c, |_, _| panic!("locked audio reached analysis"))
            .unwrap_err()
            .retry
    );
    drop(writer);
    fs::write(path, b"different recording").unwrap();
    assert!(
        decode(&p, &mut c, |_, _| panic!("changed audio reached analysis"))
            .unwrap_err()
            .retry
    );
    assert_eq!(c.checked, 0);
}
