use super::*;
use crate::archive::voices::NewEvidence;
use crate::catchup::{VoiceClip, VoiceWork};

fn clip(ordinal: u16, label: &str, first: u64, seed: u8) -> VoiceClip {
    let mut embedding = vec![0.0; 192];
    embedding[0] = 1.0;
    let pcm = (0..16_000u32)
        .map(|n| ((n * (1 + u32::from(seed)) + u32::from(seed)) % 997) as i16 - 498)
        .collect();
    VoiceClip {
        ordinal,
        label: label.into(),
        first,
        end: first + 48_000,
        quality: 0.95,
        embedding,
        pcm,
    }
}
fn external(db: &Store, session: &str, interval: &str, c: &VoiceClip) {
    db.remember_voice(NewEvidence {
        session,
        interval,
        source: c.ordinal,
        label: &c.label,
        first: c.first,
        end: c.end,
        pcm: &c.pcm,
        embedding: &c.embedding,
        quality: c.quality,
    })
    .unwrap();
}
fn batch(db: &Store, r: &Recording, key: &str, rows: Vec<(i64, i64, String)>) {
    let p = &r.tracks[0].parts[0].file.path;
    db.catchup_batch(
        key,
        "file",
        &p.with_extension("json"),
        r.ended_at,
        Some((&r.recording, r, p)),
        &rows,
    )
    .unwrap();
}
fn only(db: &Store) -> VoiceWork {
    let mut rows = db.catchup_voice_work().unwrap();
    assert_eq!(rows.len(), 1);
    rows.remove(0)
}

#[test]
fn voice_commit_counts_new_people_not_clips_and_rolls_back_evidence_profiles_and_links_together() {
    let db = Store::open_in_memory().unwrap();
    let r = recording("samples", FIRST, 192_000);
    let w = add(&db, &r);
    let j = live(
        FIRST,
        FIRST + 192_000,
        &[
            (0, FIRST, FIRST + 48_000, "First example"),
            (0, FIRST + 72_000, FIRST + 120_000, "Second example"),
            (0, FIRST + 144_000, FIRST + 192_000, "Third example"),
        ],
    );
    db.catchup_live("published", "journal", &j, &[("samples", &r)])
        .unwrap();
    let work = only(&db);
    assert_eq!(
        (&work.window, &work.session, &work.recording.folder),
        (&w, &r.session, &r.folder)
    );
    assert_ne!(work.interval, j.interval);
    assert_eq!(
        work.turns
            .iter()
            .map(|t| (t.ordinal, t.batch))
            .collect::<Vec<_>>(),
        [(Some(0), false); 3]
    );
    let clips = vec![
        clip(0, "Microphone", FIRST, 1),
        clip(0, "Microphone", FIRST + 72_000, 2),
        clip(0, "Microphone", FIRST + 144_000, 3),
    ];
    interrupt(&db, "people");
    assert!(db.catchup_finish_voices(&work, &clips, "done", "").is_err());
    assert_eq!(db.voice_usage(None).unwrap(), (0, 0));
    assert!(db.list_people().unwrap().is_empty());
    for table in [
        "people_voice_history",
        "people_voice_profiles",
        "people_voice_assignments",
        "people_voice_passages",
        "people_live_intervals",
    ] {
        assert_eq!(count(&db.conn, &format!("SELECT count(*) FROM {table}")), 0);
    }
    assert!(
        db.turns_for_window(&w)
            .unwrap()
            .iter()
            .all(|t| t.person_id.is_none())
    );
    resume(&db);
    assert_eq!(
        db.catchup_finish_voices(&work, &clips, "done", "").unwrap(),
        1
    );
    let people = db.list_people().unwrap();
    assert_eq!(people.len(), 1);
    let turns = db.turns_for_window(&w).unwrap();
    assert!(
        turns
            .iter()
            .all(|t| t.person_id.as_ref() == Some(&people[0].id))
    );
    let examples = db.voice_examples(None).unwrap();
    assert_eq!(examples.len(), 3);
    for example in &examples {
        assert_eq!(example.window_id.as_ref(), Some(&w));
        assert!(
            turns
                .iter()
                .any(|t| Some(&t.id) == example.turn_id.as_ref())
        );
        let (audio, vector) = db.voice_audio(&example.id).unwrap();
        let original = clips.iter().find(|p| p.first == example.first).unwrap();
        assert_eq!(audio, original.pcm);
        assert_eq!(vector, original.embedding);
    }
    assert!(db.catchup_voice_work().unwrap().is_empty());
    assert_eq!(
        db.catchup_finish_voices(&work, &clips, "done", "").unwrap(),
        0
    );
    assert!(
        db.link_live_voices(&work.session, &work.interval, &w, FIRST)
            .is_err(),
        "a replay grant is not an archive-live journal"
    );
    let receipt = &db.catchup_ledger().unwrap()[&("people".into(), "samples".into())];
    assert_eq!(
        (&receipt.0, receipt.1.as_str(), receipt.2.as_str()),
        (&work.stamp, "done", "")
    );

    let mut other = recording("more", FIRST, 48_000);
    other.session = "another-clock".into();
    let wo = add(&db, &other);
    batch(
        &db,
        &other,
        "later",
        vec![(0, 1000, "Another example".into())],
    );
    let next = only(&db);
    assert_eq!(next.window, wo);
    assert!(next.turns[0].batch);
    assert_eq!(
        db.catchup_finish_voices(&next, &[clip(0, "Microphone", FIRST, 4)], "done", "")
            .unwrap(),
        0
    );
    assert_eq!(db.voice_examples(None).unwrap().len(), 4);
    assert_eq!(
        db.turns_for_window(&wo).unwrap()[0].person_id.as_ref(),
        Some(&people[0].id)
    );

    batch(
        &db,
        &r,
        "editable",
        vec![(1050, 1100, "First version".into())],
    );
    let part = &r.tracks[0].parts[0].file.path;
    db.catchup_batch(
        "editable",
        "replacement",
        &part.with_extension("json"),
        AT,
        Some(("samples", &r, part)),
        &[(1050, 1100, "Replacement".into())],
    )
    .unwrap();
    assert_eq!(
        db.turns_for_window(&w)
            .unwrap()
            .iter()
            .filter(|t| t.person_id.is_some())
            .count(),
        3
    );
    for example in examples {
        db.forget_voice(&example.id).unwrap();
    }
    db.catchup_mark(
        "people",
        "samples",
        "changed",
        "retry",
        "inputs may have moved",
    )
    .unwrap();
    assert!(
        db.catchup_voice_work().unwrap().is_empty(),
        "forget provenance is stronger than an obsolete receipt"
    );
    assert!(
        db.turns_for_window(&w)
            .unwrap()
            .iter()
            .all(|t| t.person_id.is_none())
    );
}

#[test]
fn work_and_commit_check_unlinked_live_evidence_even_if_forgotten_or_ledger_was_lost() {
    let db = Store::open_in_memory().unwrap();
    let r = recording("recorded", FIRST, 96_000);
    add(&db, &r);
    batch(
        &db,
        &r,
        "text",
        vec![(0, 1000, "From the recording".into())],
    );
    // None of these represents this recorded source inside the recording.
    external(
        &db,
        &r.session,
        "before",
        &clip(0, "Microphone", FIRST - 48_000, 1),
    );
    external(
        &db,
        &r.session,
        "other-source",
        &clip(1, "Application", FIRST, 2),
    );
    external(
        &db,
        "unrelated-clock",
        "during",
        &clip(0, "Microphone", FIRST, 3),
    );
    let stale = only(&db);
    external(
        &db,
        &r.session,
        "original",
        &clip(0, "Microphone", FIRST + 1, 4),
    );
    let (id, window): (String, Option<String>) = db
        .conn
        .query_row(
            "SELECT id,window_id FROM people_voice_evidence WHERE interval='original'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(window, None);
    assert!(db.catchup_voice_work().unwrap().is_empty());
    db.forget_voice(&id).unwrap();
    assert!(db.voice_audio(&id).is_err());
    assert!(db.catchup_voice_work().unwrap().is_empty());
    assert_eq!(
        db.catchup_finish_voices(&stale, &[clip(0, "Microphone", FIRST, 9)], "done", "")
            .unwrap(),
        0
    );
    assert_eq!(
        count(&db.conn, "SELECT count(*) FROM people_live_intervals"),
        0
    );
    assert!(
        !db.catchup_ledger()
            .unwrap()
            .contains_key(&("people".into(), r.recording))
    );
}

#[test]
fn retry_is_resumable_and_terminal_skip_reopens_only_for_current_recording_or_transcript() {
    let db = Store::open_in_memory().unwrap();
    let mut r = recording("snapshot", FIRST, 144_000);
    r.session.clear();
    add(&db, &r);
    batch(&db, &r, "one", vec![(0, 1000, "Original speech".into())]);
    let old = only(&db);
    assert!(!old.session.is_empty() && old.session != old.interval);
    assert_eq!(
        db.catchup_finish_voices(&old, &[], "retry", "File in use")
            .unwrap(),
        0
    );
    assert_eq!(only(&db).stamp, old.stamp);
    assert_eq!(
        db.catchup_finish_voices(&old, &[], "skipped", "No usable excerpt")
            .unwrap(),
        0
    );
    assert!(db.catchup_voice_work().unwrap().is_empty());
    batch(&db, &r, "two", vec![(1500, 2500, "More speech".into())]);
    let more = only(&db);
    assert_ne!(more.stamp, old.stamp);
    assert_eq!(more.turns.len(), 2);
    assert_eq!(
        db.catchup_finish_voices(&old, &[clip(0, "Microphone", FIRST, 1)], "done", "")
            .unwrap(),
        0
    );
    assert!(db.voice_examples(None).unwrap().is_empty());
    r.tracks[0].gaps.push((FIRST + 480, FIRST + 960));
    r.tracks[0].gap_frames = 480;
    db.catchup_recording(
        "snapshot",
        "changed-mapping",
        &r,
        "added",
        &serde_json::to_string(&r).unwrap(),
    )
    .unwrap();
    let changed = only(&db);
    assert_ne!(changed.stamp, more.stamp);
    assert_eq!(changed.session, old.session);
    assert_eq!(
        changed.recording.tracks[0].gaps,
        [(FIRST + 480, FIRST + 960)]
    );
    assert!(more.recording.tracks[0].gaps.is_empty());
    assert_eq!(
        db.catchup_finish_voices(&more, &[], "skipped", "Not the current timing")
            .unwrap(),
        0
    );
    assert_eq!(only(&db).stamp, changed.stamp);
    let detail = serde_json::to_string(&r).unwrap();
    for unavailable in ["retry", "skipped"] {
        db.catchup_mark("recording", "snapshot", "busy", unavailable, &detail)
            .unwrap();
        assert!(db.catchup_voice_work().unwrap().is_empty());
        assert_eq!(
            db.catchup_finish_voices(&changed, &[clip(0, "Microphone", FIRST, 3)], "done", "")
                .unwrap(),
            0
        );
    }
    db.catchup_recording("snapshot", "readable", &r, "added", &detail)
        .unwrap();
    assert_eq!(only(&db).recording.tracks[0].gaps, r.tracks[0].gaps);
}

#[test]
fn selection_is_bounded_and_fair_and_sees_overlap_just_beyond_the_quota() {
    let db = Store::open_in_memory().unwrap();
    let mut r = recording("many", FIRST, 48_000 * 70);
    r.tracks.push(Track {
        ordinal: Some(1),
        label: "Application".into(),
        parts: vec![part(
            r.folder.join("Application-2-many.wav"),
            0,
            0,
            48_000 * 70,
        )],
        gap_frames: 0,
        gaps: vec![],
        uncertain: false,
    });
    add(&db, &r);
    let mut rows = Vec::new();
    for i in 0..60 {
        let at = FIRST + i * 48_000;
        rows.push((0, at, at + 48_000, "First source"));
        rows.push((1, at, at + 48_000, "Second source"));
    }
    let overlap = FIRST + 23 * 48_000 + 24_000;
    rows.push((0, overlap, overlap + 48_000, "Overlapping passage"));
    let j = live(FIRST, r.end, &rows);
    db.catchup_live("split", "journal", &j, &[("many", &r)])
        .unwrap();
    let w = only(&db);
    assert_eq!(w.turns.len(), 48);
    assert_eq!(w.turns.iter().filter(|t| t.ordinal == Some(0)).count(), 23);
    assert_eq!(w.turns.iter().filter(|t| t.ordinal == Some(1)).count(), 24);
    assert!(
        w.turns
            .iter()
            .any(|t| t.ordinal.is_none() && t.first == FIRST + 23 * 48_000)
    );
    assert!(
        db.catchup_finish_voices(
            &w,
            &[clip(0, "Microphone", FIRST + 23 * 48_000, 3)],
            "done",
            ""
        )
        .is_err()
    );
    assert!(db.voice_examples(None).unwrap().is_empty());
}

#[test]
fn standalone_unknown_and_preexisting_journal_scopes_never_authorize_a_voice() {
    let db = Store::open_in_memory().unwrap();
    db.catchup_batch(
        "loose",
        "file",
        Path::new("transcript.json"),
        AT,
        None,
        &[(0, 1000, "Only a transcript".into())],
    )
    .unwrap();
    assert!(db.catchup_voice_work().unwrap().is_empty());
    let mut r = recording("mixed", FIRST, 48_000);
    r.tracks[0].ordinal = None;
    r.tracks[0].label = "Combined".into();
    let id = add(&db, &r);
    let j = live(FIRST, r.end, &[(0, FIRST, r.end, "Combined recording")]);
    db.catchup_live("mixed-transcript", "file", &j, &[("mixed", &r)])
        .unwrap();
    let mixed = only(&db);
    assert!(mixed.turns[0].ordinal.is_none());
    assert!(
        db.catchup_finish_voices(&mixed, &[clip(0, "Microphone", FIRST, 3)], "done", "")
            .is_err()
    );
    assert_eq!(
        count(&db.conn, "SELECT count(*) FROM people_live_intervals"),
        0
    );
    // An earlier authorized People scope is not a row for catchup to replace.
    db.conn
        .execute(
            "INSERT INTO people_live_intervals VALUES(?1,'original','published',?2,?3)",
            params![id, FIRST as i64, r.end as i64],
        )
        .unwrap();
    let protected = only(&db);
    assert_ne!(protected.stamp, mixed.stamp);
    assert_eq!(
        db.catchup_finish_voices(&protected, &[], "skipped", "No separately recorded source")
            .unwrap(),
        0
    );
    assert_eq!(
        count(
            &db.conn,
            "SELECT count(*) FROM people_live_intervals WHERE session='original' AND interval='published'"
        ),
        1
    );
    assert!(db.catchup_voice_work().unwrap().is_empty());
    assert!(db.list_people().unwrap().is_empty());
}
