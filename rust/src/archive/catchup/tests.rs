use super::*;
use crate::archive::{
    NewNoteSource, NewSegment, WindowState, validate_archive_schema, validate_bound_archive_schema,
};
use crate::catchup::{FileStamp, Overlap, Passage, Span};
use std::fs;

mod voice_replay;

const AT: i64 = 1_520_000_000_000;
const FIRST: u64 = 480_000;
const LIVE: &str = "live_aedbbf9cbc869c837d4e59c493b81dd1";
const MIC: &str = "src_a27de1c8c6aa2ded0f4fa556a16379f4";

struct Files(PathBuf);
impl Files {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "{}-{}",
            new_id("archive-catchup"),
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn part(path: PathBuf, seq: u32, start: u64, frames: u64) -> Part {
    Part {
        file: FileStamp {
            path,
            bytes: 44 + 2 * frames,
            modified: (AT as u64 + 11_644_473_600_000) * 10_000,
        },
        seq,
        saved_start: start,
        frames,
        sha256: format!("{:064x}", seq + 1),
    }
}
fn recording(id: &str, first: u64, frames: u64) -> Recording {
    let folder = PathBuf::from(r"C:\capture-fixture");
    Recording {
        recording: id.into(),
        session: "capture-clock".into(),
        first,
        end: first + frames,
        started_at: AT + ms(first - FIRST),
        ended_at: AT + ms(first - FIRST + frames),
        title: format!("Recording {id}"),
        complete: true,
        tracks: vec![Track {
            ordinal: Some(0),
            label: "Microphone".into(),
            parts: vec![part(
                folder.join(format!("Microphone-1-{id}.wav")),
                0,
                0,
                frames,
            )],
            gaps: vec![],
            gap_frames: 0,
            uncertain: false,
        }],
        overlaps: vec![Overlap {
            interval: "live-1".into(),
            first,
            end: first + frames,
        }],
        spans: vec![Span {
            first,
            end: first + frames,
            saved: 0,
        }],
        folders: vec![folder.clone()],
        folder,
    }
}
fn add(db: &Store, r: &Recording) -> String {
    db.catchup_recording(
        &r.recording,
        "media-1",
        r,
        "added",
        &serde_json::to_string(r).unwrap(),
    )
    .unwrap();
    db.catchup_recording_id(&r.recording).unwrap().unwrap()
}
fn live(first: u64, end: u64, turns: &[(usize, u64, u64, &str)]) -> LiveJournal {
    LiveJournal {
        id: LIVE.into(),
        digest: "69".repeat(32),
        session: "capture-clock".into(),
        interval: "live-1".into(),
        first,
        end,
        ended_at: AT + end_ms(end - FIRST),
        complete: true,
        labels: vec!["Microphone".into(), "Application".into()],
        turns: turns
            .iter()
            .map(|&(ordinal, first, end, text)| Passage {
                ordinal,
                first,
                end,
                text: text.into(),
            })
            .collect(),
    }
}
fn existing_live(db: &Store, j: &LiveJournal, key: &str) -> crate::archive::LiveIndexOutcome {
    let sources = [
        LiveIndexSource {
            id: MIC,
            label: "Microphone",
            kind: SourceKind::Microphone,
            coverage: CoverageState::Complete,
            gap_ms: 0,
        },
        LiveIndexSource {
            id: "src_a27de1c8c7aa2ded0f4fa556a1637b2f",
            label: "Application",
            kind: SourceKind::Unknown,
            coverage: CoverageState::Silent,
            gap_ms: 0,
        },
    ];
    let rows: Vec<_> = j
        .turns
        .iter()
        .map(|t| NewTurn {
            source_id: Some(sources[t.ordinal].id),
            start_ms: ms(t.first - j.first),
            end_ms: end_ms(t.end - j.first),
            text: &t.text,
            confidence: None,
            person_id: None,
        })
        .collect();
    let frames: Vec<_> = j.turns.iter().map(|t| (t.first, t.end)).collect();
    db.import_live_rows(
        &LiveIndexWindow {
            id: LIVE,
            digest: &j.digest,
            title: &format!("{key} (live index)"),
            started_at: j.ended_at - end_ms(j.end - j.first),
            ended_at: j.ended_at,
            complete: true,
            sources: &sources,
            turns: &rows,
        },
        Some(&LiveIndexProvenance {
            session: &j.session,
            interval: &j.interval,
            origin: j.first,
            cutoff: j.end,
            turn_frames: &frames,
        }),
    )
    .unwrap()
}
fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}
fn interrupt(db: &Store, kind: &str) {
    db.conn
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER interrupt_receipt BEFORE INSERT ON main.catchup_ledger
        WHEN NEW.kind='{kind}' BEGIN SELECT RAISE(ABORT,'interrupted'); END;"
        ))
        .unwrap();
}
fn resume(db: &Store) {
    db.conn
        .execute_batch("DROP TRIGGER interrupt_receipt")
        .unwrap();
}
fn words(db: &Store, id: &str) -> Vec<(String, i64, i64)> {
    db.turns_for_window(id)
        .unwrap()
        .into_iter()
        .map(|t| (t.text, t.start_ms, t.end_ms))
        .collect()
}

#[test]
fn approved_v2_is_readable_before_upgrade_and_keeps_its_uuid_and_user_rows() {
    let files = Files::new();
    let path = files.0.join("library.db");
    let db = Store::open(&path).unwrap();
    let uuid = db.library_id().unwrap();
    let w = db.create_window("import", "Earlier audio").unwrap();
    db.conn.execute_batch("DROP TABLE catchup_turns; DROP TABLE catchup_sources; DROP TABLE catchup_journals;
        DROP TABLE catchup_ledger; DROP INDEX catchup_segment_path; DROP INDEX catchup_transcript_turns;
        DROP INDEX catchup_voice_timed; DROP INDEX catchup_evidence_recording;
        DROP INDEX catchup_evidence_clock; DROP INDEX catchup_legacy_voice_window;
        UPDATE schema_version SET version=2; PRAGMA user_version=2;").unwrap();
    drop(db);
    let ro =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    validate_archive_schema(&ro).unwrap();
    validate_bound_archive_schema(&ro, &uuid).unwrap();
    let wrong = if uuid.starts_with('0') {
        format!("1{}", &uuid[1..])
    } else {
        format!("0{}", &uuid[1..])
    };
    assert!(validate_bound_archive_schema(&ro, &wrong).is_err());
    drop(ro);
    assert!(Store::open_existing_bound(&path, &wrong).is_err());
    let bound = Store::open_existing_bound(&path, &uuid).unwrap();
    assert_eq!(
        count(&bound.conn, "PRAGMA user_version"),
        2,
        "bound live writer is not a schema migration"
    );
    assert_eq!(bound.get_window(&w.id).unwrap().unwrap(), w);
    drop(bound);
    let db = Store::open_existing(&path).unwrap();
    assert_eq!(db.library_id().unwrap(), uuid);
    assert_eq!(db.get_window(&w.id).unwrap().unwrap(), w);
    db.catchup_mark("receipt", "seal", "snap", "found", "directory")
        .unwrap();
    drop(db);
    let db = Store::open_existing_bound(&path, &uuid).unwrap();
    assert_eq!(
        db.catchup_ledger().unwrap()[&("receipt".into(), "seal".into())],
        ("snap".into(), "found".into(), "directory".into())
    );
}

#[test]
fn malformed_v2_marker_and_failed_v3_schema_leave_identity_and_old_header_unchanged() {
    let db = Store::open_in_memory().unwrap();
    let uuid = db.library_id().unwrap();
    db.conn.execute_batch("DROP TABLE catchup_ledger; UPDATE schema_version SET version=2; PRAGMA user_version=0;").unwrap();
    assert!(validate_archive_schema(&db.conn).is_err());
    assert!(db.migrate(false).is_err());
    db.conn
        .execute_batch("PRAGMA user_version=2; CREATE TABLE catchup_ledger(other TEXT)")
        .unwrap();
    assert!(db.migrate(false).is_err());
    assert_eq!(count(&db.conn, "SELECT version FROM schema_version"), 2);
    assert_eq!(count(&db.conn, "PRAGMA user_version"), 2);
    assert_eq!(db.library_id().unwrap(), uuid);
    assert!(db.conn.prepare("SELECT other FROM catchup_ledger").is_ok());
    db.conn
        .execute_batch(
            "UPDATE archive_identity SET library_uuid='00000000-0000-0000-0000-000000000000'",
        )
        .unwrap();
    assert!(validate_archive_schema(&db.conn).is_err());
    assert!(validate_bound_archive_schema(&db.conn, &uuid).is_err());
}

#[test]
fn recording_rollback_retry_and_disappearing_parts_preserve_references_and_real_dates() {
    let db = Store::open_in_memory().unwrap();
    let mut r = recording("parted", FIRST, 144_000);
    let track = &mut r.tracks[0];
    track.parts[0].frames = 48_000;
    track
        .parts
        .push(part(r.folder.join("second.wav"), 1, 48_000, 48_000));
    track.gap_frames = 49;
    track.gaps = vec![(FIRST + 24, FIRST + 73)];
    r.spans = vec![
        Span {
            first: FIRST,
            end: FIRST + 48_000,
            saved: 0,
        },
        Span {
            first: FIRST + 96_000,
            end: FIRST + 144_000,
            saved: 48_000,
        },
    ];
    let detail = serde_json::to_string(&r).unwrap();
    interrupt(&db, "recording");
    assert!(
        db.catchup_recording("parted", "all", &r, "retry", &detail)
            .is_err()
    );
    assert!(db.catchup_ledger().unwrap().is_empty() && db.list_windows(10).unwrap().is_empty());
    assert_eq!(count(&db.conn, "SELECT count(*) FROM segments"), 0);
    resume(&db);
    assert!(
        db.catchup_recording("parted", "all", &r, "retry", &detail)
            .unwrap()
    );
    assert!(
        !db.catchup_recording("parted", "all", &r, "retry", &detail)
            .unwrap()
    );
    let id = db.catchup_recording_id("parted").unwrap().unwrap();
    let window = db.get_window(&id).unwrap().unwrap();
    assert_eq!(
        (window.started_at, window.ended_at, window.state),
        (AT, Some(AT + 3000), WindowState::Complete)
    );
    let src = &db.list_sources(&id).unwrap()[0];
    assert_eq!(
        (src.started_at, src.ended_at, src.state),
        (AT, Some(AT + 3000), CoverageState::Partial)
    );
    let c = &db.coverage(&id).unwrap()[0];
    assert_eq!(
        (c.started_at, c.ended_at, c.gap_ms),
        (Some(AT), Some(AT + 3000), 2)
    );
    let segments = db.list_segments(&id).unwrap();
    assert_eq!(
        segments
            .iter()
            .map(|p| (p.start_ms, p.duration_ms))
            .collect::<Vec<_>>(),
        [(0, 1000), (2000, 1000)]
    );
    r.tracks[0].parts.pop();
    assert!(
        !db.catchup_recording(
            "parted",
            "one",
            &r,
            "added",
            &serde_json::to_string(&r).unwrap()
        )
        .unwrap()
    );
    assert_eq!(db.list_segments(&id).unwrap(), segments);
    assert_eq!(count(&db.conn, "SELECT count(*) FROM managed_media"), 0);
    db.catchup_mark("receipt", "parted", "physical", "found", "elsewhere")
        .unwrap();
    let ledger = db.catchup_ledger().unwrap();
    assert_eq!(ledger.len(), 2);
    assert_eq!(ledger[&("recording".into(), "parted".into())].0, "one");
    assert_eq!(db.catchup_folders().unwrap(), [r.folder]);
}

#[test]
fn candidates_come_from_recording_folders_and_referenced_media_not_source_executables() {
    let db = Store::open_in_memory().unwrap();
    let w = db.create_window("capture", "Audio").unwrap();
    db.set_window_folder(&w.id, r"C:\recordings").unwrap();
    let s = db
        .add_source(
            &w.id,
            SourceKind::Process,
            "Application",
            Some(r"C:\program-files\player.exe"),
            None,
            None,
            None,
        )
        .unwrap();
    db.add_segment(NewSegment {
        window_id: &w.id,
        source_id: &s.id,
        seq: 0,
        path: r"D:\external-audio\part.wav",
        start_ms: 0,
        duration_ms: 1,
        bytes: 90,
        sha256: "digest",
    })
    .unwrap();
    assert_eq!(
        db.catchup_folders().unwrap(),
        [
            PathBuf::from(r"C:\recordings"),
            PathBuf::from(r"D:\external-audio")
        ]
    );
}

#[test]
fn manual_file_import_reused_by_path_or_digest_preserves_titles_transcripts_and_ownership() {
    for moved in [false, true] {
        let files = Files::new();
        let db = Store::open_in_memory().unwrap();
        let original = files.0.join("previous.wav");
        fs::write(&original, [0u8; 96]).unwrap();
        let manual = db
            .import_file(&original, "Edited recording title", 0)
            .unwrap()
            .window;
        let previous = db.list_segments(&manual.id).unwrap().remove(0);
        let note = db
            .insert_transcript(
                &manual.id,
                "manual",
                None,
                "ready",
                &[NewTurn {
                    source_id: Some(&previous.source_id),
                    start_ms: 0,
                    end_ms: 5,
                    text: "Prior words",
                    confidence: Some(0.75),
                    person_id: None,
                }],
            )
            .unwrap();
        let mut r = recording("rotation", FIRST, 96_000);
        let t = &mut r.tracks[0];
        t.parts[0].frames = 48_000;
        t.parts.push(part(
            if moved {
                files.0.join("renamed.wav")
            } else {
                original
            },
            1,
            48_000,
            48_000,
        ));
        t.parts[1].sha256 = previous.sha256.clone();
        assert!(
            !db.catchup_recording(
                "rotation",
                "inputs",
                &r,
                "added",
                &serde_json::to_string(&r).unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            db.catchup_recording_id("rotation").unwrap().as_deref(),
            Some(manual.id.as_str())
        );
        assert_eq!(db.list_windows(10).unwrap().len(), 1);
        let w = db.get_window(&manual.id).unwrap().unwrap();
        assert_eq!(
            (w.title.as_str(), w.origin.as_str(), w.started_at),
            ("Edited recording title", "import", AT)
        );
        let parts = db.list_segments(&manual.id).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].id, previous.id);
        assert_eq!((parts[1].seq, parts[1].start_ms), (1, 1000));
        assert_eq!(db.list_sources(&manual.id).unwrap().len(), 1);
        assert_eq!(db.latest_transcript(&manual.id).unwrap().unwrap(), note);
        assert_eq!(count(&db.conn, "SELECT count(*) FROM managed_media"), 0);
    }
}

#[test]
fn live_clips_across_recordings_and_retains_every_unmatched_fragment_without_claiming_mixed_audio()
{
    let db = Store::open_in_memory().unwrap();
    let a = recording("first", FIRST, 48_000);
    let mut b = recording("second", FIRST + 72_000, 48_000);
    b.tracks[0].ordinal = None;
    b.tracks[0].label = "Combined".into();
    let (wa, wb) = (add(&db, &a), add(&db, &b));
    let mut foreign = recording("foreign", FIRST, 96_000);
    foreign.session = "another capture".into();
    let j = live(
        FIRST - 24_000,
        FIRST + 144_000,
        &[(0, FIRST - 12_000, FIRST + 132_000, "Boundary words")],
    );
    let matches = [
        ("second", &b),
        ("foreign", &foreign),
        ("first", &a),
        ("first", &a),
    ];
    interrupt(&db, "live");
    assert!(
        db.catchup_live("Transcript-live-1", "index", &j, &matches)
            .is_err()
    );
    assert!(db.search("Boundary", 10).unwrap().is_empty());
    assert!(db.get_window(LIVE).unwrap().is_none());
    assert_eq!(count(&db.conn, "SELECT count(*) FROM catchup_turns"), 0);
    resume(&db);
    assert!(
        db.catchup_live("Transcript-live-1", "index", &j, &matches)
            .unwrap()
    );
    assert!(
        !db.catchup_live("Transcript-live-1", "index", &j, &matches)
            .unwrap()
    );
    let aturn = &db.turns_for_window(&wa).unwrap()[0];
    assert_eq!(
        aturn.source_id.as_ref(),
        Some(&db.list_segments(&wa).unwrap()[0].source_id)
    );
    assert_eq!((aturn.start_ms, aturn.end_ms), (0, 1000));
    let bturn = &db.turns_for_window(&wb).unwrap()[0];
    assert!(bturn.source_id.is_none());
    assert_eq!((bturn.start_ms, bturn.end_ms), (0, 1000));
    assert_eq!(db.list_sources(&wb).unwrap().len(), 1);
    let fallback = db.turns_for_window(LIVE).unwrap();
    assert!(fallback.iter().all(|t| t.source_id.as_deref() == Some(MIC)));
    assert_eq!(
        fallback
            .iter()
            .map(|t| (t.start_ms, t.end_ms))
            .collect::<Vec<_>>(),
        [(250, 500), (1500, 2000), (3000, 3250)]
    );
    assert_eq!(db.search("Boundary", 10).unwrap().len(), 5);
    assert_eq!(
        count(
            &db.conn,
            "SELECT count(*) FROM catchup_turns c JOIN catchup_journals j ON j.id=c.artifact
        WHERE c.kind='live' AND c.ordinal=0 AND j.session='capture-clock' AND j.interval='live-1'"
        ),
        5
    );
    assert_eq!(
        db.get_window(LIVE).unwrap().unwrap().ended_at,
        Some(j.ended_at)
    );
}

#[test]
fn preexisting_live_index_reuses_exact_id_and_late_recording_moves_unreviewed_words_only() {
    for reviewed in [false, true] {
        let db = Store::open_in_memory().unwrap();
        let key = "Transcript-live-1";
        let j = live(
            FIRST,
            FIRST + 48_000,
            &[(0, FIRST + 13, FIRST + 32_001, "Early words")],
        );
        existing_live(&db, &j, key);
        let prior = db.latest_transcript(LIVE).unwrap().unwrap();
        let first = &prior.turns[0];
        if reviewed {
            db.create_note(
                "Saved passage",
                "Keep this",
                &[NewNoteSource {
                    window_id: LIVE,
                    turn_id: &first.id,
                    start_ms: first.start_ms,
                    end_ms: first.end_ms,
                }],
            )
            .unwrap();
        }
        assert!(!db.catchup_live(key, "same file", &j, &[]).unwrap());
        assert_eq!(db.latest_transcript(LIVE).unwrap().unwrap(), prior);
        let r = recording("new-audio", FIRST, 48_000);
        let target = add(&db, &r);
        // Matching changed, but the journal file's stamp did not.
        assert!(
            !db.catchup_live(key, "same file", &j, &[("new-audio", &r)])
                .unwrap()
        );
        assert!(
            !db.catchup_live(key, "same file", &j, &[("new-audio", &r)])
                .unwrap()
        );
        assert_eq!(words(&db, &target), [("Early words".into(), 0, 667)]);
        if reviewed {
            assert_eq!(db.cited_turn(LIVE, &first.id).unwrap(), *first);
            assert_eq!(db.turns_for_window(LIVE).unwrap()[0].id, first.id);
        } else {
            assert!(db.get_window(LIVE).unwrap().is_none());
            assert_eq!(db.search("Early", 10).unwrap().len(), 1);
        }
        let mut other = j.clone();
        other.digest = "12".repeat(32);
        assert!(
            db.catchup_live(key, "changed", &other, &[("new-audio", &r)])
                .is_err()
        );
        assert_eq!(words(&db, &target), [("Early words".into(), 0, 667)]);
    }
}

#[test]
fn archive_live_after_routed_catchup_returns_a_real_window_and_links_approved_examples_on_each_recording()
 {
    for residual in [false, true] {
        let db = Store::open_in_memory().unwrap();
        let a = recording("one", FIRST, 48_000);
        let b = recording("two", a.end, 48_000);
        let wa = add(&db, &a);
        let wb = if residual {
            LIVE.to_owned()
        } else {
            add(&db, &b)
        };
        let j = live(
            FIRST,
            b.end,
            &[
                (0, a.first, a.end, "First words"),
                (0, b.first, b.end, "Second words"),
            ],
        );
        let key = "Transcript-live-1";
        let mut routes = vec![("one", &a)];
        if !residual {
            routes.push(("two", &b));
        }
        db.catchup_live(key, "index", &j, &routes).unwrap();
        let result = existing_live(&db, &j, key);
        assert!(result.already_archived);
        if residual {
            assert_eq!(result.window, LIVE);
        } else {
            assert!(result.window == wa || result.window == wb);
            assert!(db.get_window(LIVE).unwrap().is_none());
            assert_eq!(count(&db.conn, "SELECT count(*) FROM transcripts"), 2);
        }
        let mut embedding = [0.0; 192];
        embedding[0] = 1.0;
        for (n, r) in [&a, &b].into_iter().enumerate() {
            db.remember_voice(voices::NewEvidence {
                session: &j.session,
                interval: &j.interval,
                source: 0,
                label: "Microphone",
                first: r.first,
                end: r.end,
                pcm: &vec![15 + n as i16; 16_000],
                embedding: &embedding,
                quality: 0.95,
            })
            .unwrap();
        }
        assert!(
            db.link_live_voices(&j.session, "other", &result.window, j.first)
                .is_err()
        );
        assert!(
            db.link_live_voices(&j.session, &j.interval, &result.window, j.first + 1)
                .is_err()
        );
        for _ in 0..2 {
            db.link_live_voices(&j.session, &j.interval, &result.window, j.first)
                .unwrap();
            let mut got = db.voice_examples(None).unwrap();
            got.sort_by_key(|e| e.first);
            assert_eq!(got.len(), 2);
            for (example, window) in got.iter().zip([&wa, &wb]) {
                assert_eq!(example.window_id.as_ref(), Some(window));
                assert_eq!(
                    example.turn_id.as_ref(),
                    Some(&db.turns_for_window(window).unwrap()[0].id)
                );
            }
        }
    }
}

#[test]
fn removed_batch_outputs_cannot_authorize_replaying_a_replacement_at_the_original_path() {
    let db = Store::open_in_memory().unwrap();
    let mut r = recording("replaced", FIRST, 48_000);
    add(&db, &r);
    let p = &r.tracks[0].parts[0].file.path;
    db.catchup_batch(
        "batch",
        "receipt",
        &p.with_extension("json"),
        AT,
        Some(("replaced", &r, p)),
        &[(0, 1000, "Original voice".into())],
    )
    .unwrap();
    assert_eq!(
        db.catchup_voice_work().unwrap()[0].turns[0].ordinal,
        Some(0)
    );
    r.tracks[0].parts[0].sha256 = "ea".repeat(32);
    add(&db, &r); // no batch output is available to reconcile the old words
    assert_eq!(db.catchup_voice_work().unwrap()[0].turns[0].ordinal, None);
}

#[test]
fn batch_projects_part_clock_across_pause_and_preserves_other_files_and_manual_revisions() {
    let db = Store::open_in_memory().unwrap();
    let mut r = recording("paused", FIRST, 144_000);
    r.tracks[0].parts[0].frames = 48_000;
    r.tracks[0]
        .parts
        .push(part(r.folder.join("later.wav"), 1, 48_000, 48_000));
    r.spans = vec![
        Span {
            first: FIRST,
            end: FIRST + 48_000,
            saved: 0,
        },
        Span {
            first: FIRST + 96_000,
            end: FIRST + 144_000,
            saved: 48_000,
        },
    ];
    let id = add(&db, &r);
    let (p, q) = (
        &r.tracks[0].parts[0].file.path,
        &r.tracks[0].parts[1].file.path,
    );
    let s = &db.list_sources(&id).unwrap()[0];
    let prior = db
        .insert_transcript(
            &id,
            "manual",
            None,
            "ready",
            &[NewTurn {
                source_id: Some(&s.id),
                start_ms: 50,
                end_ms: 55,
                text: "Original passage",
                person_id: None,
                confidence: Some(0.8),
            }],
        )
        .unwrap();
    let later = vec![(100, 200, "Later passage".into())];
    let earlier = vec![(900, 1000, "Earlier passage".into())];
    let output = Path::new(r"C:\capture-fixture\later.json");
    interrupt(&db, "batch");
    assert!(
        db.catchup_batch(
            "later",
            "index",
            output,
            AT,
            Some(("paused", &r, q)),
            &later
        )
        .is_err()
    );
    assert_eq!(db.latest_transcript(&id).unwrap().unwrap(), prior);
    assert!(db.search("Later", 10).unwrap().is_empty());
    assert_eq!(db.search("Original", 10).unwrap().len(), 1);
    resume(&db);
    assert!(
        db.catchup_batch(
            "later",
            "index",
            output,
            AT,
            Some(("paused", &r, q)),
            &later
        )
        .unwrap()
    );
    assert!(
        db.catchup_batch(
            "earlier",
            "index",
            &p.with_extension("json"),
            AT,
            Some(("paused", &r, p)),
            &earlier
        )
        .unwrap()
    );
    assert!(
        !db.catchup_batch(
            "duplicate",
            "copied",
            output,
            AT,
            Some(("paused", &r, q)),
            &later
        )
        .unwrap()
    );
    assert_eq!(
        words(&db, &id),
        [
            ("Original passage".into(), 50, 55),
            ("Earlier passage".into(), 900, 1000),
            ("Later passage".into(), 2100, 2200)
        ]
    );
    assert_eq!(db.search("passage", 10).unwrap().len(), 3);
    assert!(
        db.turns_for_window(&id)
            .unwrap()
            .iter()
            .all(|t| t.source_id.as_deref() == Some(s.id.as_str()))
    );
    assert_eq!(
        db.cited_turn(&id, &prior.turns[0].id).unwrap().confidence,
        Some(0.8)
    );
    let corrected = vec![(110, 205, "Revised later passage".into())];
    assert!(
        !db.catchup_batch(
            "later",
            "new",
            output,
            AT,
            Some(("paused", &r, q)),
            &corrected
        )
        .unwrap()
    );
    // The explicit duplicate file still references the first passage. Updating both must remove only their old text.
    db.catchup_batch(
        "duplicate",
        "new copy",
        output,
        AT,
        Some(("paused", &r, q)),
        &corrected,
    )
    .unwrap();
    assert_eq!(db.search("later", 10).unwrap().len(), 1);
    assert_eq!(
        words(&db, &id),
        [
            ("Original passage".into(), 50, 55),
            ("Earlier passage".into(), 900, 1000),
            ("Revised later passage".into(), 2110, 2205)
        ]
    );
}

#[test]
fn unattached_batch_is_dated_and_then_rehomed_without_leaving_a_second_recording() {
    for user_title in [None, Some("voice-output"), Some("VOICE-OUTPUT")] {
        let db = Store::open_in_memory().unwrap();
        let cues = vec![(125, 200, "Saved words".into())];
        let path = Path::new(r"C:\capture-fixture\voice-output.json");
        assert!(
            db.catchup_batch("voice-output", "file", path, AT, None, &cues)
                .unwrap()
        );
        let old = db.list_windows(10).unwrap().remove(0);
        assert_eq!((old.started_at, old.ended_at), (AT, Some(AT)));
        assert!(db.list_segments(&old.id).unwrap().is_empty());
        db.refresh_topics(10).unwrap();
        assert_ne!(db.get_window(&old.id).unwrap().unwrap().title, old.title);
        if let Some(name) = user_title {
            db.rename_recording(&old.id, name).unwrap();
        }
        let r = recording("audio", FIRST, 48_000);
        let id = add(&db, &r);
        assert!(
            !db.catchup_batch(
                "voice-output",
                "file",
                path,
                AT,
                Some(("audio", &r, &r.tracks[0].parts[0].file.path)),
                &cues
            )
            .unwrap()
        );
        assert_eq!(words(&db, &id), [("Saved words".into(), 125, 200)]);
        assert_eq!(
            db.get_window(&old.id).unwrap().map(|w| w.title),
            user_title.map(str::to_owned)
        );
        assert_eq!(db.search("Saved", 10).unwrap().len(), 1);
    }
}

#[test]
fn sealed_journal_replaces_its_plain_fallback_without_reimporting_it_when_only_text_remains() {
    let db = Store::open_in_memory().unwrap();
    let key = r"c:\capture-fixture\transcript-live-1";
    let path = Path::new(r"C:\capture-fixture\Transcript-live-1.txt");
    db.catchup_batch(key, "text", path, AT, None, &[(0, 0, "Saved words".into())])
        .unwrap();
    let j = live(
        FIRST,
        FIRST + 48_000,
        &[(0, FIRST + 480, FIRST + 9600, "Saved words")],
    );
    assert!(!db.catchup_live(key, "sealed", &j, &[]).unwrap());
    assert_eq!(db.list_windows(10).unwrap().len(), 1);
    assert_eq!(words(&db, LIVE), [("Saved words".into(), 10, 200)]);
    assert!(
        !db.catchup_batch(
            key,
            "only text now",
            path,
            AT,
            None,
            &[(0, 0, "Saved words".into())]
        )
        .unwrap()
    );
    assert_eq!(db.search("Saved", 10).unwrap().len(), 1);
    assert_eq!(
        db.catchup_ledger().unwrap()[&("batch".into(), key.to_owned())].1,
        "superseded"
    );
}
