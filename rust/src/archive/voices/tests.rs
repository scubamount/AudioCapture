use super::*;
use crate::archive::{
    CoverageState, LiveIndexSource, LiveWriteGuard, NewTurn, PersonState, SourceKind,
    valid_library_id,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn axis(n: usize) -> [f32; DIM] {
    let mut v = [0.0; DIM];
    v[n] = 1.0;
    v
}
fn waveform(seed: u16) -> Vec<i16> {
    // Deterministic generated samples; never read a device, file, or user's voice.
    (0..16_000u32)
        .map(|n| ((n * (u32::from(seed) + 1) + u32::from(seed)) % 997) as i16 - 498)
        .collect()
}
fn offer(
    db: &Store,
    session: &str,
    interval: &str,
    source: u16,
    label: &str,
    first: u64,
    vector: &[f32],
    seed: u16,
) {
    db.remember_voice(NewEvidence {
        session,
        interval,
        source,
        label,
        first,
        end: first + 48_000,
        pcm: &waveform(seed),
        embedding: vector,
        quality: 0.95,
    })
    .unwrap();
}
fn at(db: &Store, session: &str, source: u16, first: u64) -> String {
    db.conn.query_row("SELECT id FROM people_voice_evidence WHERE session=?1 AND source=?2 AND first_frame=?3",params![session,source,first],|r|r.get(0)).unwrap()
}
fn profile(db: &Store, id: &str) -> i64 {
    db.conn
        .query_row(
            "SELECT samples FROM people_voice_profiles WHERE person_id=?1 AND model_id=?2",
            params![id, MODEL_ID],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .unwrap_or(0)
}
fn seed(db: &Store, session: &str, vector: &[f32], start: u16) -> String {
    for i in 0..3u16 {
        offer(
            db,
            session,
            "training",
            0,
            "Application",
            u64::from(i) * 48_000,
            vector,
            start + i,
        );
    }
    decision(&db.conn, &at(db, session, 0, 0))
        .unwrap()
        .0
        .unwrap()
}
fn archive_turns(
    db: &Store,
    session: &str,
    interval: &str,
    window: &str,
    origin: u64,
    cutoff: u64,
    labels: &[&str],
    bounds: &[(usize, u64, u64, &str)],
) {
    let ids: Vec<_> = (0..labels.len())
        .map(|n| format!("{window}-src-{n}"))
        .collect();
    let sources: Vec<_> = ids
        .iter()
        .zip(labels)
        .map(|(id, &label)| LiveIndexSource {
            id,
            label,
            kind: SourceKind::Unknown,
            coverage: CoverageState::Complete,
            gap_ms: 0,
        })
        .collect();
    let turns: Vec<_> = bounds
        .iter()
        .map(|&(n, a, b, text)| NewTurn {
            source_id: Some(ids[n].as_str()),
            start_ms: ((a - origin) / 48) as i64,
            end_ms: (b - origin).div_ceil(48) as i64,
            text,
            confidence: None,
            person_id: None,
        })
        .collect();
    let frames: Vec<_> = bounds.iter().map(|&(_, a, b, _)| (a, b)).collect();
    db.import_live_index_with_provenance(
        &LiveIndexWindow {
            id: window,
            digest: "sealed-fixture",
            title: "Fixture",
            started_at: 0,
            ended_at: 1,
            complete: true,
            sources: &sources,
            turns: &turns,
        },
        &LiveIndexProvenance {
            session,
            interval,
            origin,
            cutoff,
            turn_frames: &frames,
        },
    )
    .unwrap();
}
fn label(db: &Store, window: &str, text: &str) -> Option<String> {
    db.turns_for_window(window)
        .unwrap()
        .into_iter()
        .find(|t| t.text == text)
        .unwrap()
        .person_id
}

#[test]
fn bootstrap_counts_real_independent_examples_across_sessions_and_keeps_learning() {
    let db = Store::open_in_memory().unwrap();
    let v = axis(0);
    offer(&db, "s1", "i", 0, "Discord", 50, &v, 1);
    let id = at(&db, "s1", 0, 50);
    let person = decision(&db.conn, &id).unwrap().0.unwrap();
    assert_ne!(
        db.get_person(&person).unwrap().unwrap().display_name,
        "Discord"
    );
    offer(&db, "s1", "i", 0, "Discord", 50, &v, 1); // exact import retry
    offer(&db, "s1", "i", 0, "Discord", 100, &v, 2); // overlapping analysis view
    offer(&db, "s1", "i", 1, "System audio", 100, &v, 3); // duplicated capture clock on a second track
    offer(&db, "s2", "j", 0, "Microphone", 0, &v, 1); // byte-identical replay, not an independent observation
    assert_eq!(profile(&db, &person), 1);
    assert!(
        db.voice_examples(Some(&person))
            .unwrap()
            .iter()
            .all(|e| e.state == "candidate")
    );
    for (s, i, seed) in [("s3", "k", 5), ("s4", "l", 6), ("s5", "m", 7)] {
        offer(&db, s, i, 0, "New endpoint", 500, &v, seed);
    }
    assert_eq!(profile(&db, &person), 4);
    assert_eq!(db.list_people().unwrap().len(), 1);
    assert!(
        db.voice_examples(Some(&person))
            .unwrap()
            .iter()
            .all(|e| e.state == "matched")
    );
    let (raw, print) = db.voice_audio(&id).unwrap();
    assert_eq!(raw, waveform(1));
    assert_eq!(print.as_slice(), v.as_slice());
}

#[test]
fn near_ties_weak_and_low_quality_observations_do_not_pollute_references() {
    let db = Store::open_in_memory().unwrap();
    let a = seed(&db, "a", &axis(0), 10);
    let b = seed(&db, "b", &axis(1), 20);
    let mut near = [0.0; DIM];
    near[0] = std::f32::consts::FRAC_1_SQRT_2;
    near[1] = near[0];
    let mut weak = [0.0; DIM];
    weak[0] = 0.4;
    weak[2] = (1.0_f32 - weak[0] * weak[0]).sqrt();
    for (s, v) in [("tie", near), ("weak", weak)] {
        offer(&db, s, "same", 0, "Application", 0, &v, 30);
    }
    db.remember_voice(NewEvidence {
        session: "low",
        interval: "same",
        source: 0,
        label: "Application",
        first: 0,
        end: 48_000,
        pcm: &waveform(31),
        embedding: &axis(0),
        quality: 0.10,
    })
    .unwrap();
    for s in ["tie", "weak", "low"] {
        assert_eq!(
            decision(&db.conn, &at(&db, s, 0, 0)).unwrap(),
            (None, "pending".into())
        );
    }
    assert_eq!(
        (
            profile(&db, &a),
            profile(&db, &b),
            db.list_people().unwrap().len()
        ),
        (3, 3, 2)
    );
    offer(
        &db,
        "later",
        "i",
        0,
        "Different source name",
        12,
        &axis(0),
        32,
    );
    assert_eq!(
        decision(&db.conn, &at(&db, "later", 0, 12))
            .unwrap()
            .0
            .as_deref(),
        Some(a.as_str())
    );
}

#[test]
fn exact_import_coordinates_never_turn_a_shared_channel_or_mixed_passage_into_a_person() {
    let db = Store::open_in_memory().unwrap();
    let (va, vb) = (axis(0), axis(1));
    let (a, b) = (seed(&db, "seed-a", &va, 10), seed(&db, "seed-b", &vb, 20));
    let origin = 42_077;
    let rows = [
        (0, origin, origin + 48_000, "same time / app"),
        (1, origin, origin + 48_000, "same time / microphone"),
        (0, origin + 48_001, origin + 144_001, "two speakers"),
        (
            0,
            origin + 144_002,
            origin + 288_002,
            "only a short excerpt",
        ),
        (1, origin + 48_000, origin + 96_000, "incorrect label"),
        (1, origin + 96_000, origin + 144_000, "no observation"),
    ];
    let labels = ["Application", "Microphone"];
    archive_turns(
        &db,
        "live",
        "interval",
        "window",
        origin,
        origin + 300_000,
        &labels,
        &rows,
    );
    assert!(
        db.voice_examples(None)
            .unwrap()
            .iter()
            .all(|e| e.window_id.is_none())
    );
    offer(&db, "live", "interval", 0, labels[0], origin, &va, 40);
    offer(&db, "live", "interval", 1, labels[1], origin, &vb, 41);
    offer(
        &db,
        "live",
        "interval",
        0,
        labels[0],
        origin + 48_001,
        &va,
        42,
    );
    offer(
        &db,
        "live",
        "interval",
        0,
        labels[0],
        origin + 96_001,
        &vb,
        43,
    );
    offer(
        &db,
        "live",
        "interval",
        0,
        labels[0],
        origin + 155_000,
        &va,
        44,
    );
    offer(
        &db,
        "live",
        "interval",
        1,
        labels[0],
        origin + 48_000,
        &va,
        45,
    );
    offer(
        &db,
        "other capture",
        "interval",
        1,
        labels[1],
        origin + 96_000,
        &vb,
        46,
    );
    assert!(
        db.link_live_voices("live", "wrong", "window", origin)
            .is_err()
    );
    assert!(
        db.link_live_voices("live", "interval", "window", origin + 1)
            .is_err()
    );
    assert!(
        db.turns_for_window("window")
            .unwrap()
            .iter()
            .all(|t| t.person_id.is_none())
    );
    db.link_live_voices("live", "interval", "window", origin)
        .unwrap();
    assert_eq!(label(&db, "window", rows[0].3).as_deref(), Some(a.as_str()));
    assert_eq!(label(&db, "window", rows[1].3).as_deref(), Some(b.as_str()));
    for row in &rows[2..] {
        assert_eq!(label(&db, "window", row.3), None);
    }
    let mismatched = at(&db, "live", 1, origin + 48_000);
    let refusal = db.voice_history(&mismatched).unwrap();
    assert!(
        refusal
            .iter()
            .any(|event| event.contains("Source ordinal and label did not match"))
    );
    db.link_live_voices("live", "interval", "window", origin)
        .unwrap();
    assert_eq!(db.voice_history(&mismatched).unwrap(), refusal);
    let ex = at(&db, "live", 0, origin);
    db.correct_voice(&ex, None).unwrap();
    archive_turns(
        &db,
        "live",
        "interval",
        "window",
        origin,
        origin + 300_000,
        &labels,
        &rows,
    );
    db.link_live_voices("live", "interval", "window", origin)
        .unwrap();
    assert_eq!(label(&db, "window", rows[0].3), None);
    let context = db
        .voice_examples(None)
        .unwrap()
        .into_iter()
        .find(|e| e.id == ex)
        .unwrap();
    assert_eq!(
        db.cited_turn(
            context.window_id.as_deref().unwrap(),
            context.turn_id.as_deref().unwrap()
        )
        .unwrap()
        .text,
        rows[0].3
    );
    assert_eq!(label(&db, "window", rows[1].3).as_deref(), Some(b.as_str()));
    assert_eq!(db.turns_for_window("window").unwrap().len(), rows.len());
    db.correct_voice(&ex, Some(&b)).unwrap();
    assert_eq!(label(&db, "window", rows[0].3).as_deref(), Some(b.as_str()));
    assert!(
        db.voice_history(&ex)
            .unwrap()
            .iter()
            .any(|s| s.contains("unassigned"))
    );
    assert!(
        db.correct_voice(&ex, Some("not-an-existing-person"))
            .is_err()
    );
}

#[test]
fn forgetting_erases_payload_and_cached_contribution_without_erasing_text_or_resurrecting_on_replay()
 {
    let db = Store::open_in_memory().unwrap();
    let v = axis(0);
    let person = seed(&db, "seed", &v, 1);
    let rows = [(0, 101, 48_101, "kept transcript")];
    let labels = ["Application"];
    archive_turns(
        &db, "live", "interval", "window", 101, 48_101, &labels, &rows,
    );
    offer(&db, "live", "interval", 0, labels[0], 101, &v, 6);
    let ex = at(&db, "live", 0, 101);
    db.link_live_voices("live", "interval", "window", 101)
        .unwrap();
    assert_eq!(
        label(&db, "window", rows[0].3).as_deref(),
        Some(person.as_str())
    );
    assert_eq!(db.voice_usage(Some(&person)).unwrap(), (4, 128_000));
    db.forget_voice(&ex).unwrap();
    db.forget_voice(&ex).unwrap();
    offer(&db, "live", "interval", 0, labels[0], 101, &v, 6);
    archive_turns(
        &db, "live", "interval", "window", 101, 48_101, &labels, &rows,
    );
    db.link_live_voices("live", "interval", "window", 101)
        .unwrap();
    assert_eq!(label(&db, "window", rows[0].3), None);
    assert_eq!(db.search("kept transcript", 10).unwrap().len(), 1);
    assert!(db.voice_audio(&ex).is_err());
    assert!(db.correct_voice(&ex, Some(&person)).is_err());
    assert!(!db.voice_examples(None).unwrap().iter().any(|e| e.id == ex));
    assert_eq!(
        db.voice_history(&ex)
            .unwrap()
            .iter()
            .filter(|line| line.contains(" | forgotten |"))
            .count(),
        1
    );
    assert!(db.conn.query_row("SELECT pcm IS NULL AND embedding IS NULL AND pcm_digest IS NULL AND quality IS NULL AND person_id IS NULL FROM people_voice_evidence WHERE id=?1",[&ex],|r|r.get::<_,bool>(0)).unwrap());
    assert_eq!(profile(&db, &person), 3);
    assert_eq!(db.voice_usage(None).unwrap(), (3, 96_000));
}

#[test]
fn merge_undo_restores_original_ownership_but_not_over_later_corrections_or_forgetting() {
    let db = Store::open_in_memory().unwrap();
    let a = seed(&db, "A", &axis(0), 10);
    let b = seed(&db, "B", &axis(1), 20);
    db.rename_person(&a, "Original name").unwrap();
    db.rename_person(&a, "Corrected name").unwrap();
    let c = db
        .create_person("Operator selected", PersonState::Confirmed)
        .unwrap();
    let labels = ["Application"];
    let rows = [
        (0, 0, 48_000, "restored"),
        (0, 48_000, 96_000, "new decision"),
        (0, 96_000, 144_000, "forgotten"),
    ];
    archive_turns(&db, "live", "i", "w", 0, 144_000, &labels, &rows);
    for n in 0..3 {
        offer(
            &db,
            "live",
            "i",
            0,
            labels[0],
            n * 48_000,
            &axis(0),
            31 + n as u16,
        );
    }
    db.link_live_voices("live", "i", "w", 0).unwrap();
    let record = db.merge_people(&a, &b).unwrap();
    assert!(
        rows.iter()
            .all(|r| label(&db, "w", r.3).as_deref() == Some(b.as_str()))
    );
    let keep = at(&db, "live", 0, 0);
    let changed = at(&db, "live", 0, 48_000);
    let erased = at(&db, "live", 0, 96_000);
    db.correct_voice(&changed, Some(&c.id)).unwrap();
    db.forget_voice(&erased).unwrap();
    // Only the database record ID is authoritative; a stale caller's supplied
    // strings cannot fabricate a new old person.
    let stale = MergeRecord {
        from_id: "made-up".into(),
        from_name: "wrong".into(),
        ..record.clone()
    };
    db.unmerge_people(&stale).unwrap();
    assert!(db.get_person("made-up").unwrap().is_none());
    assert_eq!(
        db.get_person(&a).unwrap().unwrap().display_name,
        "Corrected name"
    );
    assert_eq!(
        decision(&db.conn, &keep).unwrap().0.as_deref(),
        Some(a.as_str())
    );
    assert_eq!(label(&db, "w", "restored").as_deref(), Some(a.as_str()));
    assert_eq!(
        label(&db, "w", "new decision").as_deref(),
        Some(c.id.as_str())
    );
    assert_eq!(label(&db, "w", "forgotten"), None);
    assert!(db.voice_audio(&erased).is_err());
    assert_eq!(profile(&db, &b), 3);
    assert_eq!(profile(&db, &a), 4);
    assert_eq!(profile(&db, &c.id), 1);
    assert!(
        db.person_history(&a)
            .unwrap()
            .iter()
            .any(|l| l.contains("Original name → Corrected name"))
    );
    assert!(
        db.voice_history(&keep)
            .unwrap()
            .iter()
            .any(|l| l.contains("unmerge"))
    );
    assert!(db.unmerge_people(&record).is_err());
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "{}-{}.db",
            super::super::new_id("people-test"),
            std::process::id()
        )))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut p = self.0.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }
}
const REMOVE_V2: &str = "DROP TABLE archive_identity;DROP TABLE people_voice_history;DROP TABLE people_voice_assignments;DROP TABLE people_voice_passages;DROP TABLE people_voice_profiles;DROP TABLE people_voice_evidence;DROP TABLE people_live_turns;DROP TABLE people_live_sources;DROP TABLE people_live_intervals;UPDATE schema_version SET version=1;PRAGMA application_id=0;PRAGMA user_version=0;";

#[test]
fn original_unversioned_samples_revisions_suggestions_and_receipts_survive_additive_upgrade() {
    let fixture = Fixture::new();
    let db = Store::open(&fixture.0).unwrap();
    let old_person = db
        .create_person("Old name", PersonState::Confirmed)
        .unwrap();
    db.rename_person(&old_person.id, "Kept name").unwrap();
    let window = db.create_window("fixture", "Existing recording").unwrap();
    let transcript = db
        .insert_transcript(
            &window.id,
            "original",
            None,
            "complete",
            &[NewTurn {
                source_id: None,
                start_ms: 1,
                end_ms: 999,
                text: "Existing words",
                confidence: None,
                person_id: None,
            }],
        )
        .unwrap();
    let turn = &transcript.turns[0];
    db.add_voice_sample(&old_person.id, &window.id, &turn.id, &[1.0, 0.0], 0.9)
        .unwrap();
    let suggestion = db
        .suggest_match(&window.id, &turn.id, &old_person.id, 0.9)
        .unwrap();
    db.decide_suggestion(&suggestion.id, true).unwrap();
    db.conn.execute("INSERT INTO managed_media(window_id,segment_id,file_name,file_identity,bytes,sha256) VALUES(?1,'existing-segment','existing-file','existing-identity',17,'existing-hash')",[&window.id]).unwrap();
    db.conn.execute_batch(REMOVE_V2).unwrap();
    drop(db);
    assert!(
        Store::read_voice_audio(&fixture.0, "no-saved-example")
            .unwrap_err()
            .to_string()
            .contains("no retained People audio")
    );
    let db = Store::open_existing(&fixture.0).unwrap();
    assert_eq!(
        db.get_person(&old_person.id).unwrap().unwrap().display_name,
        "Kept name"
    );
    assert_eq!(
        db.cited_turn(&window.id, &turn.id)
            .unwrap()
            .person_id
            .as_deref(),
        Some(old_person.id.as_str())
    );
    assert_eq!(
        db.list_suggestions(Some("accepted")).unwrap()[0].id,
        suggestion.id
    );
    assert!(
        db.person_history(&old_person.id)
            .unwrap()
            .iter()
            .any(|l| l.contains("Old name → Kept name"))
    );
    assert_eq!(
        db.conn
            .query_row(
                "SELECT file_identity FROM managed_media WHERE window_id=?1",
                [&window.id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "existing-identity"
    );
    assert!(db.voice_examples(None).unwrap().is_empty());
    offer(&db, "opt-in", "i", 0, "Application", 0, &axis(0), 1);
    assert_ne!(
        decision(&db.conn, &at(&db, "opt-in", 0, 0))
            .unwrap()
            .0
            .as_deref(),
        Some(old_person.id.as_str())
    );
    assert_eq!(
        db.conn
            .query_row(
                "SELECT embedding FROM voice_samples WHERE person_id=?1",
                [&old_person.id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "[1.0,0.0]"
    );
}

#[test]
fn foreign_newer_and_failed_migrations_never_change_the_file_or_its_journal_mode() {
    for kind in ["foreign", "newer", "collision"] {
        let fixture = Fixture::new();
        if kind == "foreign" {
            Connection::open(&fixture.0)
                .unwrap()
                .execute_batch("CREATE TABLE unrelated(value);INSERT INTO unrelated VALUES('kept')")
                .unwrap();
        } else {
            let db = Store::open(&fixture.0).unwrap();
            let _: String = db
                .conn
                .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
                .unwrap();
            if kind == "newer" {
                db.conn
                    .execute_batch("UPDATE schema_version SET version=400")
                    .unwrap();
            } else {
                db.conn.execute_batch(REMOVE_V2).unwrap();
                db.conn
                    .execute_batch("CREATE TABLE people_voice_evidence(unrelated TEXT)")
                    .unwrap();
            }
        }
        let before = std::fs::read(&fixture.0).unwrap();
        assert!(Store::open(&fixture.0).is_err(), "{kind}");
        assert_eq!(std::fs::read(&fixture.0).unwrap(), before, "{kind}");
        let ro =
            Connection::open_with_flags(&fixture.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert_eq!(
            ro.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
    }
    let missing = Fixture::new();
    assert!(Store::open_existing(&missing.0).is_err());
    assert!(Store::read_voice_audio(&missing.0, "no-such-id").is_err());
    assert!(!missing.0.exists());
}

#[test]
fn archive_reopen_keeps_exact_audio_and_human_decisions_without_reenrolling() {
    let file = Fixture::new();
    let (id, person) = {
        let db = Store::open(&file.0).unwrap();
        let person = seed(&db, "explicit", &axis(0), 50);
        db.rename_person(&person, "Named later").unwrap();
        let id = at(&db, "explicit", 0, 0);
        db.correct_voice(&id, None).unwrap();
        (id, person)
    };
    let (audio, embedding) = Store::read_voice_audio(&file.0, &id).unwrap();
    assert_eq!(audio, waveform(50));
    assert_eq!(embedding, axis(0).to_vec());
    let db = Store::open_existing(&file.0).unwrap();
    offer(
        &db,
        "explicit",
        "training",
        0,
        "Application",
        0,
        &axis(0),
        50,
    );
    assert_eq!(
        decision(&db.conn, &id).unwrap(),
        (None, "unassigned".into())
    );
    assert_eq!(
        db.get_person(&person).unwrap().unwrap().display_name,
        "Named later"
    );
    assert_eq!(profile(&db, &person), 2);
    let whole = db.voice_examples(None).unwrap();
    let first = db.voice_examples_page(None, 0, 2).unwrap();
    let next = db.voice_examples_page(None, 2, 2).unwrap();
    assert_eq!(first.as_slice(), &whole[..2]);
    assert_eq!(next.as_slice(), &whole[2..]);
    db.forget_voice(&id).unwrap();
    drop(db);
    assert!(Store::read_voice_audio(&file.0, &id).is_err());
}

#[test]
fn later_independent_observations_revisit_only_already_authorized_passages() {
    let db = Store::open_in_memory().unwrap();
    let rows = [(0, 15, 48_015, "candidate passage")];
    archive_turns(
        &db,
        "early",
        "i",
        "early-window",
        15,
        48_015,
        &["Application"],
        &rows,
    );
    offer(&db, "early", "i", 0, "Application", 15, &axis(0), 61);
    db.link_live_voices("early", "i", "early-window", 15)
        .unwrap();
    assert_eq!(label(&db, "early-window", rows[0].3), None);
    let id = at(&db, "early", 0, 15);
    let person = decision(&db.conn, &id).unwrap().0.unwrap();
    for (name, seed) in [("second", 62), ("third", 63)] {
        offer(&db, name, "other", 0, "Different source", 0, &axis(0), seed);
    }
    assert_eq!(
        label(&db, "early-window", rows[0].3).as_deref(),
        Some(person.as_str())
    );
    assert!(
        db.voice_history(&id)
            .unwrap()
            .iter()
            .any(|l| l.contains("Exact-source passage"))
    );
    db.forget_voice(&at(&db, "third", 0, 0)).unwrap();
    assert_eq!(label(&db, "early-window", rows[0].3), None);
}

#[test]
fn durable_merge_undo_keeps_colliding_suggestions_and_honors_later_review() {
    let file = Fixture::new();
    let db = Store::open(&file.0).unwrap();
    let p = db
        .create_person("Older profile", PersonState::Confirmed)
        .unwrap();
    let q = db
        .create_person("Surviving profile", PersonState::Confirmed)
        .unwrap();
    let w = db.create_window("fixture", "Old evaluations").unwrap();
    let t = db
        .insert_transcript(
            &w.id,
            "old",
            None,
            "complete",
            &[
                NewTurn {
                    source_id: None,
                    start_ms: 0,
                    end_ms: 100,
                    text: "collision",
                    confidence: None,
                    person_id: None,
                },
                NewTurn {
                    source_id: None,
                    start_ms: 500,
                    end_ms: 1000,
                    text: "reviewed later",
                    confidence: None,
                    person_id: None,
                },
            ],
        )
        .unwrap();
    let first = &t.turns[0].id;
    let second = &t.turns[1].id;
    let older = db.suggest_match(&w.id, first, &p.id, 0.82).unwrap();
    let survivor = db.suggest_match(&w.id, first, &q.id, 0.71).unwrap();
    let late = db.suggest_match(&w.id, second, &p.id, 0.88).unwrap();
    db.decide_suggestion(&older.id, true).unwrap();
    db.decide_suggestion(&survivor.id, false).unwrap();
    let original = db.merge_people(&p.id, &q.id).unwrap();
    drop(db);
    let db = Store::open_existing(&file.0).unwrap();
    let selected = db.latest_merge(&q.id).unwrap().unwrap();
    assert_eq!(selected.id, original.id);
    db.decide_suggestion(&late.id, true).unwrap();
    db.unmerge_people(&selected).unwrap();
    assert_eq!(
        db.suggestion_for(&w.id, first, &p.id)
            .unwrap()
            .unwrap()
            .state,
        "accepted"
    );
    assert_eq!(
        db.suggestion_for(&w.id, first, &q.id)
            .unwrap()
            .unwrap()
            .state,
        "rejected"
    );
    assert_eq!(
        db.cited_turn(&w.id, first).unwrap().person_id.as_deref(),
        Some(p.id.as_str())
    );
    assert_eq!(
        db.cited_turn(&w.id, second).unwrap().person_id.as_deref(),
        Some(q.id.as_str())
    );
    assert_eq!(
        db.suggestion_for(&w.id, second, &q.id).unwrap().unwrap().id,
        late.id
    );
    assert!(db.latest_merge(&q.id).unwrap().is_none());
}

#[test]
fn missing_survivor_requires_undoing_the_later_merge_not_recreating_an_empty_profile() {
    let db = Store::open_in_memory().unwrap();
    let a = seed(&db, "first", &axis(0), 1);
    let b = db
        .create_person("Middle", PersonState::Confirmed)
        .unwrap()
        .id;
    let c = db.create_person("Last", PersonState::Confirmed).unwrap().id;
    let first = db.merge_people(&a, &b).unwrap();
    let second = db.merge_people(&b, &c).unwrap();
    assert!(
        db.unmerge_people(&first)
            .unwrap_err()
            .to_string()
            .contains("undo the later merge first")
    );
    assert!(db.get_person(&a).unwrap().is_none());
    assert_eq!(profile(&db, &c), 3);
    db.unmerge_people(&second).unwrap();
    assert_eq!(db.latest_merge(&b).unwrap().unwrap().id, first.id);
    db.unmerge_people(&first).unwrap();
    assert_eq!(profile(&db, &a), 3);
}

#[test]
fn corrupt_audio_and_retired_model_prints_cannot_be_played_or_retained_as_current_references() {
    let db = Store::open_in_memory().unwrap();
    offer(&db, "single", "i", 0, "Application", 0, &axis(0), 10);
    let id = at(&db, "single", 0, 0);
    db.conn
        .execute(
            "UPDATE people_voice_evidence SET pcm=zeroblob(length(pcm)) WHERE id=?1",
            [&id],
        )
        .unwrap();
    assert!(
        db.voice_audio(&id)
            .unwrap_err()
            .to_string()
            .contains("integrity")
    );
    let original: Vec<u8> = waveform(10)
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    db.conn
        .execute(
            "UPDATE people_voice_evidence SET model_id='retired-fixture-model',pcm=?2 WHERE id=?1",
            params![id, original],
        )
        .unwrap();
    db.conn
        .execute(
            "UPDATE people_voice_profiles SET model_id='retired-fixture-model'",
            [],
        )
        .unwrap();
    assert!(db.voice_audio(&id).is_err());
    offer(&db, "new-model", "i", 0, "Application", 0, &axis(0), 12);
    let new_id = at(&db, "new-model", 0, 0);
    assert_ne!(
        decision(&db.conn, &id).unwrap().0,
        decision(&db.conn, &new_id).unwrap().0
    );
    db.forget_voice(&id).unwrap();
    assert_eq!(
        db.conn
            .query_row(
                "SELECT count(*) FROM people_voice_profiles WHERE model_id='retired-fixture-model'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[test]
fn overlapping_committed_turns_on_one_source_are_not_two_corroborated_speakers() {
    let db = Store::open_in_memory().unwrap();
    seed(&db, "previous", &axis(0), 5);
    let rows = [
        (0, 101, 48_101, "first passage"),
        (0, 102, 48_102, "overlapping alternative"),
    ];
    archive_turns(&db, "live", "i", "w", 101, 48_102, &["Application"], &rows);
    offer(&db, "live", "i", 0, "Application", 101, &axis(0), 17);
    db.link_live_voices("live", "i", "w", 101).unwrap();
    assert_eq!(label(&db, "w", "first passage"), None);
    assert_eq!(label(&db, "w", "overlapping alternative"), None);
    let id = at(&db, "live", 0, 101);
    assert!(
        db.voice_examples(None)
            .unwrap()
            .into_iter()
            .find(|e| e.id == id)
            .unwrap()
            .turn_id
            .is_none()
    );
}

fn storage_bytes(path: &Path) -> Vec<Option<Vec<u8>>> {
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut p = path.as_os_str().to_owned();
            p.push(suffix);
            match std::fs::read(p) {
                Ok(data) => Some(data),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("{e}"),
            }
        })
        .collect()
}

#[test]
fn approval_is_bound_to_the_database_not_its_path_and_cannot_migrate_a_replacement() {
    let (approved, other, legacy) = (Fixture::new(), Fixture::new(), Fixture::new());
    let original = Store::open(&approved.0).unwrap();
    let id = original.library_id().unwrap();
    assert!(valid_library_id(&id));
    let replacement = Store::open(&other.0).unwrap();
    let other_id = replacement.library_id().unwrap();
    assert_ne!(id, other_id);
    let original_window = replacement
        .create_window("fixture", "Do not modify")
        .unwrap();
    drop(replacement);
    let before = storage_bytes(&other.0);
    assert!(Store::open_existing_bound(&other.0, &id).is_err());
    assert_eq!(storage_bytes(&other.0), before);
    let replacement = Store::open_existing_bound(&other.0, &other_id).unwrap();
    assert_eq!(
        replacement
            .get_window(&original_window.id)
            .unwrap()
            .unwrap()
            .title,
        "Do not modify"
    );
    assert!(replacement.list_people().unwrap().is_empty());
    assert_eq!(replacement.voice_usage(None).unwrap(), (0, 0));
    drop(original);
    assert_eq!(
        Store::open_existing_bound(&approved.0, &id)
            .unwrap()
            .library_id()
            .unwrap(),
        id
    );

    let known = Store::open(&legacy.0).unwrap();
    known.conn.execute_batch(REMOVE_V2).unwrap();
    drop(known);
    let untouched = storage_bytes(&legacy.0);
    assert!(Store::open_existing_bound(&legacy.0, &id).is_err());
    assert_eq!(storage_bytes(&legacy.0), untouched);
    let upgraded = Store::open_existing(&legacy.0).unwrap();
    let generated = upgraded.library_id().unwrap();
    assert!(valid_library_id(&generated));
    assert_ne!(generated, id);
    drop(upgraded);
    assert_eq!(
        Store::open_existing_bound(&legacy.0, &generated)
            .unwrap()
            .library_id()
            .unwrap(),
        generated
    );
    let missing = Fixture::new();
    assert!(Store::open_existing_bound(&missing.0, &id).is_err());
    assert!(!missing.0.exists());
}

#[test]
fn cancel_during_each_live_write_rolls_back_text_links_profiles_and_audio() {
    use rusqlite::functions::FunctionFlags;
    for phase in ["example", "import", "link"] {
        let mut db = Store::open_in_memory().unwrap();
        let source = [LiveIndexSource {
            id: "s",
            label: "Application",
            kind: SourceKind::Unknown,
            coverage: CoverageState::Complete,
            gap_ms: 0,
        }];
        let turns = [NewTurn {
            source_id: Some("s"),
            start_ms: 0,
            end_ms: 1000,
            text: "kept only on valid commit",
            confidence: None,
            person_id: None,
        }];
        let w = LiveIndexWindow {
            id: "w",
            digest: "fixture",
            title: "window",
            started_at: 0,
            ended_at: 1000,
            complete: true,
            sources: &source,
            turns: &turns,
        };
        let provenance = LiveIndexProvenance {
            session: "approved",
            interval: "i",
            origin: 0,
            cutoff: 48_000,
            turn_frames: &[(0, 48_000)],
        };
        if phase == "link" {
            seed(&db, "seed", &axis(0), 40);
            db.import_live_index_with_provenance(&w, &provenance)
                .unwrap();
            offer(&db, "approved", "i", 0, "Application", 0, &axis(0), 50);
        }
        let guard = LiveWriteGuard::default();
        let cancel = guard.clone();
        db.conn
            .create_scalar_function(
                "cancel_for_fixture",
                0,
                FunctionFlags::SQLITE_UTF8,
                move |_| {
                    cancel.cancel();
                    Ok(1i64)
                },
            )
            .unwrap();
        let table = match phase {
            "example" => "people_voice_evidence",
            "import" => "windows",
            _ => "people_voice_passages",
        };
        db.conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER cancel_before_commit AFTER INSERT ON {table}
            BEGIN SELECT cancel_for_fixture(); END"
            ))
            .unwrap();
        db.set_live_write_guard(guard);
        let result = match phase {
            "example" => db.remember_voice(NewEvidence {
                session: "approved",
                interval: "i",
                source: 0,
                label: "Application",
                first: 0,
                end: 48_000,
                pcm: &waveform(1),
                embedding: &axis(0),
                quality: 0.95,
            }),
            "import" => db.import_live_index_with_provenance(&w, &provenance),
            _ => db.link_live_voices("approved", "i", "w", 0),
        };
        assert!(result.is_err(), "{phase}");
        if phase == "link" {
            assert_eq!(label(&db, "w", turns[0].text), None);
            assert!(
                db.voice_examples(None)
                    .unwrap()
                    .iter()
                    .all(|e| e.window_id.is_none())
            );
            assert_eq!(db.voice_usage(None).unwrap().0, 4);
        } else {
            assert_eq!(db.voice_usage(None).unwrap(), (0, 0));
            assert!(db.list_people().unwrap().is_empty());
            assert!(db.get_window("w").unwrap().is_none());
        }
    }
}

#[test]
fn stop_budget_preserves_link_time_when_a_queued_example_is_waiting_for_another_writer() {
    let file = Fixture::new();
    let owner = Store::open(&file.0).unwrap();
    let id = owner.library_id().unwrap();
    let mut worker = Store::open_existing_bound(&file.0, &id).unwrap();
    let guard = LiveWriteGuard::default();
    worker.set_live_write_guard(guard.clone());
    let held = write_tx(&owner.conn).unwrap();
    let (sent, outcome) = std::sync::mpsc::sync_channel(1);
    let (entering, started) = std::sync::mpsc::sync_channel(0);
    let join = std::thread::spawn(move || {
        let audio = waveform(9);
        let vector = axis(0);
        entering.send(()).unwrap();
        let rejected = worker
            .remember_voice(NewEvidence {
                session: "queued",
                interval: "i",
                source: 0,
                label: "Application",
                first: 0,
                end: 48_000,
                pcm: &audio,
                embedding: &vector,
                quality: 0.95,
            })
            .is_err();
        sent.send(rejected).unwrap();
    });
    started.recv_timeout(Duration::from_secs(2)).unwrap();
    let now = Instant::now();
    guard.set_deadlines(
        now + Duration::from_millis(80),
        now + Duration::from_secs(3),
        now + Duration::from_secs(4),
    );
    // Stop can tighten after a writer was dispatched; it may never renew
    // that writer's budget, and need not wait for the original five seconds.
    guard.set_deadlines(
        now + Duration::from_secs(8),
        now + Duration::from_secs(8),
        now + Duration::from_secs(8),
    );
    let while_locked = outcome.recv_timeout(Duration::from_secs(2));
    drop(held);
    join.join().unwrap();
    assert_eq!(while_locked, Ok(true));
    assert_eq!(owner.voice_usage(None).unwrap(), (0, 0));
    assert!(owner.list_people().unwrap().is_empty());

    // A separate, non-live client retains its normal admission and can still
    // save after the live guard has expired. Its evidence is independent.
    offer(
        &owner,
        "other approved session",
        "i",
        0,
        "Application",
        0,
        &axis(0),
        10,
    );
    assert_eq!(owner.voice_usage(None).unwrap().0, 1);
}

#[test]
fn already_committed_evidence_can_link_after_the_example_and_import_cutoffs() {
    let mut db = Store::open_in_memory().unwrap();
    let person = seed(&db, "history", &axis(0), 20);
    archive_turns(
        &db,
        "scope",
        "i",
        "w",
        0,
        48_000,
        &["Application"],
        &[(0, 0, 48_000, "passage")],
    );
    offer(&db, "scope", "i", 0, "Application", 0, &axis(0), 23);
    let guard = LiveWriteGuard::default();
    let now = Instant::now();
    guard.set_deadlines(now, now, now + Duration::from_secs(10));
    db.set_live_write_guard(guard);
    assert!(
        db.remember_voice(NewEvidence {
            session: "late",
            interval: "i",
            source: 0,
            label: "Application",
            first: 0,
            end: 48_000,
            pcm: &waveform(24),
            embedding: &axis(0),
            quality: 0.95
        })
        .is_err()
    );
    db.link_live_voices("scope", "i", "w", 0).unwrap();
    assert_eq!(label(&db, "w", "passage").as_deref(), Some(person.as_str()));
    assert_eq!(db.voice_usage(None).unwrap().0, 4);
}

#[test]
fn pane_playback_never_substitutes_another_librarys_clip_with_the_same_row_key() {
    let a = Fixture::new();
    let b = Fixture::new();
    let original = Store::open(&a.0).unwrap();
    let replacement = Store::open(&b.0).unwrap();
    let approved = original.library_id().unwrap();
    let other = replacement.library_id().unwrap();
    offer(&original, "A", "i", 0, "Application", 0, &axis(0), 31);
    offer(&replacement, "B", "i", 0, "Application", 0, &axis(1), 32);
    let id = at(&original, "A", 0, 0);
    let substitute = at(&replacement, "B", 0, 0);
    // The same lookup key can exist across databases (e.g. a restored row).
    // Make that collision explicit, so a row-ID-only implementation fails.
    replacement
        .conn
        .execute_batch("PRAGMA defer_foreign_keys=ON;BEGIN IMMEDIATE")
        .unwrap();
    replacement
        .conn
        .execute(
            "UPDATE people_voice_evidence SET id=?1 WHERE id=?2",
            params![id, substitute],
        )
        .unwrap();
    replacement
        .conn
        .execute(
            "UPDATE people_voice_history SET example_id=?1 WHERE example_id=?2",
            params![id, substitute],
        )
        .unwrap();
    replacement.conn.execute_batch("COMMIT").unwrap();
    drop(replacement);
    let before = storage_bytes(&b.0);
    assert!(Store::read_voice_audio_bound(&b.0, &id, Some(&approved)).is_err());
    assert_eq!(storage_bytes(&b.0), before);
    assert_eq!(
        Store::read_voice_audio_bound(&a.0, &id, Some(&approved))
            .unwrap()
            .0,
        waveform(31)
    );
    assert_eq!(
        Store::read_voice_audio_bound(&b.0, &id, Some(&other))
            .unwrap()
            .0,
        waveform(32)
    );
}
