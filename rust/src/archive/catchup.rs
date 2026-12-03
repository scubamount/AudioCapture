//! Library writes used when earlier recordings and transcripts are brought in.
//!
//! Receipts use the caller's `(kind,key)`, independently of a changing physical `stamp`.
//! A recording receipt's `window_id` is the real library ID (including a reused import);
//! `detail` is the caller's Recording JSON. `catchup_sources` maps a writer ordinal,
//! or (-1, label) for unnumbered audio, to its library source. New recording origins
//! are `catchup-recording`, `live-index` and `catchup-batch`; file coverage is complete
//! or partial. Segments are references, never receipts for managed media.

use super::{
    ArchiveError, CoverageState, LiveIndexProvenance, LiveIndexSource, LiveIndexWindow, NewTurn,
    Result, SourceKind, Store, Turn, new_id, now_ms, voices,
};
use crate::catchup::{LiveJournal, Part, Recording, Track};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

mod people;
pub(super) use people::link_projected_voices;

#[cfg(test)]
mod tests;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS catchup_ledger(
        kind TEXT NOT NULL, key TEXT NOT NULL, stamp TEXT NOT NULL,
        outcome TEXT NOT NULL, detail TEXT NOT NULL,
        batch_input_path TEXT, batch_input_sha256 TEXT,
        window_id TEXT REFERENCES windows(id) ON DELETE SET NULL, PRIMARY KEY(kind,key)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS catchup_ledger_recording ON catchup_ledger(window_id) WHERE kind='recording';
    CREATE TABLE IF NOT EXISTS catchup_sources(
        recording_key TEXT NOT NULL, ordinal INTEGER NOT NULL, unnumbered TEXT NOT NULL,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        PRIMARY KEY(recording_key,ordinal,unnumbered), UNIQUE(recording_key,source_id)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS catchup_journals(
        id TEXT PRIMARY KEY, digest TEXT NOT NULL, session TEXT NOT NULL, interval TEXT NOT NULL,
        first_frame INTEGER NOT NULL, end_frame INTEGER NOT NULL,
        anchor TEXT REFERENCES windows(id) ON DELETE SET NULL, created_anchor INTEGER NOT NULL DEFAULT 0,
        UNIQUE(session,interval)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS catchup_turns(
        kind TEXT NOT NULL, artifact TEXT NOT NULL, window_id TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
        slot INTEGER NOT NULL, first_frame INTEGER NOT NULL, end_frame INTEGER NOT NULL, ordinal INTEGER,
        turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE, owned INTEGER NOT NULL CHECK(owned IN (0,1)),
        PRIMARY KEY(kind,artifact,window_id,slot,first_frame,end_frame)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS catchup_turn_id ON catchup_turns(turn_id);
    CREATE INDEX IF NOT EXISTS catchup_turn_window ON catchup_turns(window_id,owned,turn_id);
    CREATE INDEX IF NOT EXISTS catchup_segment_path ON segments(path COLLATE NOCASE);
    CREATE INDEX IF NOT EXISTS catchup_transcript_turns ON turns(transcript_id,start_ms,id);
    CREATE INDEX IF NOT EXISTS catchup_voice_timed ON turns(transcript_id,source_id,start_ms,id) WHERE end_ms>start_ms;
    CREATE INDEX IF NOT EXISTS catchup_evidence_recording ON people_voice_evidence(window_id) WHERE window_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS catchup_evidence_clock ON people_voice_evidence(session,first_frame,source,end_frame);
    CREATE INDEX IF NOT EXISTS catchup_imported_live_source ON catchup_turns(window_id,ordinal) WHERE kind='live';
    CREATE INDEX IF NOT EXISTS catchup_live_frame ON catchup_turns(artifact,ordinal,first_frame,end_frame) WHERE kind='live';
    CREATE INDEX IF NOT EXISTS catchup_legacy_voice_window ON voice_samples(window_id);
";

pub(super) fn validate_schema(conn: &Connection) -> Result<()> {
    conn.prepare("SELECT l.kind,l.key,l.stamp,l.outcome,l.detail,l.window_id,l.batch_input_path,l.batch_input_sha256,s.recording_key,s.ordinal,s.unnumbered,s.source_id,
        j.id,j.digest,j.session,j.interval,j.first_frame,j.end_frame,j.anchor,j.created_anchor,t.kind,t.artifact,t.window_id,t.slot,
        t.first_frame,t.end_frame,t.ordinal,t.turn_id,t.owned
        FROM catchup_ledger l,catchup_sources s,catchup_journals j,catchup_turns t LIMIT 0")?;
    Ok(())
}

fn invalid(reason: &str) -> ArchiveError {
    ArchiveError::Invalid(reason.to_owned())
}

fn write_tx(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

fn text_path(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("The file path cannot be stored as text."))
}

fn number(frame: u64) -> Result<i64> {
    i64::try_from(frame).map_err(|_| invalid("The file size or recording time is too large."))
}

fn ms(frames: u64) -> i64 {
    (frames / 48) as i64
}

fn end_ms(frames: u64) -> i64 {
    frames.div_ceil(48) as i64
}

fn state(complete: bool) -> &'static str {
    if complete { "complete" } else { "partial" }
}

fn kind(label: &str) -> SourceKind {
    match label {
        "Microphone" => SourceKind::Microphone,
        "System audio" => SourceKind::System,
        _ => SourceKind::Unknown,
    }
}

fn mark(
    conn: &Connection,
    kind: &str,
    key: &str,
    stamp: &str,
    outcome: &str,
    detail: &str,
    window: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO catchup_ledger(kind,key,stamp,outcome,detail,window_id)
        VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(kind,key) DO UPDATE SET stamp=excluded.stamp,
        outcome=excluded.outcome, detail=excluded.detail,
        window_id=coalesce(excluded.window_id,catchup_ledger.window_id)",
        params![kind, key, stamp, outcome, detail, window],
    )?;
    Ok(())
}

fn recording_id(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT window_id FROM catchup_ledger WHERE kind='recording' AND key=?1
        AND window_id IS NOT NULL",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

fn current(
    conn: &Connection,
    kind: &str,
    key: &str,
    stamp: &str,
    outcome: &str,
    detail: &str,
) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM catchup_ledger
        WHERE kind=?1 AND key=?2 AND stamp=?3 AND outcome=?4 AND detail=?5 AND window_id IS NOT NULL)",
        params![kind,key,stamp,outcome,detail], |r| r.get(0))?)
}

impl Store {
    pub fn catchup_ledger(&self) -> Result<BTreeMap<(String, String), (String, String, String)>> {
        let mut q = self
            .conn
            .prepare("SELECT kind,key,stamp,outcome,detail FROM catchup_ledger")?;
        Ok(q.query_map([], |r| {
            Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?, r.get(4)?)))
        })?
        .collect::<rusqlite::Result<_>>()?)
    }

    pub fn catchup_mark(
        &self,
        kind: &str,
        key: &str,
        stamp: &str,
        outcome: &str,
        detail: &str,
    ) -> Result<()> {
        mark(&self.conn, kind, key, stamp, outcome, detail, None)
    }

    pub fn catchup_folders(&self) -> Result<Vec<PathBuf>> {
        let mut folders = BTreeSet::new();
        let mut q = self.conn.prepare(
            "SELECT DISTINCT folder FROM windows WHERE folder IS NOT NULL AND folder<>''",
        )?;
        for path in q.query_map([], |r| r.get::<_, String>(0))? {
            folders.insert(PathBuf::from(path?));
        }
        let mut q = self.conn.prepare(
            "SELECT DISTINCT path FROM segments s WHERE path<>'' AND NOT EXISTS(
            SELECT 1 FROM managed_media m WHERE m.segment_id=s.id)",
        )?;
        for path in q.query_map([], |r| r.get::<_, String>(0))? {
            let path = PathBuf::from(path?);
            if !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            {
                folders.insert(parent.to_owned());
            }
        }
        Ok(folders.into_iter().collect())
    }

    pub fn catchup_recording(
        &self,
        key: &str,
        stamp: &str,
        r: &Recording,
        outcome: &str,
        detail: &str,
    ) -> Result<bool> {
        let tx = write_tx(&self.conn)?;
        if current(&tx, "recording", key, stamp, outcome, detail)? {
            return Ok(false);
        }
        let existing = match recording_id(&tx, key)? {
            Some(id) => Some(id),
            None => previous_import(&tx, key, r)?,
        };
        let new = existing.is_none();
        let id = existing.unwrap_or_else(|| new_id("win"));
        let folder = text_path(&r.folder)?;
        if new {
            // The manual import API checks this hash before creating a single-file entry.
            let mut parts = r.tracks.iter().flat_map(|track| &track.parts);
            let single_hash = parts
                .next()
                .filter(|p| !p.sha256.is_empty() && parts.next().is_none())
                .map(|p| p.sha256.as_str());
            tx.execute("INSERT INTO windows(id,origin,title,started_at,ended_at,state,revision,folder,created_at,updated_at,source_hash)
                VALUES(?1,'catchup-recording',?2,?3,?4,?5,1,?6,?7,?7,?8)",
                params![id,r.title,r.started_at,r.ended_at,state(r.complete),folder,now_ms(),single_hash])?;
        } else {
            // A manual title, origin and hash belong to the original import. Its import time
            // is not the capture time. Do not replace segments just because a disk disappeared.
            tx.execute(
                "UPDATE windows SET started_at=?2,ended_at=?3,state=?4,folder=coalesce(folder,?5),
                updated_at=?6 WHERE id=?1",
                params![
                    id,
                    r.started_at,
                    r.ended_at,
                    state(r.complete),
                    folder,
                    now_ms()
                ],
            )?;
        }
        for track in &r.tracks {
            import_track(&tx, key, &id, r, track)?;
        }
        mark(&tx, "recording", key, stamp, outcome, detail, Some(&id))?;
        tx.commit()?;
        Ok(new)
    }
}

// Prefer a path over a digest: different sources (especially silent files) can share bytes.
// Hash fallback is only for the original manual single-file import. It also finds opted-in
// managed copies without ever treating their original files as managed.
fn previous_import(conn: &Connection, key: &str, r: &Recording) -> Result<Option<String>> {
    let mut paths = conn.prepare_cached("SELECT s.window_id FROM segments s JOIN windows w ON w.id=s.window_id
        WHERE s.path=?1 COLLATE NOCASE AND (s.sha256=?3 OR s.sha256='' OR ?3='') AND NOT EXISTS(
        SELECT 1 FROM catchup_ledger l WHERE l.kind='recording' AND l.window_id=w.id AND l.key<>?2) ORDER BY w.id LIMIT 1")?;
    for part in r.tracks.iter().flat_map(|t| &t.parts) {
        if let Some(id) = paths
            .query_row(
                params![text_path(&part.file.path)?, key, part.sha256],
                |row| row.get(0),
            )
            .optional()?
        {
            return Ok(Some(id));
        }
    }
    let mut hashes = conn.prepare_cached("SELECT w.id FROM windows w WHERE w.origin='import' AND w.source_hash=?1
        AND NOT EXISTS(SELECT 1 FROM catchup_ledger l WHERE l.kind='recording' AND l.window_id=w.id AND l.key<>?2)
        ORDER BY w.id LIMIT 1")?;
    for part in r
        .tracks
        .iter()
        .flat_map(|t| &t.parts)
        .filter(|p| !p.sha256.is_empty())
    {
        if let Some(id) = hashes
            .query_row(params![part.sha256, key], |row| row.get(0))
            .optional()?
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn source_tag(t: &Track) -> &str {
    if t.ordinal.is_none() { &t.label } else { "" }
}

fn known_source(conn: &Connection, key: &str, ordinal: i64, tag: &str) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT source_id FROM catchup_sources WHERE recording_key=?1 AND ordinal=?2 AND unnumbered=?3",
        params![key,ordinal,tag], |r| r.get(0)).optional()?)
}

fn manual_source(
    conn: &Connection,
    key: &str,
    window: &str,
    track: &Track,
) -> Result<Option<String>> {
    let mut q = conn.prepare_cached("SELECT a.source_id FROM segments a JOIN windows w ON w.id=a.window_id
        WHERE a.window_id=?1 AND (a.path=?2 COLLATE NOCASE OR (w.origin='import' AND ?3<>'' AND w.source_hash=?3 AND a.sha256=?3))
        AND NOT EXISTS(SELECT 1 FROM catchup_sources cs WHERE cs.recording_key=?4 AND cs.source_id=a.source_id)
        ORDER BY (a.path=?2 COLLATE NOCASE) DESC,a.seq,a.id LIMIT 1")?;
    for p in &track.parts {
        if let Some(id) = q
            .query_row(
                params![window, text_path(&p.file.path)?, p.sha256, key],
                |r| r.get(0),
            )
            .optional()?
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn upsert_source(
    conn: &Connection,
    id: &str,
    window: &str,
    label: &str,
    coverage: &str,
    started_at: i64,
    ended_at: i64,
    gap_ms: i64,
    error: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO sources(id,window_id,kind,display_name,state,started_at,ended_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(id) DO UPDATE SET
        state=excluded.state,started_at=excluded.started_at,ended_at=excluded.ended_at",
        params![
            id,
            window,
            kind(label).as_str(),
            label,
            coverage,
            started_at,
            ended_at
        ],
    )?;
    conn.execute("INSERT INTO coverage(window_id,source_id,state,started_at,ended_at,gap_ms,error)
        VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(window_id,source_id) DO UPDATE SET state=excluded.state,
        started_at=excluded.started_at,ended_at=excluded.ended_at,gap_ms=excluded.gap_ms,error=excluded.error",
        params![window,id,coverage,started_at,ended_at,gap_ms,error])?;
    Ok(())
}

fn mapped_start(r: &Recording, offset: u64) -> Option<u64> {
    // The timeline writer advances saved monotonically across retained spans. A
    // long recording which skips silence can have thousands of such boundaries.
    let i = r
        .spans
        .partition_point(|span| span.saved <= offset)
        .checked_sub(1)?;
    let s = &r.spans[i];
    let delta = offset - s.saved;
    (delta < s.end.saturating_sub(s.first)).then(|| s.first + delta)
}

fn import_track(
    conn: &Connection,
    key: &str,
    window: &str,
    r: &Recording,
    track: &Track,
) -> Result<()> {
    let ordinal = track.ordinal.map(i64::from).unwrap_or(-1);
    let tag = source_tag(track);
    let known = known_source(conn, key, ordinal, tag)?;
    let new_mapping = known.is_none();
    let id = match known {
        Some(id) => id,
        None => manual_source(conn, key, window, track)?.unwrap_or_else(|| new_id("src")),
    };
    let complete =
        r.complete && !track.uncertain && track.gap_frames == 0 && !track.parts.is_empty();
    // The source existed on the recording clock even through gaps or a pause. A loose
    // sequence missing its initial part, however, starts at the first known part.
    let start = track
        .parts
        .iter()
        .map(|p| p.saved_start)
        .min()
        .filter(|n| *n != 0)
        .map(|n| ms(mapped_start(r, n).map_or(n, |f| f.saturating_sub(r.first))))
        .unwrap_or(0);
    upsert_source(
        conn,
        &id,
        window,
        &track.label,
        state(complete),
        r.started_at.saturating_add(start),
        r.ended_at,
        end_ms(track.gap_frames),
        track.uncertain.then_some("Source timing is uncertain."),
    )?;
    if new_mapping {
        conn.execute("INSERT INTO catchup_sources(recording_key,ordinal,unnumbered,source_id) VALUES(?1,?2,?3,?4)",
            params![key,ordinal,tag,id])?;
    }
    // import_file assigns seq=0 even if the manually selected file was a later part.
    // Reserve its real position before inserting an earlier part into the same source.
    let original: Option<(String, String, String)> = conn
        .query_row(
            "SELECT a.id,a.path,a.sha256 FROM segments a JOIN windows w ON w.id=a.window_id
         WHERE a.window_id=?1 AND a.source_id=?2 AND w.origin='import' AND w.source_hash=a.sha256
         ORDER BY a.rowid LIMIT 1",
            params![window, id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let manual = original.as_ref().and_then(|(sid, path, hash)| {
        track
            .parts
            .iter()
            .find(|p| p.file.path == Path::new(path))
            .or_else(|| {
                track
                    .parts
                    .iter()
                    .find(|p| !hash.is_empty() && p.sha256 == *hash)
            })
            .map(|p| (sid.as_str(), p.seq))
    });
    if let Some((sid, seq)) = manual {
        conn.execute(
            "UPDATE segments SET seq=?2 WHERE id=?1 AND seq<>?2 AND NOT EXISTS(
            SELECT 1 FROM segments WHERE window_id=?3 AND source_id=?4 AND seq=?2)",
            params![sid, seq, window, id],
        )?;
    }
    for p in &track.parts {
        let manual_id = manual.filter(|(_, seq)| *seq == p.seq).map(|(sid, _)| sid);
        import_part(conn, window, &id, r, p, manual_id)?;
    }
    Ok(())
}

fn import_part(
    conn: &Connection,
    window: &str,
    source: &str,
    r: &Recording,
    p: &Part,
    manual: Option<&str>,
) -> Result<()> {
    let path = text_path(&p.file.path)?;
    let start =
        ms(mapped_start(r, p.saved_start).map_or(p.saved_start, |f| f.saturating_sub(r.first)));
    let duration = end_ms(p.frames);
    let mut q = conn.prepare_cached(
        "SELECT id FROM segments WHERE path=?1 COLLATE NOCASE AND window_id=?2
        AND source_id=?3 ORDER BY seq LIMIT 1",
    )?;
    let found: Option<String> = q
        .query_row(params![path, window, source], |r| r.get(0))
        .optional()?;
    if let Some(id) = manual.or(found.as_deref()) {
        conn.execute(
            "UPDATE segments SET start_ms=?2,duration_ms=?3 WHERE id=?1",
            params![id, start, duration],
        )?;
        // A retained managed copy has its own physical identity and receipt. Never rewrite
        // either because the discovered original now lives somewhere else.
        if manual.is_none() {
            conn.execute("UPDATE segments SET bytes=?2,sha256=?3,state='complete' WHERE id=?1 AND NOT EXISTS(
                SELECT 1 FROM managed_media WHERE segment_id=?1)",params![id,number(p.file.bytes)?,p.sha256])?;
        }
    } else {
        conn.execute("INSERT INTO segments(id,window_id,source_id,seq,path,start_ms,duration_ms,bytes,sha256,state,created_at)
            VALUES(?1,?2,?3,CASE WHEN EXISTS(SELECT 1 FROM segments WHERE window_id=?2 AND source_id=?3 AND seq=?4)
              THEN (SELECT max(seq)+1 FROM segments WHERE window_id=?2 AND source_id=?3) ELSE ?4 END,
              ?5,?6,?7,?8,?9,'complete',?10)",
            params![new_id("seg"),window,source,p.seq,path,start,duration,number(p.file.bytes)?,p.sha256,p.file.unix_ms()])?;
    }
    Ok(())
}

// A saved journal can refer to several recordings, whereas archive-live's People tables
// have one recording per journal. Preserve that original anchor (including human decisions)
// and also store each active piece's actual window/source and original capture clock:
// catchup_journals.id = catchup_turns.artifact for kind='live'. slot is the sealed passage
// index. Batch slots are cue indices; their artifact is the caller's batch key.
struct Piece<'a> {
    slot: usize,
    ordinal: Option<i64>,
    first: u64,
    end: u64,
    source: Option<Rc<str>>,
    start_ms: i64,
    end_ms: i64,
    text: &'a str,
}

type Projection<'a> = BTreeMap<String, Vec<Piece<'a>>>;

// Same length-prefixed FNV-1a-128 used by archive-live (in the transcribe binary).
fn stable_id(prefix: &str, parts: &[&str]) -> String {
    let mut hash = 0x6c62272e07bb014262b821756295c58du128;
    for part in std::iter::once(&prefix).chain(parts) {
        for b in (part.len() as u64)
            .to_le_bytes()
            .into_iter()
            .chain(part.bytes())
        {
            hash = (hash ^ u128::from(b)).wrapping_mul(0x0000000001000000000000000000013b);
        }
    }
    format!("{prefix}_{hash:032x}")
}

fn bind_piece(
    conn: &Connection,
    kind: &str,
    artifact: &str,
    window: &str,
    p: &Piece<'_>,
    id: &str,
    owned: bool,
) -> Result<()> {
    conn.execute("INSERT INTO catchup_turns(kind,artifact,window_id,slot,first_frame,end_frame,ordinal,turn_id,owned)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![kind,artifact,window,p.slot as i64,number(p.first)?,
        number(p.end)?,p.ordinal,id,owned])?;
    Ok(())
}

// Existing retrieval, notes and search use the latest transcript revision. Build a
// cumulative revision when replacing passages or adopting a manual transcript. Append
// to that aggregate when only new passages arrive: other turn IDs, citations and FTS
// rows remain intact, and importing N sibling files doesn't write N copies of each turn.
fn reconcile(
    store: &Store,
    conn: &Connection,
    kind: &str,
    artifact: &str,
    window: &str,
    pieces: &[Piece<'_>],
) -> Result<bool> {
    #[derive(Clone, Copy)]
    enum Pick {
        Prior(usize),
        New(usize),
    }

    let latest = store.latest_transcript(window)?;
    let old = latest.as_ref().map_or(&[][..], |t| t.turns.as_slice());
    let mut by_value = HashMap::with_capacity(old.len() + pieces.len());
    for (i, t) in old.iter().enumerate() {
        by_value
            .entry((
                t.source_id.as_deref(),
                t.start_ms,
                t.end_ms,
                t.text.as_str(),
            ))
            .or_insert(Pick::Prior(i));
    }
    let mut pending = Vec::new();
    let mut picks = Vec::with_capacity(pieces.len());
    let mut kept = HashSet::new();
    for (n, p) in pieces.iter().enumerate() {
        let pick = *by_value
            .entry((p.source.as_deref(), p.start_ms, p.end_ms, p.text))
            .or_insert_with(|| {
                pending.push(n);
                Pick::New(pending.len() - 1)
            });
        if let Pick::Prior(i) = pick {
            kept.insert(old[i].id.as_str());
        }
        picks.push(pick);
    }
    let mut q = conn.prepare_cached("SELECT DISTINCT t.turn_id FROM catchup_turns t
        WHERE t.kind=?1 AND t.artifact=?2 AND t.window_id=?3 AND t.owned AND NOT EXISTS(
          SELECT 1 FROM catchup_turns other WHERE other.turn_id=t.turn_id AND (other.kind<>?1 OR other.artifact<>?2))
          AND NOT EXISTS(SELECT 1 FROM turns WHERE id=t.turn_id AND person_id IS NOT NULL)
          AND NOT EXISTS(SELECT 1 FROM note_sources WHERE turn_id=t.turn_id)
          AND NOT EXISTS(SELECT 1 FROM note_citation_history WHERE turn_id=t.turn_id)
          AND NOT EXISTS(SELECT 1 FROM voice_samples WHERE turn_id=t.turn_id)
          AND NOT EXISTS(SELECT 1 FROM match_suggestions WHERE turn_id=t.turn_id)
          AND NOT EXISTS(SELECT 1 FROM people_voice_assignments WHERE turn_id=t.turn_id)
          AND NOT EXISTS(SELECT 1 FROM people_voice_passages WHERE turn_id=t.turn_id)")?;
    let obsolete = q
        .query_map(params![kind, artifact, window], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let retire = |t: &Turn| obsolete.contains(&t.id) && !kept.contains(t.id.as_str());
    let removed = old.iter().any(retire);
    let changed = removed || !pending.is_empty();
    let mut q = conn.prepare_cached(
        "SELECT DISTINCT turn_id FROM catchup_turns WHERE window_id=?1 AND owned",
    )?;
    let owned = q
        .query_map([window], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let mut replaced: HashMap<&str, String> = HashMap::new();
    let mut added = Vec::with_capacity(pending.len());
    if changed
        && !removed
        && let Some(tr) = latest.as_ref().filter(|tr| tr.engine == "catchup")
    {
        let now = now_ms();
        let mut turn = conn.prepare_cached("INSERT INTO turns(id,transcript_id,window_id,source_id,start_ms,end_ms,text,created_at)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?;
        let mut fts =
            conn.prepare_cached("INSERT INTO turns_fts(text,turn_id,window_id) VALUES(?1,?2,?3)")?;
        for &n in &pending {
            let p = &pieces[n];
            let id = new_id("turn");
            turn.execute(params![
                id,
                tr.id,
                window,
                p.source.as_deref(),
                p.start_ms,
                p.end_ms,
                p.text,
                now
            ])?;
            fts.execute(params![p.text, id, window])?;
            added.push(id);
        }
        conn.execute(
            "INSERT INTO outbox(topic,payload,created_at) VALUES('transcript.changed',?1,?2)",
            params![window, now],
        )?;
    } else if changed {
        let preserved: Vec<_> = old.iter().filter(|t| !retire(t)).collect();
        let mut rows = Vec::with_capacity(preserved.len() + pending.len());
        rows.extend(preserved.iter().map(|t| NewTurn {
            source_id: t.source_id.as_deref(),
            start_ms: t.start_ms,
            end_ms: t.end_ms,
            text: &t.text,
            confidence: t.confidence,
            person_id: t.person_id.as_deref(),
        }));
        rows.extend(pending.iter().map(|&n| {
            let p = &pieces[n];
            NewTurn {
                source_id: p.source.as_deref(),
                start_ms: p.start_ms,
                end_ms: p.end_ms,
                text: p.text,
                confidence: None,
                person_id: None,
            }
        }));
        let tr = Store::write_transcript(conn, window, "catchup", None, "ready", &rows)?;
        let mut ids = tr.turns.into_iter().map(|t| t.id);
        for (prior, id) in preserved.into_iter().zip(ids.by_ref()) {
            conn.execute(
                "UPDATE catchup_turns SET turn_id=?2 WHERE turn_id=?1",
                params![prior.id, id],
            )?;
            replaced.insert(prior.id.as_str(), id);
        }
        if let Some(previous) = latest.as_ref().filter(|_| !replaced.is_empty()) {
            people::carry_replay_links(conn, window, &previous.id, &replaced)?;
        }
        added.extend(ids);
    }
    conn.execute(
        "DELETE FROM catchup_turns WHERE kind=?1 AND artifact=?2 AND window_id=?3",
        params![kind, artifact, window],
    )?;
    for (p, pick) in pieces.iter().zip(picks) {
        let (id, ours) = match pick {
            Pick::Prior(i) => {
                let id = &old[i].id;
                (
                    replaced.get(id.as_str()).unwrap_or(id).as_str(),
                    owned.contains(id),
                )
            }
            Pick::New(i) => (added[i].as_str(), true),
        };
        bind_piece(conn, kind, artifact, window, p, id, ours)?;
    }
    Ok(changed)
}

fn reconcile_all(
    store: &Store,
    conn: &Connection,
    kind: &str,
    artifact: &str,
    mut plan: Projection<'_>,
) -> Result<bool> {
    let mut q = conn.prepare_cached(
        "SELECT DISTINCT window_id FROM catchup_turns WHERE kind=?1 AND artifact=?2",
    )?;
    for id in q.query_map(params![kind, artifact], |r| r.get::<_, String>(0))? {
        plan.entry(id?).or_default();
    }
    let mut changed = false;
    for (window, pieces) in plan {
        changed |= reconcile(store, conn, kind, artifact, &window, &pieces)?;
    }
    Ok(changed)
}

struct Route<'a> {
    key: &'a str,
    r: &'a Recording,
    window: String,
    ranges: Vec<(u64, u64)>,
    sources: HashMap<usize, Option<Rc<str>>>,
}

fn unite(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut n = 0;
    for i in 0..ranges.len() {
        let (a, b) = ranges[i];
        if n != 0 && a <= ranges[n - 1].1 {
            ranges[n - 1].1 = b.max(ranges[n - 1].1);
        } else {
            ranges[n] = (a, b);
            n += 1;
        }
    }
    ranges.truncate(n);
    ranges
}

fn recording_binding(conn: &Connection, key: &str) -> Result<(String, String)> {
    conn.query_row("SELECT window_id,stamp FROM catchup_ledger WHERE kind='recording' AND key=?1 AND window_id IS NOT NULL",
        [key], |r| Ok((r.get(0)?,r.get(1)?))).optional()?
        .ok_or_else(|| invalid("The matching recording is not in the library yet."))
}

fn hash_field(hash: &mut Sha256, field: &str) {
    hash.update((field.len() as u64).to_le_bytes());
    hash.update(field.as_bytes());
}

fn prepare_routes<'a>(
    conn: &Connection,
    j: &LiveJournal,
    matches: &[(&'a str, &'a Recording)],
) -> Result<(Vec<Route<'a>>, String)> {
    let mut selected = BTreeMap::new();
    for &(key, r) in matches {
        if r.session != j.session {
            continue;
        }
        let ranges: Vec<_> = r
            .overlaps
            .iter()
            .filter(|o| o.interval == j.interval)
            .filter_map(|o| {
                let lo = r.first.max(j.first).max(o.first);
                let hi = r.end.min(j.end).min(o.end);
                (lo < hi).then_some((lo, hi))
            })
            .collect();
        if !ranges.is_empty() {
            selected.insert(key, (r, unite(ranges)));
        }
    }
    let mut hash = Sha256::new();
    hash_field(&mut hash, &j.id);
    hash_field(&mut hash, &j.digest);
    let mut routes = Vec::with_capacity(selected.len());
    for (key, (r, ranges)) in selected {
        let (window, stamp) = recording_binding(conn, key)?;
        hash_field(&mut hash, key);
        hash_field(&mut hash, &window);
        hash_field(&mut hash, &stamp);
        for &(a, b) in &ranges {
            hash.update(a.to_le_bytes());
            hash.update(b.to_le_bytes());
        }
        routes.push(Route {
            key,
            r,
            window,
            ranges,
            sources: HashMap::new(),
        });
    }
    Ok((routes, format!("{:x}", hash.finalize())))
}

impl Route<'_> {
    fn source(
        &mut self,
        conn: &Connection,
        ordinal: usize,
        label: &str,
    ) -> Result<Option<Rc<str>>> {
        if let Some(id) = self.sources.get(&ordinal) {
            return Ok(id.clone());
        }
        // Combined audio is not a separate source for anyone speaking. Keep the exact
        // journal ordinal as provenance, but don't claim a source that wasn't recorded.
        let id = if self
            .r
            .tracks
            .iter()
            .any(|t| t.ordinal.map(usize::from) == Some(ordinal) && t.label == label)
        {
            known_source(conn, self.key, ordinal as i64, "")?.map(Rc::<str>::from)
        } else {
            None
        };
        self.sources.insert(ordinal, id.clone());
        Ok(id)
    }
}

fn live_piece<'a>(
    j: &'a LiveJournal,
    slot: usize,
    source: Option<Rc<str>>,
    first: u64,
    end: u64,
    origin: u64,
) -> Piece<'a> {
    Piece {
        slot,
        ordinal: Some(j.turns[slot].ordinal as i64),
        first,
        end,
        source,
        start_ms: ms(first - origin),
        end_ms: end_ms(end - origin),
        text: &j.turns[slot].text,
    }
}

fn journal_sources(j: &LiveJournal) -> Vec<Rc<str>> {
    (0..j.labels.len())
        .map(|i| Rc::<str>::from(stable_id("src", &[&j.id, &i.to_string()])))
        .collect()
}

fn standalone_live(
    conn: &Connection,
    j: &LiveJournal,
    ids: &[Rc<str>],
    existing: bool,
) -> Result<()> {
    let started = j.ended_at.saturating_sub(end_ms(j.end - j.first));
    let mut speech = vec![false; ids.len()];
    let mut rows = Vec::with_capacity(j.turns.len());
    let mut frames = Vec::with_capacity(j.turns.len());
    for t in &j.turns {
        let src = ids
            .get(t.ordinal)
            .ok_or_else(|| invalid("The transcript names an unknown source."))?;
        speech[t.ordinal] = true;
        rows.push(NewTurn {
            source_id: Some(src.as_ref()),
            start_ms: ms(t.first - j.first),
            end_ms: end_ms(t.end - j.first),
            text: &t.text,
            confidence: None,
            person_id: None,
        });
        frames.push((t.first, t.end));
    }
    let sources: Vec<_> = j
        .labels
        .iter()
        .enumerate()
        .map(|(i, label)| LiveIndexSource {
            id: ids[i].as_ref(),
            label,
            kind: kind(label),
            coverage: if !j.complete {
                CoverageState::Partial
            } else if speech[i] {
                CoverageState::Complete
            } else {
                CoverageState::Silent
            },
            gap_ms: 0,
        })
        .collect();
    let window = LiveIndexWindow {
        id: &j.id,
        digest: &j.digest,
        title: "Live transcript",
        started_at: started,
        ended_at: j.ended_at,
        complete: j.complete,
        sources: &sources,
        turns: &rows,
    };
    let provenance = LiveIndexProvenance {
        session: &j.session,
        interval: &j.interval,
        origin: j.first,
        cutoff: j.end,
        turn_frames: &frames,
    };
    let originals: Vec<String> = if !existing {
        conn.execute("INSERT INTO windows(id,origin,title,started_at,ended_at,state,revision,source_hash,created_at,updated_at)
            VALUES(?1,'live-index',?2,?3,?4,?5,1,?6,?7,?7)",params![j.id,window.title,started,j.ended_at,state(j.complete),j.digest,now_ms()])?;
        for s in &sources {
            upsert_source(
                conn,
                s.id,
                &j.id,
                s.label,
                s.coverage.as_str(),
                started,
                j.ended_at,
                0,
                None,
            )?;
        }
        let tr =
            Store::write_transcript(conn, &j.id, "live-index", None, state(j.complete), &rows)?;
        voices::record_live_index(conn, &window, &provenance, Some(&tr.turns))?;
        tr.turns.into_iter().map(|t| t.id).collect()
    } else {
        // Only adopt the immutable archive-live revision. A later manual revision, note
        // or attribution is not evidence that a passage belongs to this journal.
        let mut q = conn.prepare("SELECT t.id,t.source_id,t.start_ms,t.end_ms,t.text FROM turns t JOIN transcripts tr ON tr.id=t.transcript_id
            WHERE t.window_id=?1 AND tr.window_id=?1 AND tr.engine='live-index' AND tr.revision=1 ORDER BY t.rowid")?;
        let mut stored = q.query([&j.id])?;
        let mut ids = Vec::with_capacity(rows.len());
        for t in &rows {
            let row = stored
                .next()?
                .ok_or_else(|| invalid("The previously imported journal is missing a passage."))?;
            if row.get_ref(1)?.as_str().ok() != t.source_id
                || row.get::<_, i64>(2)? != t.start_ms
                || row.get::<_, i64>(3)? != t.end_ms
                || row.get_ref(4)?.as_str().ok() != Some(t.text)
            {
                return Err(invalid(
                    "The previously imported transcript differs from this journal.",
                ));
            }
            ids.push(row.get(0)?);
        }
        if stored.next()?.is_some() {
            return Err(invalid(
                "The previously imported transcript has extra passages.",
            ));
        }
        ids
    };
    for (slot, (id, t)) in originals.iter().zip(&j.turns).enumerate() {
        bind_piece(
            conn,
            "live",
            &j.id,
            &j.id,
            &live_piece(
                j,
                slot,
                Some(Rc::clone(&ids[t.ordinal])),
                t.first,
                t.end,
                j.first,
            ),
            id,
            true,
        )?;
    }
    conn.execute(
        "UPDATE catchup_journals SET anchor=?1,created_anchor=?2 WHERE id=?1",
        params![j.id, !existing],
    )?;
    Ok(())
}

// Both importers use the sealed journal ID and full digest. A v2 archive-live
// import lives in windows; a v3 catch-up projection need not own a window.
pub(super) struct JournalState {
    pub standalone: bool,
    pub projected: Option<Option<String>>,
}

pub(super) fn journal_state(
    conn: &Connection,
    id: &str,
    digest: &str,
    v3: bool,
) -> Result<JournalState> {
    let standalone: Option<bool> = conn
        .query_row(
            "SELECT origin='live-index' AND source_hash IS ?2 FROM windows WHERE id=?1",
            params![id, digest],
            |r| r.get(0),
        )
        .optional()?;
    let projected: Option<(bool, Option<String>)> = if v3 {
        conn.query_row("SELECT digest=?2,coalesce(anchor,(SELECT window_id FROM catchup_turns
            WHERE kind='live' AND artifact=?1 ORDER BY window_id LIMIT 1)) FROM catchup_journals WHERE id=?1",
            params![id,digest], |r| Ok((r.get(0)?,r.get(1)?))).optional()?
    } else {
        None
    };
    if standalone == Some(false) || projected.as_ref().is_some_and(|(same, _)| !same) {
        return Err(invalid(
            "This interval already has a different journal. No records were changed.",
        ));
    }
    Ok(JournalState {
        standalone: standalone.is_some(),
        projected: projected.map(|(_, w)| w),
    })
}

impl Store {
    pub fn catchup_recording_id(&self, key: &str) -> Result<Option<String>> {
        recording_id(&self.conn, key)
    }

    pub fn catchup_live(
        &self,
        key: &str,
        stamp: &str,
        j: &LiveJournal,
        matches: &[(&str, &Recording)],
    ) -> Result<bool> {
        let tx = write_tx(&self.conn)?;
        let (mut routes, layout) = prepare_routes(&tx, j, matches)?;
        let saved = journal_state(&tx, &j.id, &j.digest, true)?;
        let adopt =
            saved.standalone && saved.projected.as_ref().and_then(Option::as_deref) != Some(&j.id);
        if !adopt && current(&tx, "live", key, stamp, "added", &layout)? {
            return Ok(false);
        }
        if j.end < j.first {
            return Err(invalid("The transcript has reversed recording times."));
        }
        if saved.projected.is_none() {
            tx.execute("INSERT INTO catchup_journals(id,digest,session,interval,first_frame,end_frame) VALUES(?1,?2,?3,?4,?5,?6)",
                params![j.id,j.digest,j.session,j.interval,number(j.first)?,number(j.end)?])?;
        }
        let ids = journal_sources(j);
        let mut plan = Projection::new();
        for (slot, t) in j.turns.iter().enumerate() {
            if t.first < j.first || t.end < t.first || t.end > j.end || t.ordinal >= ids.len() {
                return Err(invalid(
                    "A passage is outside its recording or names an unknown source.",
                ));
            }
            let mut covered = Vec::new();
            for route in &mut routes {
                let mut clips = Vec::new();
                for &(a, b) in &route.ranges {
                    let (lo, hi) = (a.max(t.first), b.min(t.end));
                    if lo < hi || (lo == hi && t.first == t.end && a <= lo && lo < b) {
                        clips.push((lo, hi));
                    }
                }
                if clips.is_empty() {
                    continue;
                }
                let source = route.source(&tx, t.ordinal, &j.labels[t.ordinal])?;
                let lines = plan.entry(route.window.clone()).or_default();
                for (lo, hi) in clips {
                    lines.push(live_piece(j, slot, source.clone(), lo, hi, route.r.first));
                    covered.push((lo, hi));
                }
            }
            let no_hit = covered.is_empty();
            let mut cursor = t.first;
            let mut residual = |lo, hi| {
                plan.entry(j.id.clone()).or_default().push(live_piece(
                    j,
                    slot,
                    Some(Rc::clone(&ids[t.ordinal])),
                    lo,
                    hi,
                    j.first,
                ))
            };
            for (lo, hi) in unite(covered) {
                if cursor < lo {
                    residual(cursor, lo);
                }
                cursor = hi;
            }
            if cursor < t.end || (no_hit && t.first == t.end) {
                residual(cursor, t.end);
            }
        }
        let needs_anchor = routes.is_empty() || plan.contains_key(&j.id);
        let created = needs_anchor && !saved.standalone;
        if created || adopt {
            standalone_live(&tx, j, &ids, saved.standalone)?;
        }
        let changed = reconcile_all(self, &tx, "live", &j.id, plan)?;
        if !needs_anchor && saved.standalone {
            prune_shell(&tx, &j.id, ids.len())?;
        }
        let fallback = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM catchup_ledger WHERE kind='batch' AND key=?1
            AND (window_id IS NOT NULL OR outcome IN ('added','superseded')))",
            [key],
            |row| row.get::<_, bool>(0),
        )?;
        if fallback {
            reconcile_all(self, &tx, "batch", key, Projection::new())?;
            prune_shell(&tx, &stable_id("batch", &[key]), 1)?;
            tx.execute(
                "UPDATE catchup_ledger SET outcome='superseded' WHERE kind='batch' AND key=?1",
                [key],
            )?;
        }
        let routed;
        let window = if needs_anchor
            || (saved.standalone
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM windows WHERE id=?1)",
                    [&j.id],
                    |r| r.get::<_, bool>(0),
                )?) {
            &j.id
        } else {
            // The earliest overlapping recording may contain only silence. Return a
            // window containing an actual passage whenever the journal has one.
            routed = tx.query_row("SELECT window_id FROM catchup_turns WHERE kind='live' AND artifact=?1 ORDER BY window_id LIMIT 1",
                [&j.id],|r| r.get::<_,String>(0)).optional()?;
            routed.as_ref().unwrap_or(&routes[0].window)
        };
        tx.execute(
            "UPDATE catchup_journals SET anchor=?2 WHERE id=?1 AND anchor IS NOT ?2",
            params![j.id, window],
        )?;
        mark(&tx, "live", key, stamp, "added", &layout, Some(window))?;
        tx.commit()?;
        Ok(saved.projected.is_none() && !saved.standalone && !fallback && (created || changed))
    }
}

// For the end of a positive range, use the preceding saved span. At the exact
// join across a pause the *start* of the next cue uses the following span.
fn batch_bounds(r: &Recording, p: &Part, a: u64, b: u64) -> Option<(u64, u64)> {
    // Sub-millisecond audio endings may round up in the transcript writer.
    if b.div_ceil(48) > p.frames.div_ceil(48) {
        return None;
    }
    let start = p.saved_start.checked_add(a.min(p.frames))?;
    let end = p.saved_start.checked_add(b.min(p.frames))?;
    if r.spans.is_empty() {
        return Some((r.first.checked_add(start)?, r.first.checked_add(end)?));
    }
    let preceding = |at: u64| {
        let frame = mapped_start(r, at.checked_sub(1)?)?;
        frame.checked_add(1)
    };
    if start == end {
        let f = mapped_start(r, start).or_else(|| preceding(start))?;
        return Some((f, f));
    }
    Some((mapped_start(r, start)?, preceding(end)?))
}

// Once every passage moved, remove a generated transcript-only shell, not the user's
// recording. Keep it if it has manual work, a citation (including historical ones),
// a job, any audio, a People decision, or a name the user chose to keep.
fn prune_shell(conn: &Connection, window: &str, source_count: usize) -> Result<()> {
    let can_remove = conn.query_row("SELECT EXISTS(SELECT 1 FROM windows w
        JOIN recording_topic_state s ON s.window_id=w.id WHERE w.id=?1 AND s.title_source<>'user'
        AND w.origin IN ('catchup-batch','live-index')
        AND (SELECT count(*) FROM sources WHERE window_id=w.id)=?2
        AND NOT EXISTS(SELECT 1 FROM segments WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM catchup_turns WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM transcripts WHERE window_id=w.id AND engine NOT IN ('live-index','catchup'))
        AND NOT EXISTS(SELECT 1 FROM turns WHERE window_id=w.id AND (person_id IS NOT NULL OR transcript_id=(
            SELECT id FROM transcripts WHERE window_id=w.id ORDER BY revision DESC LIMIT 1)))
        AND NOT EXISTS(SELECT 1 FROM note_sources WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM note_citation_history WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM voice_samples WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM match_suggestions WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM people_voice_evidence WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM people_voice_passages p JOIN turns t ON t.id=p.turn_id WHERE t.window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM people_voice_assignments a JOIN turns t ON t.id=a.turn_id WHERE t.window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM window_events WHERE window_id=w.id)
        AND NOT EXISTS(SELECT 1 FROM jobs WHERE window_id=w.id OR CASE WHEN json_valid(payload)
            THEN json_extract(payload,'$.window_id')=w.id ELSE 0 END))",
        params![window,source_count as i64], |r| r.get::<_,bool>(0))?;
    if can_remove {
        conn.execute("DELETE FROM turns_fts WHERE window_id=?1", [window])?;
        conn.execute("DELETE FROM windows WHERE id=?1", [window])?;
    }
    Ok(())
}

impl Store {
    pub fn catchup_batch(
        &self,
        key: &str,
        stamp: &str,
        path: &Path,
        at: i64,
        matched: Option<(&str, &Recording, &Path)>,
        cues: &[(i64, i64, String)],
    ) -> Result<bool> {
        self.catchup_batch_range(
            key,
            stamp,
            path,
            at,
            matched.map(|(k, r, p)| (k, r, p, None)),
            cues,
        )
    }

    pub(crate) fn catchup_batch_range(
        &self,
        key: &str,
        stamp: &str,
        path: &Path,
        at: i64,
        matched: Option<(&str, &Recording, &Path, Option<(u64, u64)>)>,
        cues: &[(i64, i64, String)],
    ) -> Result<bool> {
        let tx = write_tx(&self.conn)?;
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("txt")) &&
            tx.query_row("SELECT EXISTS(SELECT 1 FROM catchup_ledger WHERE kind='live' AND key=?1 AND outcome='added')",
                [key], |row| row.get::<_,bool>(0))? {
            mark(&tx,"batch",key,stamp,"superseded","",None)?;
            tx.commit()?;
            return Ok(false);
        }
        let standalone = stable_id("batch", &[key]);
        let known = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM catchup_ledger WHERE kind='batch' AND key=?1
            AND (window_id IS NOT NULL OR outcome IN ('added','superseded')))",
            [key],
            |row| row.get::<_, bool>(0),
        )?;
        let source = Rc::<str>::from(stable_id("src", &[&standalone, "0"]));
        let mut hash = Sha256::new();
        let target = if let Some((rk, r, media, _)) = matched {
            let (window, record_stamp) = recording_binding(&tx, rk)?;
            let (t, p) = r
                .tracks
                .iter()
                .find_map(|t| {
                    t.parts
                        .iter()
                        .find(|p| p.file.path == media)
                        .map(|p| (t, p))
                })
                .ok_or_else(|| {
                    invalid("The matched audio file does not belong to this recording.")
                })?;
            let ordinal = t.ordinal.map(i64::from).unwrap_or(-1);
            let id = known_source(&tx, rk, ordinal, source_tag(t))?
                .ok_or_else(|| invalid("The matched audio source is not in the library."))?;
            for value in [
                rk,
                window.as_str(),
                record_stamp.as_str(),
                text_path(media)?,
            ] {
                hash_field(&mut hash, value);
            }
            Some((r, p, window, Rc::<str>::from(id), ordinal))
        } else {
            None
        };
        let layout = format!("{:x}", hash.finalize());
        if current(&tx, "batch", key, stamp, "added", &layout)? {
            return Ok(false);
        }
        if cues.is_empty() {
            return Err(invalid("The transcript contains no passages."));
        }
        let mut plan = Projection::new();
        for (slot, (a, b, text)) in cues.iter().enumerate() {
            let frame = |n: i64| {
                u64::try_from(n)
                    .ok()
                    .and_then(|n| n.checked_mul(48))
                    .ok_or_else(|| invalid("A transcript passage has an unsupported time."))
            };
            if b < a {
                return Err(invalid("A transcript passage has reversed times."));
            }
            let (lo, hi) = (frame(*a)?, frame(*b)?);
            // Individual chunk responses are relative to their 16 kHz upload, not to the
            // original input. Keep file-relative cues on the shell if a range cannot map.
            let bounds = match matched.and_then(|(_, _, _, chunk)| chunk) {
                Some((offset, frames)) => offset.checked_mul(3).and_then(|start| {
                    let length = frames.checked_mul(3)?;
                    (hi.div_ceil(48) <= length.div_ceil(48)).then_some(())?;
                    Some((
                        start.checked_add(lo.min(length))?,
                        start.checked_add(hi.min(length))?,
                    ))
                }),
                None => Some((lo, hi)),
            };
            if let Some((r, p, window, src, ordinal)) = &target
                && let Some((first, end)) = bounds.and_then(|(a, b)| batch_bounds(r, p, a, b))
            {
                plan.entry(window.clone()).or_default().push(Piece {
                    slot,
                    ordinal: Some(*ordinal),
                    first,
                    end,
                    source: Some(Rc::clone(src)),
                    start_ms: ms(first - r.first),
                    end_ms: if first == end {
                        ms(first - r.first)
                    } else {
                        end_ms(end - r.first)
                    },
                    text,
                });
            } else {
                // No attachment, an unmapped prefix, or a cue outside this part: retain
                // the original file-relative passage rather than inventing capture frames.
                plan.entry(standalone.clone()).or_default().push(Piece {
                    slot,
                    ordinal: None,
                    first: lo,
                    end: hi,
                    source: Some(Rc::clone(&source)),
                    start_ms: *a,
                    end_ms: *b,
                    text,
                });
            }
        }
        let needs_shell = plan.contains_key(&standalone);
        let window = target
            .as_ref()
            .filter(|(_, _, w, _, _)| plan.contains_key(w))
            .map_or(standalone.as_str(), |(_, _, w, _, _)| w.as_str());
        let title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Saved transcript");
        let shell = tx
            .query_row(
                "SELECT origin FROM windows WHERE id=?1",
                [&standalone],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if shell.as_ref().is_some_and(|s| s != "catchup-batch") {
            return Err(invalid(
                "This transcript identifier already belongs to a different recording.",
            ));
        }
        if needs_shell {
            // Publication is dated; when the underlying audio was recorded is not known.
            tx.execute("INSERT INTO windows(id,origin,title,started_at,ended_at,state,revision,folder,created_at,updated_at)
                VALUES(?1,'catchup-batch',?2,?3,?3,'complete',1,?4,?5,?5) ON CONFLICT(id) DO UPDATE SET
                started_at=excluded.started_at,ended_at=excluded.ended_at,updated_at=excluded.updated_at",
                params![standalone,title,at,path.parent().map(text_path).transpose()?,now_ms()])?;
            upsert_source(
                &tx,
                &source,
                &standalone,
                "Transcript",
                "complete",
                at,
                at,
                0,
                None,
            )?;
        }
        let changed = reconcile_all(self, &tx, "batch", key, plan)?;
        if !needs_shell && shell.is_some() {
            prune_shell(&tx, &standalone, 1)?;
        }
        mark(&tx, "batch", key, stamp, "added", &layout, Some(window))?;
        let part = target.as_ref().map(|(_, p, _, _, _)| *p);
        tx.execute("UPDATE catchup_ledger SET batch_input_path=?2,batch_input_sha256=?3 WHERE kind='batch' AND key=?1",
            params![key,part.map(|p| text_path(&p.file.path)).transpose()?,part.map(|p| &p.sha256)])?;
        tx.commit()?;
        Ok(!known && changed)
    }
}
