use super::*;
use crate::archive::Store;
use serde_json::json;
use std::fs;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static SERIAL: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "catchup-fixture-{}-{}-{}",
            std::process::id(),
            crate::archive::now_ms(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn locations(&self) -> Locations {
        Locations {
            folders: vec![self.0.clone()],
            receipts: None,
            use_settings: false,
        }
    }
    fn audio_and_batch(&self) -> [PathBuf; 3] {
        let audio = self.0.join("Short.wav");
        let count = 16_000u32;
        let data = count * 2;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(count.to_le_bytes());
        wav.extend(data.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data.to_le_bytes());
        wav.resize(wav.len() + data as usize, 0);
        fs::write(&audio, wav).unwrap();
        let json = self.0.join("Short-ffffffffffffffff.json");
        let text = json.with_extension("txt");
        fs::write(&json,json!({"segments":[{"start":0.1,"end":0.7,"text":"Earlier speech."}],"text":"Earlier speech."}).to_string()).unwrap();
        fs::write(&text, "Earlier speech.").unwrap();
        let jobs = self.0.join(".audio-capture-jobs");
        fs::create_dir(&jobs).unwrap();
        let id = "f".repeat(64);
        fs::write(jobs.join(format!("{id}.json")),json!({
            "version":1,"identity":id,"status":"complete","input":audio,"source_sha256":crate::archive::sha256_file(&audio).unwrap(),
            "text":text,"json":json
        }).to_string()).unwrap();
        [audio, json, text]
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn wav_frames(mut file: &File, _: &Path) -> Result<u64, String> {
    let mut header = [0; 44];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    assert_eq!(&header[8..12], b"WAVE");
    let count = u32::from_le_bytes(header[40..44].try_into().unwrap()) as u64 / 2;
    Ok(count * 3)
}
fn no_journal(_: &Path, _: Option<&str>) -> Result<LiveJournal, String> {
    panic!("No live transcript was listed")
}

#[test]
fn interruption_after_recording_commit_resumes_transcript_and_unchanged_files_stay_closed() {
    let root = Fixture::new();
    let paths = root.audio_and_batch();
    let db = Store::open(root.0.join("library.db")).unwrap();
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bring_in(
            &db,
            root.locations(),
            &mut Progress::default(),
            &mut |p| {
                if p.phase == Phase::Recordings && p.recordings == 1 {
                    panic!("Stop after committed recording")
                }
            },
            wav_frames,
            no_journal,
        )
        .unwrap();
    }));
    assert!(stopped.is_err());
    drop(db);
    let db = Store::open_existing(root.0.join("library.db")).unwrap();
    let mut p = Progress::default();
    bring_in(
        &db,
        root.locations(),
        &mut p,
        &mut |_| {},
        |_, _| panic!("Reopened committed audio"),
        no_journal,
    )
    .unwrap();
    assert_eq!((p.recordings, p.transcripts, p.skipped), (0, 1, 0));
    let rows = db.list_windows(10).unwrap();
    assert_eq!(rows.len(), 1);
    let audio = db.list_segments(&rows[0].id).unwrap();
    assert_eq!(audio.len(), 1);
    let words = db.turns_for_window(&rows[0].id).unwrap();
    assert_eq!(words.len(), 1);
    assert_eq!((words[0].start_ms, words[0].end_ms), (100, 700));
    assert_eq!(words[0].source_id.as_ref(), Some(&audio[0].source_id));
    assert_eq!(db.search("Earlier", 10).unwrap().len(), 1);
    // Any attempt to open these files now returns ERROR_SHARING_VIOLATION. Directory listings
    // still have their sizes and timestamps, so cached items require no content reads at all.
    let held: Vec<_> = paths
        .iter()
        .map(|f| OpenOptions::new().read(true).share_mode(0).open(f).unwrap())
        .collect();
    let mut again = Progress::default();
    bring_in(
        &db,
        root.locations(),
        &mut again,
        &mut |_| {},
        |_, _| panic!("Read unchanged audio"),
        no_journal,
    )
    .unwrap();
    assert_eq!(
        (again.recordings, again.transcripts, again.skipped),
        (0, 0, 0)
    );
    drop(held);
    fs::remove_file(&paths[0]).unwrap();
    bring_in(
        &db,
        root.locations(),
        &mut Progress::default(),
        &mut |_| {},
        wav_frames,
        no_journal,
    )
    .unwrap();
    assert_eq!(db.list_windows(10).unwrap().len(), 1);
    assert_eq!(
        db.list_segments(&rows[0].id).unwrap()[0].path,
        audio[0].path
    );
}

#[test]
fn locked_transcript_retries_without_a_timestamp_change_and_empty_text_is_not_imported() {
    let root = Fixture::new();
    let path = root.0.join("Earlier-0123456789abcdef.txt");
    fs::write(&path, "Earlier text").unwrap();
    fs::write(
        root.0.join("Other-0123456789abcdef.json"),
        "{\"segments\":[],\"text\":\"\"}",
    )
    .unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let db = Store::open_in_memory().unwrap();
    let mut p = Progress::default();
    let mut lines = Vec::new();
    bring_in(
        &db,
        root.locations(),
        &mut p,
        &mut |s| lines.push(s.clone()),
        wav_frames,
        no_journal,
    )
    .unwrap();
    assert_eq!((p.transcripts, p.skipped), (0, 2));
    assert!(
        lines
            .iter()
            .any(|p| p.message.contains("could not be opened"))
    );
    drop(held);
    let mut next = Progress::default();
    bring_in(
        &db,
        root.locations(),
        &mut next,
        &mut |_| {},
        wav_frames,
        no_journal,
    )
    .unwrap();
    assert_eq!((next.transcripts, next.skipped), (1, 0));
    assert_eq!(db.search("Earlier", 10).unwrap().len(), 1);
    fs::write(
        root.0.join("Later-0123456789abcdef.txt"),
        "Recovered from the previous transcript folder.",
    )
    .unwrap();
    let moved = Locations {
        folders: Vec::new(),
        receipts: None,
        use_settings: false,
    };
    let mut later = Progress::default();
    bring_in(&db, moved, &mut later, &mut |_| {}, wav_frames, no_journal).unwrap();
    assert_eq!((later.transcripts, later.skipped), (1, 0));
    assert_eq!(db.search("Recovered", 10).unwrap().len(), 1);
}

#[test]
fn progress_has_one_line_even_with_a_path_and_parse_rejects_incomplete_updates() {
    let p = Progress {
        phase: Phase::Transcripts,
        done: 1,
        total: 2,
        message: "Reading C:\\recordings\\quoted \"text\"".into(),
        ..Default::default()
    };
    let line = p.to_line();
    assert_eq!(line.lines().count(), 1);
    assert_eq!(Progress::parse(&line), Some(p));
    assert!(Progress::parse("{\"phase\":\"transcripts\"}").is_none());
}
