use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

// No microphone, user profile, model, or network. Each test owns its files.
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "capture-reader-{}-{}-{}",
            std::process::id(),
            crate::archive::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn wav(&self, name: &str, samples: u32, rate: u32) -> FileStamp {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = samples * 2;
        let mut wav = Vec::with_capacity(44 + bytes as usize);
        wav.extend(b"RIFF");
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 2).to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for sample in 0..samples {
            wav.extend((sample as i16 % 101).to_le_bytes());
        }
        fs::write(&path, wav).unwrap();
        stamp(path)
    }
    fn lines(&self, name: &str, rows: &[Value]) -> FileStamp {
        let path = self.0.join(name);
        let mut out = File::create(&path).unwrap();
        for row in rows {
            serde_json::to_writer(&mut out, row).unwrap();
            out.write_all(b"\n").unwrap();
        }
        drop(out);
        stamp(path)
    }
    fn read(&self, id: &str, files: &[FileStamp]) -> Result<Loaded, LoadError> {
        load(&self.0, id, files, &mut wav_probe)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn stamp(path: PathBuf) -> FileStamp {
    let meta = path.metadata().unwrap();
    FileStamp::new(path, &meta)
}
fn stamp_at(file: &FileStamp, ms: u64) -> FileStamp {
    let writable = OpenOptions::new().write(true).open(&file.path).unwrap();
    writable
        .set_modified(UNIX_EPOCH + Duration::from_millis(ms))
        .unwrap();
    drop(writable);
    stamp(file.path.clone())
}
fn wav_probe(mut file: &File, _: &Path) -> Result<u64, String> {
    let mut header = [0u8; 44];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    if &header[..4] != b"RIFF" || &header[8..16] != b"WAVEfmt " || &header[36..40] != b"data" {
        return Err("Not a PCM WAV".into());
    }
    let rate = u32::from_le_bytes(header[24..28].try_into().unwrap());
    let align = u16::from_le_bytes(header[32..34].try_into().unwrap());
    let data = u32::from_le_bytes(header[40..44].try_into().unwrap());
    if u64::from(data) + 44 != file.metadata().unwrap().len() || rate == 0 || align == 0 {
        return Err("Invalid PCM length".into());
    }
    Ok(u64::from(data) / u64::from(align) * RATE / u64::from(rate))
}
fn header(
    id: &str,
    labels: &[&str],
    files: &[(String, Option<u16>)],
    start: u64,
    mapped: u64,
    saved: u64,
) -> Value {
    json!({"type":"recording","v":1,"recording":id,"session":"session-shared","rate":48000,
        "sources":labels,"outputs":files.iter().map(|(file,source)|json!({"file":file,"source":source})).collect::<Vec<_>>(),
        "format":"wav","output_rate":48000,"seek_precision":"pcm-frame","start":start,"mapped_from":mapped,"saved_at_mapped_from":saved})
}
fn span(kind: &str, first: u64, end: u64, saved: u64) -> Value {
    json!({"type":"span","kind":kind,"start":first,"end":end,"saved":saved})
}
fn end(at: u64, saved: u64) -> Value {
    json!({"type":"end","end":at,"saved_frames":saved,"complete":true})
}
fn identity_row(stamp: &FileStamp) -> Value {
    let id = media::identity(&stamp.open().unwrap()).unwrap();
    json!({"type":"file_identity","file":leaf(&stamp.path),"bytes":id.bytes,"last_write":id.modified,"volume":id.volume,"file_index":id.index})
}
fn pcm(stamp: &FileStamp, first: u64, samples: u64, rate: u32) -> Value {
    json!({"type":"pcm_part","file":leaf(&stamp.path),"first_sample":first,"samples":samples,"rate":rate})
}
fn layout(track: &Track) -> Vec<(u32, u64, u64)> {
    track
        .parts
        .iter()
        .map(|p| (p.seq, p.saved_start, p.frames))
        .collect()
}

#[test]
fn recognizes_both_rotation_levels_and_not_transcript_publications() {
    for name in [
        "Combined-73.opus",
        "Desk-2-73-part001.flac",
        "Desk-2-73-part1000.mp3",
        "Desk-2-73_part2.wav",
        "Desk-2-73-part001_part3.WAV",
        "機器-1-73.wav",
    ] {
        assert_eq!(recording_id(name).as_deref(), Some("73"), "{name}");
        assert!(is_audio(name));
    }
    for name in [
        "Desk-2-73.segments.jsonl",
        "Recording-73.timeline.jsonl",
        "Recording-73.timeline.partial.jsonl",
        "Desk-2-73-part001.wav.part",
        "Desk-2-73.wav_part2.part",
    ] {
        assert_eq!(recording_id(name).as_deref(), Some("73"), "{name}");
        assert!(!is_audio(name));
    }
    for name in [
        "untitled.wav",
        "Desk-1-73.mp4",
        "Markers-73.labels.txt",
        "Transcript-73.segments.jsonl",
        "Transcript-live-abc-b-0.segments.jsonl",
        "Transcript-live-abc-b-0-2.segments.jsonl",
        "Transcript-older-2.segments.jsonl",
        "Desk-1-73-part000.wav",
        "Desk-1-73_part1.wav",
        "Desk-1-73_part2.flac",
        "Recording-73.live.partial.jsonl",
        "Desk-1-73.wav.txt",
        r"..\Desk-1-73.wav",
    ] {
        assert!(recording_id(name).is_none(), "{name}");
        assert!(!is_audio(name));
    }
}

#[test]
fn captures_wall_time_mapped_suffix_source_loss_and_mix_without_inventing_prefix() {
    let f = Fixture::new();
    let wall: i64 = 1_735_698_600_123;
    let id = ((u128::from(wall as u64) * 1_000_000 << 32) | 81).to_string();
    let first = 96_000;
    let from = first + 1_440;
    let end_at = from + 3_840;
    let names = [
        (format!("App-1-{id}.wav"), Some(0)),
        (format!("Mic-2-{id}.wav"), Some(1)),
        (format!("Combined-{id}.wav"), None),
    ];
    let mut files = Vec::new();
    let mut rows = vec![
        header(
            &id,
            &["Program audio", "Microphone"],
            &names,
            first,
            from,
            480,
        ),
        span("saved", from, from + 960, 480),
        span("pause", from + 960, from + 1920, 1440),
        span("saved", from + 1920, from + 2880, 1440),
        span("silence", from + 2880, end_at, 2400),
        json!({"type":"source_gap","source":0,"start":from+200,"end":from+500}),
        json!({"type":"source_gap","source":0,"start":from+300,"end":from+550}),
        json!({"type":"source_gap","source":1,"start":from+520,"end":from+720}),
        json!({"type":"timing_uncertain","source":1,"observed_at":from+2000}),
        json!({"type":"transcript","interval":"text-one","start":from,"end":end_at}),
    ];
    for (name, _) in &names {
        let audio = f.wav(name, 2_400, 48_000);
        rows.push(identity_row(&audio));
        rows.push(pcm(&audio, 0, 2400, 48000));
        files.push(audio);
    }
    rows.push(end(end_at, 2400));
    files.push(f.lines(&format!("Recording-{id}.timeline.jsonl"), &rows));
    let mut probed = Vec::new();
    let loaded = load(&f.0, &id, &files, &mut |file, path| {
        probed.push(path.to_owned());
        wav_probe(file, path)
    })
    .unwrap();
    assert!(loaded.skipped.is_empty(), "{:?}", loaded.skipped);
    assert!(!loaded.retry);
    let r = loaded.recording;
    assert_eq!(r.recording, id);
    assert_eq!(r.session, "session-shared");
    assert_eq!((r.first, r.end), (first, end_at));
    assert_eq!((r.started_at, r.ended_at), (wall, wall + 110));
    let local: String = rusqlite::Connection::open_in_memory()
        .unwrap()
        .query_row(
            "SELECT strftime('%Y-%m-%d %H:%M', ?1 / 1000, 'unixepoch', 'localtime')",
            [wall],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        r.title.contains(&local)
            && r.title.contains("Microphone")
            && r.title.contains("Program audio"),
        "{}",
        r.title
    );
    assert!(r.complete);
    assert_eq!(
        r.spans
            .iter()
            .map(|s| (s.first, s.end, s.saved))
            .collect::<Vec<_>>(),
        [(from, from + 960, 480), (from + 1920, from + 2880, 1440)]
    );
    assert_eq!(
        (
            &*r.overlaps[0].interval,
            r.overlaps[0].first,
            r.overlaps[0].end
        ),
        ("text-one", from, end_at)
    );
    assert_eq!(
        r.tracks
            .iter()
            .map(|t| (t.ordinal, t.label.as_str(), t.gap_frames, t.uncertain))
            .collect::<Vec<_>>(),
        [
            (Some(0), "Program audio", 350, false),
            (Some(1), "Microphone", 200, true),
            (None, "Combined", 520, true)
        ]
    );
    assert_eq!(r.tracks[0].gaps, [(from + 200, from + 550)]);
    assert_eq!(r.tracks[2].gaps, [(from + 200, from + 720)]);
    assert_eq!(probed.len(), 3);
    for track in &r.tracks {
        assert_eq!(layout(track), [(0, 0, 2400)]);
        let part = &track.parts[0];
        assert_eq!(
            probed
                .iter()
                .filter(|&path| path == &part.file.path)
                .count(),
            1
        );
        assert_eq!(
            part.sha256,
            format!("{:x}", Sha256::digest(fs::read(&part.file.path).unwrap()))
        );
    }
}

#[test]
fn normalizes_mono_segment_counts_and_combines_wav_rollover_offsets_at_output_rate() {
    let f = Fixture::new();
    let base = f.wav("Combined-22.wav", 2, 16_000);
    let roll = f.wav("Combined-22_part2.wav", 2, 16_000);
    let next = f.wav("Combined-22-part001.wav", 2, 16_000);
    let mut begin = header(
        "22",
        &["Microphone"],
        &[("Combined-22.wav".into(), None)],
        800,
        800,
        0,
    );
    begin["output_rate"] = json!(16000);
    let timeline = f.lines(
        "Recording-22.timeline.jsonl",
        &[
            begin,
            span("saved", 800, 820, 0),
            pcm(&base, 0, 2, 16000),
            pcm(&roll, 2, 2, 16000),
            pcm(&next, 0, 2, 16000),
            end(820, 20),
        ],
    );
    let manifest = f.lines(
        "Combined-22.segments.jsonl",
        &[
            json!({"path":"Combined-22.wav","start_frame":0,"frames":26}),
            json!({"path":next.path,"start_frame":26,"frames":14}),
        ],
    );
    let loaded = f
        .read("22", &[next, roll, timeline, manifest, base])
        .unwrap();
    assert!(loaded.skipped.is_empty(), "{:?}", loaded.skipped);
    assert_eq!(loaded.recording.tracks[0].ordinal, None);
    assert_eq!(
        layout(&loaded.recording.tracks[0]),
        [(0, 0, 6), (1, 6, 7), (2, 13, 7)]
    );
    assert!(loaded.recording.complete);
}

#[test]
fn timeline_free_audio_keeps_its_source_and_file_clock_without_guessing_capture_spans() {
    let f = Fixture::new();
    let audio = f.wav("Desk-mix-3-8.wav", 960, 48000);
    let at = 1_700_000_000_000;
    let audio = stamp_at(&audio, at as u64);
    let loaded = f.read("8", &[audio]).unwrap();
    let r = loaded.recording;
    assert_eq!((r.started_at, r.ended_at), (at - 20, at));
    assert_eq!((r.first, r.end), (0, 960));
    assert!(r.session.is_empty() && r.overlaps.is_empty() && r.spans.is_empty());
    assert_eq!(
        (r.tracks[0].label.as_str(), r.tracks[0].ordinal),
        ("Desk-mix", Some(2))
    );
    assert!(r.tracks[0].uncertain && !r.complete);
}

#[test]
fn later_segment_needs_an_evidenced_start_even_when_all_earlier_media_are_missing() {
    let f = Fixture::new();
    let later = f.wav("Mic-1-14-part002.wav", 480, 48000);
    let no_origin = f.read("14", std::slice::from_ref(&later)).unwrap_err();
    assert!(!no_origin.retry && no_origin.message.contains("position is unknown"));
    let manifest = f.lines(
        "Mic-1-14.segments.jsonl",
        &[json!({"path":later.path,"start_frame":2400,"frames":960})],
    );
    let loaded = f.read("14", &[later, manifest]).unwrap();
    assert_eq!(layout(&loaded.recording.tracks[0]), [(2, 1200, 480)]);
    assert!(!loaded.recording.complete && !loaded.skipped.is_empty());
    assert!(loaded.recording.spans.is_empty());
}

#[test]
fn discovers_declared_folders_before_opening_only_supplied_file_versions() {
    let f = Fixture::new();
    let name = "audio/Combined-45.wav";
    let audio = f.wav(name, 960, 48000);
    let begin = header("45", &["Program audio"], &[(name.into(), None)], 0, 0, 0);
    let map = f.lines(
        "Recording-45.timeline.jsonl",
        &[
            begin,
            span("saved", 0, 960, 0),
            identity_row(&audio),
            pcm(&audio, 0, 960, 48000),
            end(960, 960),
        ],
    );
    let seg = f.lines(
        "Combined-45.segments.jsonl",
        &[json!({"path":audio.path,"start_frame":0,"frames":1920})],
    );
    let needed = audio.path.parent().unwrap().to_owned();
    // The file exists, but the caller hasn't enumerated it yet.
    for input in [&map, &seg] {
        let plan = f.read("45", std::slice::from_ref(input)).unwrap();
        assert!(plan.retry && plan.recording.tracks.is_empty());
        assert!(plan.recording.folders.contains(&needed));
    }
    let loaded = load(&needed, "45", &[map, seg, audio.clone()], &mut wav_probe).unwrap();
    assert_eq!(loaded.recording.folder, f.0);
    assert_eq!(loaded.recording.tracks[0].parts[0].file, audio);
    assert!(
        !loaded.retry && loaded.recording.complete,
        "{:?}",
        loaded.skipped
    );
}

#[test]
fn defers_live_outputs_as_a_group_but_salvages_an_abandoned_rotation() {
    let f = Fixture::new();
    let audio = f.wav("Combined-24.wav", 480, 48000);
    let active = f.wav("Combined-24-part001.wav.part", 40, 48000);
    let mut probes = 0;
    let busy = load(
        &f.0,
        "24",
        &[audio.clone(), active.clone()],
        &mut |file, path| {
            probes += 1;
            wav_probe(file, path)
        },
    )
    .unwrap_err();
    assert!(busy.retry && busy.message.contains("still being saved"));
    assert_eq!(probes, 0);
    let stale = stamp_at(&active, 1_700_000_000_000);
    let held = OpenOptions::new().write(true).open(&stale.path).unwrap();
    let locked = f.read("24", &[stale.clone(), audio.clone()]).unwrap_err();
    assert!(locked.retry && locked.message.contains("could not be opened"));
    drop(held);
    let rescued = f.read("24", &[stale, audio.clone()]).unwrap();
    assert!(!rescued.retry && !rescued.recording.complete);
    assert_eq!(layout(&rescued.recording.tracks[0]), [(0, 0, 480)]);
    assert!(!rescued.skipped.is_empty());
    let h = header(
        "24",
        &["Microphone"],
        &[("Combined-24.wav".into(), None)],
        0,
        0,
        0,
    );
    for suffix in ["timeline.jsonl", "timeline.partial.jsonl"] {
        let map = f.lines(
            &format!("Recording-24.{suffix}"),
            &[h.clone(), span("saved", 0, 240, 0)],
        );
        let err = f.read("24", &[audio.clone(), map.clone()]).unwrap_err();
        assert!(
            err.retry && err.message.contains("still being saved"),
            "{err}"
        );
        let old = stamp_at(&map, 1_700_000_000_000);
        let saved = f.read("24", &[audio.clone(), old]).unwrap();
        assert!(!saved.retry && !saved.recording.complete);
        assert_eq!(saved.recording.end, 480);
        assert_eq!(
            saved
                .recording
                .spans
                .iter()
                .map(|s| (s.first, s.end, s.saved))
                .collect::<Vec<_>>(),
            [(0, 240, 0)]
        );
    }
}

#[test]
fn refuses_inconsistent_frame_metadata_and_never_attaches_a_different_file_identity() {
    let f = Fixture::new();
    let audio = f.wav("App-1-25.wav", 480, 48000);
    let name = "Recording-25.timeline.jsonl";
    let h = header(
        "25",
        &["Program"],
        &[("App-1-25.wav".into(), Some(0))],
        100,
        100,
        0,
    );
    for bad in [
        json!({"type":"source_gap","source":0,"start":-1,"end":220}),
        json!({"type":"source_gap","source":1,"start":100,"end":120}),
        json!({"type":"source_gap","source":0,"start":300,"end":800}),
        span("saved", 580, 600, 400),
        span("saved", 520, 580, 480),
        json!({"type":"pcm_part","file":"App-1-25.wav","first_sample":1,"samples":480,"rate":48000}),
        json!({"type":"transcript","interval":"unmapped","start":0,"end":580}),
    ] {
        let map = f.lines(
            name,
            &[h.clone(), span("saved", 100, 580, 0), bad, end(580, 480)],
        );
        let loaded = f.read("25", &[audio.clone(), map]).unwrap();
        assert!(!loaded.retry && !loaded.recording.complete);
        assert!(loaded.recording.spans.is_empty() && loaded.recording.overlaps.is_empty());
        assert!(loaded.recording.tracks[0].uncertain && !loaded.skipped.is_empty());
    }
    let mut wrong = identity_row(&audio);
    wrong["file_index"] = json!(wrong["file_index"].as_u64().unwrap() ^ 1);
    let map = f.lines(name, &[h, span("saved", 100, 580, 0), wrong, end(580, 480)]);
    let err = f.read("25", &[audio, map]).unwrap_err();
    assert!(!err.retry && err.message.contains("changed since it was recorded"));
}

#[test]
fn probes_real_opus_and_rejects_undecodable_or_empty_streams() {
    let f = Fixture::new();
    let opus = f.0.join("Combined-26.opus");
    let mut writer = crate::encode::Writer::open(&opus, "opus", 48000, 1, 48, 5).unwrap();
    writer.write(&[0.0; 1602]).unwrap();
    writer.finish().unwrap();
    let opus = stamp(opus);
    let opus_probe = |file: &File, _: &Path| -> Result<u64, String> {
        let mut stream = ogg::reading::PacketReader::new(file);
        let mut packet = || {
            stream
                .read_packet()
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Unfinished Opus file".to_owned())
        };
        let head = packet()?;
        if head.data.len() != 19 || !head.data.starts_with(b"OpusHead") {
            return Err("Not an Opus stream".into());
        }
        let skip = u16::from_le_bytes([head.data[10], head.data[11]]);
        if !packet()?.data.starts_with(b"OpusTags") {
            return Err("Missing tags".into());
        }
        let mut decoder =
            opus::Decoder::new(48000, opus::Channels::Mono).map_err(|e| e.to_string())?;
        let mut pcm = [0i16; 5760];
        let mut decoded = 0;
        loop {
            let p = packet()?;
            decoded += decoder
                .decode(&p.data, &mut pcm, false)
                .map_err(|e| e.to_string())? as u64;
            if p.last_in_stream() {
                return decoded
                    .min(p.absgp_page())
                    .checked_sub(u64::from(skip))
                    .ok_or_else(|| "Invalid Opus end".to_owned());
            }
        }
    };
    let loaded = load(&f.0, "26", std::slice::from_ref(&opus), &mut { opus_probe }).unwrap();
    assert_eq!(layout(&loaded.recording.tracks[0]), [(0, 0, 801)]);
    for bytes in [b"Not recorded audio".as_slice(), b""] {
        fs::write(&opus.path, bytes).unwrap();
        let err = load(&f.0, "26", &[stamp(opus.path.clone())], &mut { opus_probe }).unwrap_err();
        assert!(
            !err.retry && (err.message.contains("decoded") || err.message.contains("empty")),
            "{err}"
        );
    }
}

#[test]
fn writer_relative_folder_in_a_segment_path_is_not_appended_twice() {
    let f = Fixture::new();
    let audio = f.wav("Combined-32.wav", 480, 48000);
    let relative = Path::new(f.0.file_name().unwrap()).join("Combined-32.wav");
    let manifest = f.lines(
        "Combined-32.segments.jsonl",
        &[json!({"path":relative,"start_frame":0,"frames":960})],
    );
    let loaded = f.read("32", &[manifest, audio]).unwrap();
    assert_eq!(loaded.recording.folders, [f.0.clone()]);
    assert!(loaded.recording.complete && loaded.skipped.is_empty());
    assert!(loaded.recording.spans.is_empty());
}
