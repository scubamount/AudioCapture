//! Automatic names and topics stored with recordings and notes.

use super::{
    ArchiveError, NewNoteSource, Note, Result, STORE_BUSY, Store, Turn, now_ms, row_to_note,
    row_to_turn,
};
use crate::naming::{self, LocatedPhrase};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::time::Duration;

/// Surface the strongest few phrases, rather than indexing every isolated word as a topic.
const TOPICS_PER_RECORDING: usize = 8;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS recording_topic_state (
    window_id TEXT PRIMARY KEY REFERENCES windows(id) ON DELETE CASCADE,
    default_title TEXT NOT NULL,
    title_source TEXT NOT NULL DEFAULT 'default' CHECK(title_source IN ('default','automatic','user')),
    transcript_revision INTEGER NOT NULL DEFAULT 0,
    indexed_revision INTEGER NOT NULL DEFAULT 0,
    turn_generation INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS recording_topics_pending ON recording_topic_state(window_id,transcript_revision)
    WHERE indexed_revision < transcript_revision;
CREATE TABLE IF NOT EXISTS recording_topics (
    window_id TEXT NOT NULL REFERENCES recording_topic_state(window_id) ON DELETE CASCADE,
    topic_key TEXT NOT NULL,
    phrase TEXT NOT NULL,
    weight REAL NOT NULL,
    position INTEGER NOT NULL,
    first_turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    last_start_ms INTEGER NOT NULL,
    PRIMARY KEY(window_id,topic_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS recording_topics_key ON recording_topics(topic_key);
CREATE INDEX IF NOT EXISTS recording_topics_first ON recording_topics(first_turn_id);
CREATE TABLE IF NOT EXISTS recording_topic_passages (
    topic_key TEXT NOT NULL,
    window_id TEXT NOT NULL,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    PRIMARY KEY(topic_key,window_id,turn_id),
    FOREIGN KEY(window_id,topic_key) REFERENCES recording_topics(window_id,topic_key) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS recording_topic_passages_turn ON recording_topic_passages(turn_id);
CREATE INDEX IF NOT EXISTS catchup_transcript_turns ON turns(transcript_id,start_ms,id);
CREATE INDEX IF NOT EXISTS topic_note_sources_passage ON note_sources(window_id,turn_id,note_id);
CREATE INDEX IF NOT EXISTS topic_notes_updated ON notes(updated_at DESC,id);

CREATE TRIGGER IF NOT EXISTS recording_topics_on_recording AFTER INSERT ON windows BEGIN
    INSERT INTO recording_topic_state(window_id,default_title) VALUES(NEW.id,NEW.title);
END;
CREATE TRIGGER IF NOT EXISTS recording_topics_on_transcript AFTER INSERT ON transcripts BEGIN
    UPDATE recording_topic_state SET transcript_revision=NEW.revision
    WHERE window_id=NEW.window_id AND transcript_revision<NEW.revision;
END;
CREATE TRIGGER IF NOT EXISTS recording_topics_delete_transcript AFTER DELETE ON transcripts BEGIN
    UPDATE recording_topic_state SET transcript_revision=coalesce((
        SELECT max(revision) FROM transcripts WHERE window_id=OLD.window_id),0),
        indexed_revision=-1,turn_generation=turn_generation+1
    WHERE window_id=OLD.window_id AND transcript_revision=OLD.revision;
END;
CREATE TRIGGER IF NOT EXISTS recording_topics_insert_turn AFTER INSERT ON turns BEGIN
    UPDATE recording_topic_state SET indexed_revision=0,turn_generation=turn_generation+1
    WHERE window_id=NEW.window_id AND transcript_revision=(SELECT revision FROM transcripts WHERE id=NEW.transcript_id);
END;
CREATE TRIGGER IF NOT EXISTS recording_topics_delete_turn AFTER DELETE ON turns BEGIN
    UPDATE recording_topic_state SET indexed_revision=0,turn_generation=turn_generation+1
    WHERE window_id=OLD.window_id AND transcript_revision=(SELECT revision FROM transcripts WHERE id=OLD.transcript_id);
END;
CREATE TRIGGER IF NOT EXISTS recording_topics_update_turn AFTER UPDATE ON turns BEGIN
    UPDATE recording_topic_state SET indexed_revision=0,turn_generation=turn_generation+1
    WHERE (window_id=OLD.window_id AND transcript_revision=(SELECT revision FROM transcripts WHERE id=OLD.transcript_id))
       OR (window_id=NEW.window_id AND transcript_revision=(SELECT revision FROM transcripts WHERE id=NEW.transcript_id));
END;
"#;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    if !conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('recording_topic_state') WHERE name='turn_generation')",
        [], |r| r.get::<_,bool>(0))? {
        conn.execute_batch("ALTER TABLE recording_topic_state ADD COLUMN turn_generation INTEGER NOT NULL DEFAULT 0;
            UPDATE recording_topic_state SET indexed_revision=0 WHERE transcript_revision>0;")?;
    }
    // Preserve any existing state when an earlier, additive schema already included these tables.
    // An existing recording with no transcript is already current at zero; no idle work for it.
    conn.execute(
        "INSERT INTO recording_topic_state(window_id,default_title,transcript_revision)
         SELECT w.id,w.title,COALESCE((SELECT MAX(t.revision) FROM transcripts t WHERE t.window_id=w.id),0)
         FROM windows w WHERE NOT EXISTS(SELECT 1 FROM recording_topic_state s WHERE s.window_id=w.id)",
        [],
    )?;
    validate_schema(conn)
}

pub(super) fn validate_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT s.window_id,s.default_title,s.title_source,s.transcript_revision,s.indexed_revision,s.turn_generation,
                t.window_id,t.topic_key,t.phrase,t.weight,t.position,t.first_turn_id,t.last_start_ms,
                p.window_id,p.topic_key,p.turn_id
         FROM recording_topic_state s,recording_topics t,recording_topic_passages p LIMIT 0",
    )?;
    let objects: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE
            (type='trigger' AND ((name='recording_topics_on_recording' AND tbl_name='windows')
                             OR (name IN ('recording_topics_on_transcript','recording_topics_delete_transcript') AND tbl_name='transcripts')
                             OR (name IN ('recording_topics_insert_turn','recording_topics_delete_turn','recording_topics_update_turn') AND tbl_name='turns')))
            OR (type='index' AND (
                (name='recording_topics_pending' AND tbl_name='recording_topic_state')
                OR (name IN ('recording_topics_key','recording_topics_first') AND tbl_name='recording_topics')
                OR (name='recording_topic_passages_turn' AND tbl_name='recording_topic_passages')
                OR (name='catchup_transcript_turns' AND tbl_name='turns')
                OR (name='topic_note_sources_passage' AND tbl_name='note_sources')
                OR (name='topic_notes_updated' AND tbl_name='notes')))",
        [],
        |r| r.get(0),
    )?;
    if objects != 13 {
        return Err(ArchiveError::Invalid(
            "This library's topic index is incomplete.".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicSummary {
    pub key: String,
    pub phrase: String,
    pub recordings: usize,
    pub last_heard: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TopicPassage {
    pub title: String,
    pub started_at: i64,
    pub turn: Turn,
}

struct Pending {
    recording: String,
    transcript: Option<String>,
    revision: i64,
    generation: i64,
}

struct PassageLocation {
    id: String,
    start_ms: i64,
}

struct Prepared {
    locations: Vec<PassageLocation>,
    phrases: Vec<LocatedPhrase>,
    title: Option<String>,
}

// Drive the read from the partial index. In a settled library this executes no transcript or
// turn lookup, and does not enter a transaction or take a write lock.
const PENDING: &str =
    "SELECT s.window_id,t.id,s.transcript_revision,s.turn_generation FROM recording_topic_state s INDEXED BY recording_topics_pending
     LEFT JOIN transcripts t ON t.window_id=s.window_id AND t.revision=s.transcript_revision
     WHERE s.indexed_revision < s.transcript_revision ORDER BY s.window_id LIMIT ?1";

impl Store {
    fn pending_topics(&self, limit: usize) -> Result<Vec<Pending>> {
        let mut stmt = self.conn.prepare_cached(PENDING)?;
        let rows = stmt.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
            Ok(Pending {
                recording: r.get(0)?,
                transcript: r.get(1)?,
                revision: r.get(2)?,
                generation: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn prepare_topics(&self, job: &Pending) -> Result<Prepared> {
        // Release the reader before ranking; publish checks the turn generation as well
        // as the transcript ID, so a catch-up append cannot race a stale result into place.
        let mut locations = Vec::new();
        let mut texts = Vec::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id,start_ms,text FROM turns WHERE transcript_id=?1 AND window_id=?2 ORDER BY start_ms,id",
            )?;
            let mut rows = stmt.query(params![job.transcript, job.recording])?;
            while let Some(row) = rows.next()? {
                locations.push(PassageLocation {
                    id: row.get(0)?,
                    start_ms: row.get(1)?,
                });
                texts.push(row.get::<_, String>(2)?);
            }
        }
        let mut phrases =
            naming::located_phrases(texts.iter().map(String::as_str), TOPICS_PER_RECORDING);
        let title = naming::title_from(phrases.iter().map(|p| &p.phrase));
        for phrase in &mut phrases {
            phrase.phrase.text = naming::sentence_case(&phrase.phrase.text);
        }
        Ok(Prepared {
            locations,
            phrases,
            title,
        })
    }

    fn publish_topics(&self, job: &Pending, prepared: &Prepared) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // Claim exactly the input we ranked. A concurrent rename retains title ownership.
        if tx.execute(
            "UPDATE recording_topic_state SET indexed_revision=?2,
                title_source=CASE WHEN title_source='user' THEN 'user' WHEN ?4 IS NULL THEN 'default' ELSE 'automatic' END
             WHERE window_id=?1 AND transcript_revision=?2 AND indexed_revision<?2
               AND turn_generation=?5 AND ?3 IS (SELECT id FROM transcripts WHERE window_id=?1 AND revision=?2)",
            params![job.recording, job.revision, job.transcript, prepared.title,job.generation],
        )? == 0 {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM recording_topics WHERE window_id=?1",
            [&job.recording],
        )?;
        if !prepared.phrases.is_empty() {
            let mut topic = tx.prepare_cached(
                "INSERT INTO recording_topics(window_id,topic_key,phrase,weight,position,first_turn_id,last_start_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?;
            let mut passage = tx.prepare_cached(
                "INSERT INTO recording_topic_passages(topic_key,window_id,turn_id) VALUES(?1,?2,?3)",
            )?;
            for (position, entry) in prepared.phrases.iter().enumerate() {
                let last = entry
                    .other_turns
                    .last()
                    .copied()
                    .unwrap_or(entry.first_turn);
                topic.execute(params![
                    job.recording,
                    entry.key,
                    entry.phrase.text,
                    f64::from(entry.phrase.weight),
                    position as i64,
                    prepared.locations[entry.first_turn].id,
                    prepared.locations[last].start_ms,
                ])?;
                for index in
                    std::iter::once(entry.first_turn).chain(entry.other_turns.iter().copied())
                {
                    passage.execute(params![
                        entry.key,
                        job.recording,
                        prepared.locations[index].id
                    ])?;
                }
            }
        }
        tx.execute(
            "UPDATE windows SET title=COALESCE(?2,s.default_title),updated_at=?3,revision=windows.revision+1
             FROM recording_topic_state s WHERE windows.id=?1 AND s.window_id=windows.id
               AND s.title_source<>'user' AND windows.title<>COALESCE(?2,s.default_title)",
            params![job.recording, prepared.title, now_ms()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Update at most `limit` recordings. A busy recorder takes precedence; another tick
    /// can retry unpublished work. Other store operations retain their normal busy timeout.
    pub fn refresh_topics(&self, limit: usize) -> Result<usize> {
        if limit == 0 {
            return Ok(0);
        }
        self.conn.busy_timeout(Duration::ZERO)?;
        let mut updated = 0;
        let result = (|| -> Result<()> {
            for job in self.pending_topics(limit)? {
                let prepared = self.prepare_topics(&job)?;
                if self.publish_topics(&job, &prepared)? {
                    updated += 1;
                }
            }
            Ok(())
        })();
        self.conn.busy_timeout(STORE_BUSY)?;
        match result {
            Err(ArchiveError::Sql(e))
                if matches!(
                    e.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) =>
            {
                Ok(updated)
            }
            other => other.map(|()| updated),
        }
    }

    pub fn topics(&self) -> Result<Vec<TopicSummary>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT t.topic_key,MIN(t.phrase),COUNT(*),MAX(w.started_at+t.last_start_ms) AS heard
             FROM recording_topics t JOIN recording_topic_state s ON s.window_id=t.window_id
             JOIN windows w ON w.id=t.window_id WHERE s.indexed_revision=s.transcript_revision
             GROUP BY t.topic_key ORDER BY COUNT(*) DESC,heard DESC,t.topic_key",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(TopicSummary {
                key: r.get(0)?,
                phrase: r.get(1)?,
                recordings: r.get(2)?,
                last_heard: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn topic_passages(&self, key: &str) -> Result<Vec<TopicPassage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT t.id,t.transcript_id,t.window_id,t.source_id,t.start_ms,t.end_ms,t.text,t.confidence,
                    t.person_id,t.created_at,w.title,w.started_at
             FROM recording_topic_passages p JOIN recording_topic_state s ON s.window_id=p.window_id
             JOIN windows w ON w.id=p.window_id JOIN turns t ON t.id=p.turn_id AND t.window_id=p.window_id
             WHERE p.topic_key=?1 AND s.indexed_revision=s.transcript_revision
             ORDER BY w.started_at+t.start_ms DESC,w.id,t.id",
        )?;
        let rows = stmt.query_map([key], |r| {
            Ok(TopicPassage {
                turn: row_to_turn(r)?,
                title: r.get(10)?,
                started_at: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn recording_topics(&self, id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT t.phrase FROM recording_topics t JOIN recording_topic_state s ON s.window_id=t.window_id
             WHERE t.window_id=?1 AND s.indexed_revision=s.transcript_revision ORDER BY t.position",
        )?;
        Ok(stmt
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn rename_recording(&self, id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ArchiveError::Invalid(
                "Enter a name for the recording.".into(),
            ));
        }
        let tx = self.conn.unchecked_transaction()?;
        if tx.execute(
            "UPDATE recording_topic_state SET title_source='user' WHERE window_id=?1",
            [id],
        )? == 0
        {
            return Err(ArchiveError::NotFound(id.into()));
        }
        tx.execute(
            "UPDATE windows SET title=?2,updated_at=?3,revision=revision+1 WHERE id=?1 AND title<>?2",
            params![id, name, now_ms()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn topic_notes(&self, key: &str) -> Result<Vec<Note>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id,title,body,state,revision,created_at,updated_at FROM notes WHERE id IN (
                 SELECT ns.note_id FROM recording_topic_passages p
                 JOIN recording_topic_state s ON s.window_id=p.window_id
                 JOIN note_sources ns ON ns.window_id=p.window_id AND ns.turn_id=p.turn_id
                 WHERE p.topic_key=?1 AND s.transcript_revision=s.indexed_revision
             ) ORDER BY updated_at DESC,id",
        )?;
        Ok(stmt
            .query_map([key], row_to_note)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn all_topic_notes(&self) -> Result<Vec<Note>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id,title,body,state,revision,created_at,updated_at FROM notes ORDER BY updated_at DESC,id",
        )?;
        Ok(stmt
            .query_map([], row_to_note)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn automatic_note_title(
        &self,
        body: &str,
        sources: &[NewNoteSource<'_>],
    ) -> Result<String> {
        let mut cited = Vec::with_capacity(sources.len());
        if !sources.is_empty() {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT text FROM turns WHERE window_id=?1 AND id=?2")?;
            for source in sources {
                if let Some(text) = stmt
                    .query_row(params![source.window_id, source.turn_id], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                {
                    cited.push(text);
                }
            }
        }
        let phrases = naming::key_phrases(
            std::iter::once(body).chain(cited.iter().map(String::as_str)),
            TOPICS_PER_RECORDING,
        );
        Ok(naming::title(&phrases).unwrap_or_else(|| "Saved note".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{
        NewTurn, NoteState, Transcript, archive_schema_version, new_id, validate_archive_schema,
    };
    use std::path::PathBuf;
    use std::time::Instant;

    struct TestFile(PathBuf);

    impl TestFile {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "{}-{}.db",
                new_id("topic-test"),
                std::process::id()
            )))
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let mut path = self.0.as_os_str().to_owned();
                path.push(suffix);
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn transcribe(store: &Store, id: &str, rows: &[(i64, &str)]) -> Transcript {
        let turns: Vec<_> = rows
            .iter()
            .map(|&(start, text)| NewTurn {
                source_id: None,
                start_ms: start,
                end_ms: start + 500,
                text,
                confidence: None,
                person_id: None,
            })
            .collect();
        store
            .insert_transcript(id, "fixture", None, "ready", &turns)
            .unwrap()
    }

    fn citation(turn: &Turn) -> NewNoteSource<'_> {
        NewNoteSource {
            window_id: &turn.window_id,
            turn_id: &turn.id,
            start_ms: turn.start_ms,
            end_ms: turn.end_ms,
        }
    }

    fn title(store: &Store, id: &str) -> String {
        store.get_window(id).unwrap().unwrap().title
    }

    fn state(store: &Store, id: &str) -> (String, i64) {
        store.conn.query_row("SELECT title_source,indexed_revision FROM recording_topic_state WHERE window_id=?1",
            [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    // Reproduce the released schema even when Topics and Catch Up are built together.
    const REMOVE_V3: &str = "
        DROP TRIGGER recording_topics_on_recording; DROP TRIGGER recording_topics_on_transcript;
        DROP TRIGGER recording_topics_delete_transcript; DROP TRIGGER recording_topics_insert_turn;
        DROP TRIGGER recording_topics_delete_turn; DROP TRIGGER recording_topics_update_turn;
        DROP TABLE recording_topic_passages; DROP TABLE recording_topics; DROP TABLE recording_topic_state;
        DROP INDEX catchup_transcript_turns; DROP INDEX topic_note_sources_passage; DROP INDEX topic_notes_updated;
        DROP TABLE IF EXISTS catchup_turns; DROP TABLE IF EXISTS catchup_journals;
        DROP TABLE IF EXISTS catchup_sources; DROP TABLE IF EXISTS catchup_ledger;
        DROP INDEX IF EXISTS catchup_segment_path;
        UPDATE schema_version SET version=2; PRAGMA user_version=2;";

    #[test]
    fn released_v2_keeps_its_uuid_titles_citations_and_latest_transcript_on_upgrade() {
        let file = TestFile::new();
        let old = Store::open(&file.0).unwrap();
        let uuid = old.library_id().unwrap();
        old.conn.execute_batch(REMOVE_V3).unwrap();
        let recording = old.create_window("fixture", "Imported recording").unwrap();
        let silent = old.create_window("fixture", "No transcript yet").unwrap();
        transcribe(&old, &recording.id, &[(1_000, "Obsolete topic")]);
        let latest = transcribe(&old, &recording.id, &[(12_000, "Budget review")]);
        let note = old
            .create_note(
                "Original note",
                "A saved decision",
                &[citation(&latest.turns[0])],
            )
            .unwrap();
        drop(old);

        let mut other_uuid = uuid.clone();
        let last = other_uuid.pop().unwrap();
        other_uuid.push(if last == '0' { '1' } else { '0' });
        assert!(Store::open_existing_bound(&file.0, &other_uuid).is_err());
        let bound = Store::open_existing_bound(&file.0, &uuid).unwrap();
        assert_eq!(
            archive_schema_version(&bound.conn).unwrap(),
            2,
            "a live bound open must not migrate"
        );
        assert_eq!(bound.library_id().unwrap(), uuid);
        drop(bound);

        let store = Store::open_existing(&file.0).unwrap();
        assert_eq!(archive_schema_version(&store.conn).unwrap(), 3);
        assert_eq!(store.library_id().unwrap(), uuid);
        assert_eq!(title(&store, &recording.id), "Imported recording");
        assert_eq!(state(&store, &recording.id), ("default".into(), 0));
        assert_eq!(store.refresh_topics(10).unwrap(), 1);
        assert_eq!(
            state(&store, &recording.id),
            ("automatic".into(), latest.revision)
        );
        assert_eq!(title(&store, &recording.id), "Budget review");
        assert_eq!(title(&store, &silent.id), "No transcript yet");
        assert_eq!(store.topic_notes("budget review").unwrap(), [note]);
        assert_eq!(
            store
                .topics()
                .unwrap()
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            ["budget review"]
        );
        assert_eq!(
            store.topic_passages("budget review").unwrap()[0].turn,
            latest.turns[0]
        );
        drop(store);
        let bound = Store::open_existing_bound(&file.0, &uuid).unwrap();
        assert_eq!(bound.refresh_topics(10).unwrap(), 0);
        assert_eq!(
            bound.recording_topics(&recording.id).unwrap(),
            ["Budget review"]
        );
    }

    #[test]
    fn validation_does_not_repair_incomplete_topic_or_legacy_people_schemas() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch("DROP TRIGGER recording_topics_on_transcript")
            .unwrap();
        assert!(validate_archive_schema(&store.conn).is_err());
        assert!(store.migrate(false).is_err());
        store.conn.execute_batch(
            "UPDATE schema_version SET version=2; PRAGMA user_version=2; PRAGMA application_id=0"
        ).unwrap();
        assert!(validate_archive_schema(&store.conn).is_err());
        store
            .conn
            .pragma_update(None, "application_id", super::super::ARCHIVE_APPLICATION)
            .unwrap();
        store
            .conn
            .execute_batch("DROP TABLE people_voice_history")
            .unwrap();
        assert!(validate_archive_schema(&store.conn).is_err());
        assert!(store.migrate(false).is_err());
    }

    #[test]
    fn grouped_variants_count_recordings_and_link_every_distinct_passage_in_time_order() {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .create_window("fixture", "First recording")
            .unwrap()
            .id;
        let b = store
            .create_window("fixture", "Second recording")
            .unwrap()
            .id;
        store
            .conn
            .execute("UPDATE windows SET started_at=10000 WHERE id=?1", [&a])
            .unwrap();
        store
            .conn
            .execute("UPDATE windows SET started_at=15000 WHERE id=?1", [&b])
            .unwrap();
        // Deliberately inserted out of time order. Two mentions in one passage are one citation.
        let older = transcribe(
            &store,
            &a,
            &[
                (12_000, "Budgets reviewed"),
                (1_000, "Budget review. Budget review."),
            ],
        );
        let newer = transcribe(&store, &b, &[(1_000, "Budget reviews")]);
        assert_eq!(store.refresh_topics(0).unwrap(), 0);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(store.refresh_topics(1).unwrap(), 0);
        assert_eq!(
            store.topics().unwrap(),
            [TopicSummary {
                key: "budget review".into(),
                phrase: "Budget review".into(),
                recordings: 2,
                last_heard: 22_000,
            }]
        );
        let first: String = store.conn.query_row(
            "SELECT first_turn_id FROM recording_topics WHERE window_id=?1 AND topic_key='budget review'",
            [&a], |r| r.get(0),
        ).unwrap();
        assert_eq!(first, older.turns[1].id);
        store.rename_recording(&a, "Kept recording").unwrap();
        let passages = store.topic_passages("budget review").unwrap();
        assert_eq!(
            passages
                .iter()
                .map(|p| p.turn.id.as_str())
                .collect::<Vec<_>>(),
            [
                older.turns[0].id.as_str(),
                newer.turns[0].id.as_str(),
                older.turns[1].id.as_str()
            ]
        );
        assert_eq!(passages[0].title, "Kept recording");
        assert_eq!(passages[0].started_at, 10_000);
    }

    #[test]
    fn phrase_free_and_empty_replacements_restore_only_automatic_names() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .create_window("fixture", "Original recording")
            .unwrap()
            .id;
        assert_eq!(store.refresh_topics(1).unwrap(), 0);
        transcribe(&store, &id, &[(1_000, "um okay you know")]);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(state(&store, &id), ("default".into(), 1));
        assert_eq!(title(&store, &id), "Original recording");
        assert_eq!(store.refresh_topics(1).unwrap(), 0);

        transcribe(&store, &id, &[(1_000, "Design review")]);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(title(&store, &id), "Design review");
        transcribe(&store, &id, &[]);
        assert!(
            store.topics().unwrap().is_empty(),
            "unpublished replacement must not expose obsolete links"
        );
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(title(&store, &id), "Original recording");
        assert!(store.topic_passages("design review").unwrap().is_empty());
        assert!(store.recording_topics(&id).unwrap().is_empty());
        assert_eq!(state(&store, &id), ("default".into(), 3));
        assert_eq!(store.refresh_topics(1).unwrap(), 0);

        transcribe(&store, &id, &[(12_000, "Budget review")]);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        // Choosing even the exact displayed name expresses the user's intent to keep it.
        store.rename_recording(&id, "Budget review").unwrap();
        assert!(store.rename_recording(&id, "  ").is_err());
        transcribe(&store, &id, &[(12_000, "Supply plan")]);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(store.recording_topics(&id).unwrap(), ["Supply plan"]);
        assert_eq!(state(&store, &id), ("user".into(), 5));
        transcribe(&store, &id, &[]);
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(title(&store, &id), "Budget review");
    }

    #[test]
    fn latest_turn_edits_invalidate_inflight_ranking_and_deletions_restore_the_right_title() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .create_window("fixture", "Imported recording")
            .unwrap()
            .id;
        let first = transcribe(&store, &id, &[(0, "Budget review")]);
        let second = transcribe(&store, &id, &[(0, "Copper routing")]);
        let pending = store.pending_topics(1).unwrap().pop().unwrap();
        let stale = store.prepare_topics(&pending).unwrap();
        store
            .conn
            .execute(
                "UPDATE turns SET text='Dock schedule' WHERE id=?1",
                [&second.turns[0].id],
            )
            .unwrap();
        assert!(!store.publish_topics(&pending, &stale).unwrap());
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(store.recording_topics(&id).unwrap(), ["Dock schedule"]);
        assert_eq!(title(&store, &id), "Dock schedule");
        store
            .conn
            .execute(
                "UPDATE turns SET text='Supply audit' WHERE id=?1",
                [&first.turns[0].id],
            )
            .unwrap();
        assert_eq!(store.refresh_topics(1).unwrap(), 0);
        store
            .conn
            .execute("DELETE FROM turns WHERE id=?1", [&second.turns[0].id])
            .unwrap();
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert!(store.recording_topics(&id).unwrap().is_empty());
        assert_eq!(title(&store, &id), "Imported recording");
        store
            .conn
            .execute("DELETE FROM transcripts WHERE id=?1", [&second.id])
            .unwrap();
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert_eq!(store.recording_topics(&id).unwrap(), ["Supply audit"]);
        assert_eq!(title(&store, &id), "Supply audit");
        store.rename_recording(&id, "My own recording").unwrap();
        store
            .conn
            .execute("DELETE FROM transcripts WHERE id=?1", [&first.id])
            .unwrap();
        assert_eq!(store.refresh_topics(1).unwrap(), 1);
        assert!(store.topics().unwrap().is_empty());
        assert_eq!(title(&store, &id), "My own recording");
        assert_eq!(store.refresh_topics(1).unwrap(), 0);
    }

    #[test]
    fn notes_use_body_and_exact_citations_and_remain_reviewable_when_topics_disappear() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .create_window("fixture", "Original recording")
            .unwrap()
            .id;
        let old = transcribe(
            &store,
            &id,
            &[(1_000, "Budget review"), (12_000, "Design review")],
        );
        store.refresh_topics(1).unwrap();
        let first = store
            .create_note(
                "",
                "Budget review and delivery date",
                &[citation(&old.turns[0])],
            )
            .unwrap();
        let second = store
            .create_note(" ", "okay", &[citation(&old.turns[1])])
            .unwrap();
        let standalone = store.create_note("", "Supply plan", &[]).unwrap();
        assert_eq!(first.title, "Budget review");
        assert_eq!(second.title, "Design review");
        assert_eq!(standalone.title, "Supply plan");
        assert_eq!(store.topic_notes("budget review").unwrap(), [first.clone()]);
        assert_eq!(
            store.topic_notes("design review").unwrap(),
            [second.clone()]
        );
        for (index, note) in [&second, &standalone, &first].into_iter().enumerate() {
            store
                .conn
                .execute(
                    "UPDATE notes SET updated_at=?1 WHERE id=?2",
                    params![index as i64, note.id],
                )
                .unwrap();
        }
        assert_eq!(
            store
                .all_topic_notes()
                .unwrap()
                .iter()
                .map(|n| &n.id)
                .collect::<Vec<_>>(),
            [&first.id, &standalone.id, &second.id]
        );

        let current = transcribe(
            &store,
            &id,
            &[(1_000, "Budget review"), (12_000, "Supply plan")],
        );
        store.refresh_topics(1).unwrap();
        assert!(
            store.topic_notes("budget review").unwrap().is_empty(),
            "an old turn is not the current citation"
        );
        assert!(
            store.topic_notes("supply plan").unwrap().is_empty(),
            "matching a note's body is not a citation"
        );
        assert_eq!(
            store.note_sources(&first.id).unwrap()[0].turn_id,
            old.turns[0].id
        );
        let all = store.all_topic_notes().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter().find(|n| n.id == second.id).unwrap().state,
            NoteState::Stale
        );
        let reviewed = store.note_review(&first.id).unwrap();
        assert_eq!(reviewed, [current.turns[0].clone()]);
        store
            .confirm_note(&first.id, first.revision, &reviewed)
            .unwrap();
        assert_eq!(store.topic_notes("budget review").unwrap()[0].id, first.id);
        assert_eq!(
            store.note_sources(&first.id).unwrap()[0].turn_id,
            current.turns[0].id
        );
        transcribe(&store, &id, &[]);
        store.refresh_topics(1).unwrap();
        assert!(store.topics().unwrap().is_empty());
        assert_eq!(store.all_topic_notes().unwrap().len(), 3);
    }

    #[test]
    fn a_newer_transcript_or_another_indexer_wins_and_a_concurrent_rename_is_kept() {
        let file = TestFile::new();
        let reader = Store::open(&file.0).unwrap();
        let writer = Store::open_existing_bound(&file.0, &reader.library_id().unwrap()).unwrap();
        let id = reader
            .create_window("fixture", "Original recording")
            .unwrap()
            .id;
        transcribe(&reader, &id, &[(1_000, "Superseded phrase")]);
        let old = reader.pending_topics(1).unwrap().pop().unwrap();
        let old_result = reader.prepare_topics(&old).unwrap();
        let latest = transcribe(&writer, &id, &[(12_000, "Design review")]);
        assert!(!reader.publish_topics(&old, &old_result).unwrap());
        assert_eq!(title(&reader, &id), "Original recording");
        let current = reader.pending_topics(1).unwrap().pop().unwrap();
        let current_result = reader.prepare_topics(&current).unwrap();
        writer.rename_recording(&id, "Manual name").unwrap();
        assert!(reader.publish_topics(&current, &current_result).unwrap());
        assert!(!writer.publish_topics(&current, &current_result).unwrap());
        assert_eq!(state(&writer, &id), ("user".into(), latest.revision));
        assert_eq!(title(&reader, &id), "Manual name");
        assert_eq!(
            reader.topic_passages("design review").unwrap()[0].turn,
            latest.turns[0]
        );
    }

    #[test]
    fn timer_yields_to_an_existing_writer_and_retries_after_release() {
        let file = TestFile::new();
        let reader = Store::open(&file.0).unwrap();
        let writer = Store::open_existing_bound(&file.0, &reader.library_id().unwrap()).unwrap();
        let id = reader
            .create_window("fixture", "Original recording")
            .unwrap()
            .id;
        transcribe(&writer, &id, &[(1_000, "Budget review")]);
        let lock =
            Transaction::new_unchecked(&writer.conn, TransactionBehavior::Immediate).unwrap();
        let start = Instant::now();
        assert_eq!(reader.refresh_topics(2).unwrap(), 0);
        assert!(
            start.elapsed() < STORE_BUSY / 2,
            "the UI waited for the normal writer timeout"
        );
        lock.commit().unwrap();
        assert_eq!(reader.refresh_topics(2).unwrap(), 1);
        assert_eq!(title(&reader, &id), "Budget review");
    }

    #[test]
    fn settled_library_uses_constant_idle_work_and_never_rewrites_empty_results() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<512)
             INSERT INTO windows(id,origin,title,started_at,state,revision,created_at,updated_at)
             SELECT 'rec-'||i,'fixture','No speech',i,'complete',1,i,i FROM n;
             INSERT INTO transcripts(id,window_id,revision,engine,state,created_at)
             SELECT 'tr-'||id,id,1,'fixture','complete',1 FROM windows;
             UPDATE recording_topic_state SET indexed_revision=transcript_revision;",
            )
            .unwrap();
        let changes = || {
            store
                .conn
                .query_row("SELECT total_changes()", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = changes();
        // A walk through the settled recordings or transcripts would exceed this SQLite VM budget.
        store.conn.progress_handler(250, Some(|| true));
        let idle = store.refresh_topics(3);
        store.conn.progress_handler(0, None::<fn() -> bool>);
        assert_eq!(idle.unwrap(), 0);
        assert_eq!(changes(), before);
    }
}
