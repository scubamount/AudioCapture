//! Local evidence from an explicitly approved People capture. Importing a journal
//! records its coordinates only; it does not enroll a voice or assign a person.

use super::{
    ArchiveError, LiveIndexProvenance, LiveIndexWindow, LiveWriteScope, MergeDetail, MergeRecord,
    Result, Store, Turn, WritePhase, archive_schema_version, now_ms,
};
use crate::voice_models::MODEL_ID;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[cfg(test)]
mod tests;

pub struct NewEvidence<'a> {
    pub session: &'a str,
    pub interval: &'a str,
    pub source: u16,
    pub label: &'a str,
    pub first: u64,
    pub end: u64,
    pub pcm: &'a [i16],
    pub embedding: &'a [f32],
    pub quality: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceExample {
    pub id: String,
    pub person_id: Option<String>,
    pub source: String,
    pub first: u64,
    pub end: u64,
    pub window_id: Option<String>,
    pub turn_id: Option<String>,
    pub state: String,
}

// These tables are additions, not a reinterpretation of the unversioned v1
// voice_samples. In particular no old vector is ever used as a Timbre reference.
pub(super) const SCHEMA: &str = r#"
CREATE TABLE people_live_intervals(
    window_id TEXT PRIMARY KEY REFERENCES windows(id) ON DELETE CASCADE,
    session TEXT NOT NULL, interval TEXT NOT NULL, origin INTEGER NOT NULL, cutoff INTEGER NOT NULL,
    UNIQUE(session,interval), CHECK(origin>=0 AND cutoff>=origin)
);
CREATE TABLE people_live_sources(
    window_id TEXT NOT NULL REFERENCES people_live_intervals ON DELETE CASCADE,
    ordinal INTEGER NOT NULL, source_id TEXT NOT NULL UNIQUE REFERENCES sources(id) ON DELETE CASCADE,
    PRIMARY KEY(window_id,ordinal)
);
CREATE TABLE people_live_turns(
    turn_id TEXT PRIMARY KEY REFERENCES turns(id) ON DELETE CASCADE,
    window_id TEXT NOT NULL, ordinal INTEGER NOT NULL, first_frame INTEGER NOT NULL, end_frame INTEGER NOT NULL,
    FOREIGN KEY(window_id,ordinal) REFERENCES people_live_sources(window_id,ordinal) ON DELETE CASCADE,
    CHECK(end_frame>=first_frame AND first_frame>=0)
);
CREATE INDEX people_live_turn_scope ON people_live_turns(window_id,ordinal,first_frame,end_frame);
CREATE TABLE people_voice_evidence(
    id TEXT PRIMARY KEY, session TEXT NOT NULL, interval TEXT NOT NULL, source INTEGER NOT NULL,
    label TEXT NOT NULL, first_frame INTEGER NOT NULL, end_frame INTEGER NOT NULL,
    model_id TEXT NOT NULL, quality REAL, pcm_digest BLOB,
    person_id TEXT REFERENCES people(id), state TEXT NOT NULL, reason TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0, independent INTEGER NOT NULL DEFAULT 0,
    window_id TEXT REFERENCES windows(id) ON DELETE SET NULL, created_at INTEGER NOT NULL,
    embedding BLOB, pcm BLOB,
    UNIQUE(session,interval,source,first_frame,end_frame),
    CHECK(state IN ('candidate','matched','pending','manual','unassigned','forgotten')),
    CHECK(first_frame>=0 AND end_frame-first_frame BETWEEN 48000 AND 144000 AND source BETWEEN 0 AND 65535),
    CHECK((state='forgotten' AND pcm IS NULL AND embedding IS NULL AND pcm_digest IS NULL AND quality IS NULL AND person_id IS NULL AND independent=0)
       OR (state!='forgotten' AND typeof(pcm)='blob' AND length(pcm) BETWEEN 32000 AND 96000
           AND length(pcm)*3=(end_frame-first_frame)*2 AND typeof(embedding)='blob' AND length(embedding)=768
           AND typeof(pcm_digest)='blob' AND length(pcm_digest)=32 AND quality IS NOT NULL AND quality BETWEEN 0 AND 1))
);
CREATE INDEX people_voice_clock ON people_voice_evidence(session,source,first_frame,end_frame);
CREATE INDEX people_voice_owner ON people_voice_evidence(person_id,model_id);
CREATE INDEX people_voice_clock_ref ON people_voice_evidence(person_id,session,first_frame) WHERE independent=1;
CREATE INDEX people_voice_digest_ref ON people_voice_evidence(person_id,pcm_digest) WHERE independent=1;
CREATE INDEX people_voice_recent ON people_voice_evidence(created_at DESC,id DESC) WHERE state<>'forgotten';
CREATE INDEX people_voice_person_recent ON people_voice_evidence(person_id,created_at DESC,id DESC) WHERE state<>'forgotten';
CREATE INDEX people_voice_usage ON people_voice_evidence(person_id,(end_frame-first_frame)/3*2) WHERE state<>'forgotten';
CREATE TABLE people_voice_profiles(
    person_id TEXT NOT NULL REFERENCES people(id) ON DELETE CASCADE, model_id TEXT NOT NULL,
    samples INTEGER NOT NULL CHECK(samples>0), vector_sum BLOB NOT NULL CHECK(length(vector_sum)=1536),
    PRIMARY KEY(person_id,model_id)
);
CREATE TABLE people_voice_passages(
    example_id TEXT NOT NULL REFERENCES people_voice_evidence(id),
    turn_id TEXT NOT NULL REFERENCES people_live_turns(turn_id) ON DELETE CASCADE,
    PRIMARY KEY(example_id,turn_id)
);
CREATE INDEX people_voice_passage_turn ON people_voice_passages(turn_id);
CREATE TABLE people_voice_assignments(
    turn_id TEXT PRIMARY KEY REFERENCES turns(id) ON DELETE CASCADE,
    person_id TEXT, owner TEXT NOT NULL CHECK(owner IN ('evidence','correction','review')), revision INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE people_voice_history(
    id INTEGER PRIMARY KEY, example_id TEXT NOT NULL REFERENCES people_voice_evidence(id), action TEXT NOT NULL,
    old_person TEXT, new_person TEXT, detail TEXT NOT NULL, created_at INTEGER NOT NULL
);
CREATE INDEX people_voice_history_example ON people_voice_history(example_id,id);
"#;

const DIM: usize = 192;
const MIN_EXAMPLES: i64 = 3;
// On 1–3 s identity prints Timbre's published strict cosine table tops out at
// .5375. Leave room for a growing local centroid and for a competing speaker.
const STRONG: f64 = 0.58;
const POSSIBLE: f64 = 0.32;
const SEPARATION: f64 = 0.08;
const REFERENCE_QUALITY: f64 = 0.45;

fn invalid(message: &str) -> ArchiveError {
    ArchiveError::Invalid(message.to_owned())
}
fn clock(frame: u64) -> Result<i64> {
    i64::try_from(frame).map_err(|_| invalid("Unsupported capture clock."))
}
fn write_tx(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}
fn new_key(conn: &Connection, prefix: &str) -> Result<String> {
    Ok(
        conn.query_row("SELECT ?1||lower(hex(randomblob(16)))", [prefix], |r| {
            r.get(0)
        })?,
    )
}
fn unit_vector(v: &[f32]) -> bool {
    v.len() == DIM && (0.98..=1.02).contains(&v.iter().map(|&n| f64::from(n).powi(2)).sum::<f64>())
}
fn float_vector(bytes: &[u8]) -> Result<[f32; DIM]> {
    if bytes.len() != DIM * 4 {
        return Err(invalid("Invalid voiceprint size."));
    }
    let vector =
        std::array::from_fn(|i| f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()));
    if !unit_vector(&vector) {
        return Err(invalid("Invalid normalized voiceprint."));
    }
    Ok(vector)
}
fn sum_vector(bytes: &[u8]) -> Result<[f64; DIM]> {
    if bytes.len() != DIM * 8 {
        return Err(invalid("Invalid profile size."));
    }
    let v =
        std::array::from_fn(|i| f64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap()));
    if v.iter().any(|x| !x.is_finite()) {
        return Err(invalid("Invalid profile vector."));
    }
    Ok(v)
}
fn validate(e: &NewEvidence<'_>) -> Result<(i64, i64)> {
    let (a, b) = (clock(e.first)?, clock(e.end)?);
    if e.session.is_empty()
        || e.interval.is_empty()
        || e.label.is_empty()
        || b <= a
        || !(16_000..=48_000).contains(&e.pcm.len())
        || b - a != e.pcm.len() as i64 * 3
        || !unit_vector(e.embedding)
        || !(0.0..=1.0).contains(&e.quality)
    {
        return Err(invalid(
            "Invalid 48 kHz provenance, 16 kHz excerpt, quality, or current voiceprint.",
        ));
    }
    Ok((a, b))
}
fn log(
    conn: &Connection,
    id: &str,
    action: &str,
    old: Option<&str>,
    new: Option<&str>,
    detail: &str,
) -> Result<()> {
    conn.execute("INSERT INTO people_voice_history(example_id,action,old_person,new_person,detail,created_at)
        VALUES(?1,?2,?3,?4,?5,?6)", params![id,action,old,new,detail,now_ms()])?;
    Ok(())
}

fn anonymous(conn: &Connection) -> Result<String> {
    let id = new_key(conn, "per_")?;
    let name = format!("Anonymous voice {}", &id[4..12]);
    let now = now_ms();
    conn.execute("INSERT INTO people(id,display_name,state,revision,created_at,updated_at) VALUES(?1,?2,'suggested',1,?3,?3)", params![id,name,now])?;
    conn.execute("INSERT INTO person_revisions(person_id,revision,action,new_name,detail,created_at) VALUES(?1,1,'candidate',?2,'First independent local voice example',?3)",params![id,name,now])?;
    Ok(id)
}

struct Choice {
    person: Option<String>,
    samples: i64,
    created: bool,
    reason: String,
}
fn choose(conn: &Connection, vector: &[f32], quality: f64) -> Result<Choice> {
    if quality < REFERENCE_QUALITY {
        return Ok(Choice {
            person: None,
            samples: 0,
            created: false,
            reason: "Low-quality observation; not a reference".into(),
        });
    }
    let mut st = conn.prepare(
        "SELECT person_id,samples,vector_sum FROM people_voice_profiles WHERE model_id=?1",
    )?;
    let mut rows = st.query([MODEL_ID])?;
    let (mut best, mut runner) = (None::<(String, i64, f64, f64)>, -1.0_f64);
    while let Some(row) = rows.next()? {
        let sum = sum_vector(
            row.get_ref(2)?
                .as_blob()
                .map_err(|_| invalid("Invalid profile data."))?,
        )?;
        let norm = sum.iter().map(|v| v * v).sum::<f64>().sqrt();
        if norm <= f64::EPSILON {
            continue;
        }
        let count: i64 = row.get(1)?;
        let dot = vector
            .iter()
            .zip(&sum)
            .map(|(&a, &b)| f64::from(a) * b)
            .sum::<f64>();
        let score = (dot / norm).clamp(-1.0, 1.0);
        // A near-zero, dispersed sum can point in the right direction even
        // when none of the actual references supports the observation.
        let support = dot / count as f64;
        if best.as_ref().is_none_or(|b| score > b.2) {
            if let Some((_, _, old, _)) = best.take() {
                runner = runner.max(old);
            }
            best = Some((row.get(0)?, count, score, support));
        } else {
            runner = runner.max(score);
        }
    }
    if let Some((person, samples, score, support)) = best {
        if score >= STRONG && support >= 0.45 && score - runner >= SEPARATION {
            return Ok(Choice {
                person: Some(person),
                samples,
                created: false,
                reason: format!(
                    "Strong voice match (cosine {score:.3}, mean reference support {support:.3}, margin {:.3})",
                    score - runner
                ),
            });
        }
        if score >= POSSIBLE {
            return Ok(Choice {
                person: None,
                samples: 0,
                created: false,
                reason: format!(
                    "Uncertain voice match (cosine {score:.3}, mean reference support {support:.3}, margin {:.3}); not a reference",
                    score - runner
                ),
            });
        }
    }
    Ok(Choice {
        person: Some(anonymous(conn)?),
        samples: 0,
        created: true,
        reason: "New anonymous candidate; no similar local profile".into(),
    })
}
fn independent(
    conn: &Connection,
    person: &str,
    session: &str,
    first: i64,
    end: i64,
    digest: &[u8],
) -> Result<bool> {
    Ok(conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM people_voice_evidence WHERE person_id=?1 AND model_id=?2 AND independent=1 AND pcm_digest=?6)
        AND NOT EXISTS(SELECT 1 FROM people_voice_evidence WHERE person_id=?1 AND model_id=?2 AND independent=1 AND session=?3
            AND first_frame>?4-144000 AND first_frame<?5 AND end_frame>?4)",
        params![person,MODEL_ID,session,first,end,digest], |r| r.get(0))?)
}
fn save_sum(
    conn: &Connection,
    person: &str,
    model: &str,
    samples: i64,
    sum: &[f64; DIM],
) -> Result<()> {
    if samples == 0 {
        conn.execute(
            "DELETE FROM people_voice_profiles WHERE person_id=?1 AND model_id=?2",
            params![person, model],
        )?;
    } else {
        let bytes: Vec<u8> = sum.iter().flat_map(|v| v.to_le_bytes()).collect();
        conn.execute("INSERT INTO people_voice_profiles(person_id,model_id,samples,vector_sum) VALUES(?1,?2,?3,?4)
            ON CONFLICT(person_id,model_id) DO UPDATE SET samples=excluded.samples,vector_sum=excluded.vector_sum",params![person,model,samples,bytes])?;
    }
    Ok(())
}
fn group_state(conn: &Connection, person: &str, model: &str, samples: i64) -> Result<()> {
    let state = if samples >= MIN_EXAMPLES {
        "matched"
    } else {
        "candidate"
    };
    let detail = if state == "matched" {
        "Corroborated by three or more independent examples"
    } else {
        "Fewer than three independent examples remain"
    };
    conn.execute("INSERT INTO people_voice_history(example_id,action,old_person,new_person,detail,created_at)
        SELECT id,?3,person_id,person_id,?4,?5 FROM people_voice_evidence WHERE person_id=?1 AND model_id=?2 AND state IN ('matched','candidate') AND state<>?3",
        params![person,model,state,detail,now_ms()])?;
    conn.execute("UPDATE people_voice_evidence SET state=?3 WHERE person_id=?1 AND model_id=?2 AND state IN ('matched','candidate') AND state<>?3",params![person,model,state])?;
    Ok(())
}
fn rebuild(conn: &Connection, person: &str, model: &str) -> Result<()> {
    // Reconstruct from surviving evidence on manual changes. A removed biometric
    // must not remain, even as a contribution to somebody else's cached centroid.
    let mut clocks: HashMap<String, BTreeMap<i64, i64>> = HashMap::new();
    let mut digests: HashSet<[u8; 32]> = HashSet::new();
    let mut sum = [0.0; DIM];
    let mut n = 0;
    let mut st=conn.prepare("SELECT id,session,first_frame,end_frame,pcm_digest,embedding,independent FROM people_voice_evidence
        WHERE person_id=?1 AND model_id=?2 AND state IN ('matched','candidate','manual') ORDER BY rowid")?;
    let mut rows = st.query(params![person, model])?;
    while let Some(row) = rows.next()? {
        let session: String = row.get(1)?;
        let first: i64 = row.get(2)?;
        let end: i64 = row.get(3)?;
        let digest: [u8; 32] = row
            .get_ref(4)?
            .as_blob()
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| invalid("Invalid example digest."))?;
        let ranges = clocks.entry(session).or_default();
        let reference = !digests.contains(&digest)
            && ranges
                .range(..end)
                .next_back()
                .is_none_or(|(_, other_end)| *other_end <= first);
        if reference {
            ranges.insert(first, end);
            digests.insert(digest);
            let vector = float_vector(
                row.get_ref(5)?
                    .as_blob()
                    .map_err(|_| invalid("Invalid voiceprint."))?,
            )?;
            for (x, v) in sum.iter_mut().zip(vector) {
                *x += f64::from(v);
            }
            n += 1;
        }
        if reference != row.get::<_, bool>(6)? {
            conn.execute(
                "UPDATE people_voice_evidence SET independent=?2 WHERE id=?1",
                params![row.get::<_, String>(0)?, reference],
            )?;
        }
    }
    save_sum(conn, person, model, n, &sum)?;
    group_state(conn, person, model, n)
}
fn affected_turns(conn: &Connection, key: &str, by_person: bool) -> Result<Vec<String>> {
    let sql = if by_person {
        "SELECT DISTINCT p.turn_id FROM people_voice_passages p JOIN people_voice_evidence e ON e.id=p.example_id WHERE e.person_id=?1"
    } else {
        "SELECT turn_id FROM people_voice_passages WHERE example_id=?1"
    };
    let mut st = conn.prepare(sql)?;
    Ok(st
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
pub(super) fn refresh_people(conn: &Connection, people: &[&str]) -> Result<()> {
    for &person in people {
        // A forgotten contribution must disappear from retired model versions too.
        let models = {
            let mut st = conn.prepare(
                "SELECT model_id FROM people_voice_profiles WHERE person_id=?1
                UNION SELECT model_id FROM people_voice_evidence WHERE person_id=?1",
            )?;
            st.query_map([person], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for model in models {
            rebuild(conn, person, &model)?;
        }
    }
    for &person in people {
        for id in affected_turns(conn, person, true)? {
            reconcile_turn(conn, &id)?;
        }
    }
    Ok(())
}

impl Store {
    pub fn remember_voice(&self, e: NewEvidence<'_>) -> Result<()> {
        let (a, b) = validate(&e)?;
        let scope = LiveWriteScope::new(self, WritePhase::Example)?;
        let tx = scope.begin()?;
        if Self::remember_voice_rows(&tx, &e, a, b)?.is_some() {
            scope.commit(tx)?;
        }
        Ok(())
    }

    /// Reuse live validation and matching inside the recording's transaction.
    pub(super) fn remember_catchup_voice(tx: &Transaction<'_>, e: NewEvidence<'_>) -> Result<bool> {
        let (a, b) = validate(&e)?;
        Ok(Self::remember_voice_rows(tx, &e, a, b)?.unwrap_or(false))
    }

    fn remember_voice_rows(
        tx: &Transaction<'_>,
        e: &NewEvidence<'_>,
        a: i64,
        b: i64,
    ) -> Result<Option<bool>> {
        // Same source clock, including a shifted overlap, is not a second sample.
        // This lookup deliberately includes forgotten rows and never reads their bytes.
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM people_voice_evidence WHERE session=?1 AND source=?2
            AND first_frame>?3-144000 AND first_frame<?4 AND end_frame>?3)",
            params![e.session, e.source, a, b],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        let pcm: Vec<u8> = e.pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
        let digest = Sha256::digest(&pcm);
        let embedding: Vec<u8> = e.embedding.iter().flat_map(|v| v.to_le_bytes()).collect();
        let choice = choose(tx, e.embedding, e.quality)?;
        let reference = match &choice.person {
            Some(p) => independent(tx, p, e.session, a, b, &digest)?,
            None => false,
        };
        let n = choice.samples + i64::from(reference);
        let state = if choice.person.is_none() {
            "pending"
        } else if n >= MIN_EXAMPLES {
            "matched"
        } else {
            "candidate"
        };
        let id = new_key(tx, "ex_")?;
        tx.execute("INSERT INTO people_voice_evidence(id,session,interval,source,label,first_frame,end_frame,model_id,quality,embedding,pcm,pcm_digest,person_id,state,reason,independent,created_at)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)", params![id,e.session,e.interval,e.source,e.label,a,b,MODEL_ID,e.quality,embedding,pcm,&digest[..],choice.person,state,choice.reason,reference,now_ms()])?;
        log(
            tx,
            &id,
            state,
            None,
            choice.person.as_deref(),
            &choice.reason,
        )?;
        if let Some(p) = &choice.person {
            if reference {
                let old:Option<Vec<u8>>=tx.query_row("SELECT vector_sum FROM people_voice_profiles WHERE person_id=?1 AND model_id=?2",params![p,MODEL_ID],|r|r.get(0)).optional()?;
                let mut sum = match old {
                    Some(v) => sum_vector(&v)?,
                    None => [0.0; DIM],
                };
                for (x, &v) in sum.iter_mut().zip(e.embedding) {
                    *x += f64::from(v);
                }
                save_sum(tx, p, MODEL_ID, n, &sum)?;
                if n == MIN_EXAMPLES {
                    group_state(tx, p, MODEL_ID, n)?;
                    for turn in affected_turns(tx, p, true)? {
                        reconcile_turn(tx, &turn)?;
                    }
                }
            } else {
                log(
                    tx,
                    &id,
                    "dependent",
                    Some(p),
                    Some(p),
                    "Same recorded content or overlapping capture time; not counted as independent",
                )?;
            }
        }
        Ok(Some(choice.created))
    }

    /// Logical retained clip count and raw PCM byte count (not DB size or a
    /// retention policy). The expression index contains both answers without
    /// walking the actual clip or voiceprint payloads.
    pub fn voice_usage(&self, person: Option<&str>) -> Result<(u64, u64)> {
        let read = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?));
        macro_rules! usage {
            ($filter:literal) => {concat!("SELECT count(*),COALESCE(sum((end_frame-first_frame)/3*2),0)
                FROM people_voice_evidence INDEXED BY people_voice_usage WHERE state<>'forgotten' ",$filter)};
        }
        Ok(match person {
            Some(id) => self
                .conn
                .query_row(usage!("AND person_id=?1"), [id], read)?,
            None => self.conn.query_row(usage!(""), [], read)?,
        })
    }

    /// Recent display rows only; no blob is read for browsing or status.
    pub fn voice_examples(&self, person: Option<&str>) -> Result<Vec<VoiceExample>> {
        self.voice_examples_page(person, 0, 500)
    }

    pub fn voice_examples_page(
        &self,
        person: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<VoiceExample>> {
        // A passage jump is time/source provenance, NOT an identity claim. It
        // survives unassignment, but does not guess between neighboring turns.
        macro_rules! page {
            ($filter:literal) => { concat!(
                "SELECT e.id,e.person_id,e.label,e.first_frame,e.end_frame,e.window_id,
                (SELECT min(f.turn_id) FROM people_voice_passages p JOIN people_live_turns f ON f.turn_id=p.turn_id
                 WHERE p.example_id=e.id AND
                 min(e.end_frame-e.first_frame,f.end_frame-f.first_frame) -
                    (min(e.end_frame,f.end_frame)-max(e.first_frame,f.first_frame))
                 <= min(min(e.end_frame-e.first_frame,f.end_frame-f.first_frame)/10,9600)
                 HAVING count(*)=1),e.state
                 FROM people_voice_evidence e WHERE e.state<>'forgotten' ", $filter,
                " ORDER BY e.created_at DESC,e.id DESC LIMIT ?2 OFFSET ?3"
            ) };
        }
        let sql = if person.is_some() {
            page!("AND e.person_id=?1")
        } else {
            page!("AND ?1 IS NULL")
        };
        let mut st = self.conn.prepare_cached(sql)?;
        Ok(st
            .query_map(
                params![
                    person,
                    limit.min(500) as i64,
                    i64::try_from(offset).unwrap_or(i64::MAX)
                ],
                |r| {
                    Ok(VoiceExample {
                        id: r.get(0)?,
                        person_id: r.get(1)?,
                        source: r.get(2)?,
                        first: r.get(3)?,
                        end: r.get(4)?,
                        window_id: r.get(5)?,
                        turn_id: r.get(6)?,
                        state: r.get(7)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn read_voice_audio(path: &Path, id: &str) -> Result<(Vec<i16>, Vec<f32>)> {
        Self::read_voice_audio_bound(path, id, None)
    }

    /// GUI playback binds the approved example to both its library and its
    /// row ID. An independently selected CLI archive need not supply a UUID.
    pub fn read_voice_audio_bound(
        path: &Path,
        id: &str,
        expected: Option<&str>,
    ) -> Result<(Vec<i16>, Vec<f32>)> {
        let (path, _pin) = Self::verified_existing(path, expected)?;
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let store = Self {
            conn,
            path: None,
            live_write: None,
        };
        // Validate and read in one snapshot on the actual playback handle, not
        // a second connection created after checking the selected path.
        let snapshot = store.conn.unchecked_transaction()?;
        if let Some(uuid) = expected {
            super::validate_bound_archive_schema(&snapshot, uuid)?;
        } else if archive_schema_version(&snapshot)? == 1 {
            return Err(ArchiveError::NotFound("This earlier library has no retained People audio examples. Playback did not modify it.".into()));
        }
        let audio = store.voice_audio(id)?;
        snapshot.commit()?;
        Ok(audio)
    }
    pub fn voice_audio(&self, id: &str) -> Result<(Vec<i16>, Vec<f32>)> {
        // Bound blobs in SQL before allocating; reject unknown model/shape even
        // if an externally edited database no longer satisfies CHECK constraints.
        let data:Option<(Vec<u8>,Vec<u8>,Vec<u8>)>=self.conn.query_row("SELECT pcm,embedding,pcm_digest FROM people_voice_evidence
            WHERE id=?1 AND state<>'forgotten' AND model_id=?2 AND session<>'' AND interval<>'' AND label<>'' AND source BETWEEN 0 AND 65535
            AND first_frame>=0 AND end_frame>first_frame AND quality BETWEEN 0 AND 1 AND typeof(pcm)='blob' AND length(pcm) BETWEEN 32000 AND 96000
            AND length(pcm)%2=0 AND length(pcm)*3=(end_frame-first_frame)*2 AND typeof(embedding)='blob' AND length(embedding)=768 AND length(pcm_digest)=32",
            params![id,MODEL_ID],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let (bytes, vector, digest) =
            data.ok_or_else(|| ArchiveError::NotFound("current voice example".into()))?;
        if Sha256::digest(&bytes)[..] != digest[..] {
            return Err(invalid("Example audio failed its integrity check."));
        }
        let vector = float_vector(&vector)?;
        Ok((
            bytes
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect(),
            vector.to_vec(),
        ))
    }

    pub fn correct_voice(&self, id: &str, person: Option<&str>) -> Result<()> {
        let tx = write_tx(&self.conn)?;
        let (old, state) = decision(&tx, id)?;
        if state == "forgotten" {
            return Err(invalid("This example was forgotten."));
        }
        if let Some(p) = person {
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM people WHERE id=?1)",
                [p],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(ArchiveError::NotFound("selected person".into()));
            }
        }
        let next = if person.is_some() {
            "manual"
        } else {
            "unassigned"
        };
        if state == next && old.as_deref() == person {
            let last: String = tx.query_row(
                "SELECT action FROM people_voice_history WHERE example_id=?1
                AND action IN ('manual','unassigned','merge','unmerge') ORDER BY id DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )?;
            if last == next {
                return Ok(());
            }
        }
        let turns = affected_turns(&tx, id, false)?;
        let reason = if person.is_some() {
            "Person selected by operator"
        } else {
            "Operator removed the association; excluded from matching"
        };
        // A deliberate correction can supersede an earlier text decision for
        // the same example/passage, but never transfers an unrelated reviewed
        // label for a long or mixed turn to a short excerpt.
        tx.execute("INSERT INTO people_voice_assignments(turn_id,person_id,owner,revision)
            SELECT f.turn_id,t.person_id,'correction',1 FROM people_voice_passages p
            JOIN people_voice_evidence e ON e.id=p.example_id JOIN people_live_turns f ON f.turn_id=p.turn_id
            JOIN turns t ON t.id=f.turn_id WHERE e.id=?1 AND (t.person_id IS NULL OR t.person_id IS ?2)
            AND f.end_frame>f.first_frame AND f.end_frame-f.first_frame-(min(e.end_frame,f.end_frame)-max(e.first_frame,f.first_frame))
               <=min((f.end_frame-f.first_frame)/10,9600)
            ON CONFLICT(turn_id) DO UPDATE SET owner='correction',revision=revision+1",params![id,old])?;
        tx.execute("UPDATE people_voice_evidence SET person_id=?2,state=?3,reason=?4,revision=revision+1,independent=0 WHERE id=?1",params![id,person,next,reason])?;
        log(&tx, id, next, old.as_deref(), person, reason)?;
        let mut owners = Vec::with_capacity(2);
        if let Some(p) = old.as_deref() {
            owners.push(p);
        }
        if let Some(p) = person {
            if Some(p) != old.as_deref() {
                owners.push(p);
            }
        }
        refresh_people(&tx, &owners)?;
        for t in turns {
            tx.execute("UPDATE people_voice_assignments SET revision=revision+1 WHERE turn_id=?1 AND owner='evidence'",[&t])?;
            reconcile_turn(&tx, &t)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn forget_voice(&self, id: &str) -> Result<()> {
        let tx = write_tx(&self.conn)?;
        let (old, state) = decision(&tx, id)?;
        if state != "forgotten" {
            let turns = affected_turns(&tx, id, false)?;
            tx.execute("UPDATE people_voice_evidence SET pcm=NULL,embedding=NULL,pcm_digest=NULL,quality=NULL,person_id=NULL,independent=0,
                state='forgotten',reason='Forgotten by operator',revision=revision+1,window_id=NULL WHERE id=?1",[id])?;
            tx.execute(
                "DELETE FROM people_voice_passages WHERE example_id=?1",
                [id],
            )?;
            log(
                &tx,
                id,
                "forgotten",
                old.as_deref(),
                None,
                "Erased example audio and voiceprint; retained a provenance tombstone",
            )?;
            if let Some(p) = old.as_deref() {
                refresh_people(&tx, &[p])?;
            }
            for t in turns {
                tx.execute("UPDATE people_voice_assignments SET revision=revision+1 WHERE turn_id=?1 AND owner<>'review'",[&t])?;
                reconcile_turn(&tx, &t)?;
            }
        }
        tx.commit()?;
        if self.path.is_some() {
            // secure_delete erased the released pages. Old WAL frames can remain
            // readable until checkpoint; retrying a tombstone also retries this.
            let busy: i64 = self
                .conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
            if busy != 0 {
                return Err(invalid(
                    "Example removed; close other library readers and retry Forget to clear old journal frames.",
                ));
            }
        }
        Ok(())
    }

    pub fn voice_history(&self, id: &str) -> Result<Vec<String>> {
        let mut st=self.conn.prepare("SELECT created_at,action,old_person,new_person,detail FROM people_voice_history WHERE example_id=?1 ORDER BY id")?;
        Ok(st
            .query_map([id], |r| {
                Ok(format!(
                    "{} | {} | {} → {} | {}",
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?
                        .as_deref()
                        .unwrap_or("unassigned"),
                    r.get::<_, Option<String>>(3)?
                        .as_deref()
                        .unwrap_or("unassigned"),
                    r.get::<_, String>(4)?
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn person_history(&self, id: &str) -> Result<Vec<String>> {
        let mut st=self.conn.prepare("SELECT created_at,action,old_name,new_name,detail FROM person_revisions WHERE person_id=?1 ORDER BY id")?;
        Ok(st
            .query_map([id], |r| {
                Ok(format!(
                    "{} | {} | {} → {}{}",
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?
                        .map(|s| format!(" | {s}"))
                        .unwrap_or_default()
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn link_live_voices(
        &self,
        session: &str,
        interval: &str,
        window_id: &str,
        origin: u64,
    ) -> Result<()> {
        let origin = clock(origin)?;
        let scope = LiveWriteScope::new(self, WritePhase::Link)?;
        let tx = scope.begin()?;
        // A standalone anchor can remain for residual passages or a user's edits.
        // If catch-up routed any speech, its pieces, not historical revision 1, are
        // the authority for that journal. Bound v2 writers still use only v2 tables.
        let projected = if tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? >= 3
        {
            super::catchup::link_projected_voices(&tx, session, interval, window_id, origin)?
        } else {
            None
        };
        let linked = if let Some(linked) = projected {
            linked
        } else {
            let cutoff:i64=tx.query_row("SELECT i.cutoff FROM people_live_intervals i JOIN windows w ON w.id=i.window_id
                WHERE i.window_id=?1 AND i.session=?2 AND i.interval=?3 AND i.origin=?4 AND w.origin='live-index'",params![window_id,session,interval,origin],|r|r.get(0)).optional()?.ok_or_else(||invalid("No verified journal for this exact capture interval and origin."))?;
            Self::link_voice_rows(&tx, session, interval, window_id, origin, cutoff)?
        };
        if linked {
            scope.commit(tx)?;
        }
        Ok(())
    }

    /// Caller has verified the immutable source/turn scope in this very transaction.
    pub(super) fn link_voice_rows(
        tx: &Transaction<'_>,
        session: &str,
        interval: &str,
        window_id: &str,
        origin: i64,
        cutoff: i64,
    ) -> Result<bool> {
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM people_voice_evidence WHERE session=?1 AND interval=?2 AND state<>'forgotten')",
            params![session,interval], |r| r.get::<_,bool>(0))? {return Ok(false);}
        // A display label is a consistency check in addition to (never instead
        // of) the source ordinal bound to the real source ID at sealed import.
        tx.execute("UPDATE people_voice_evidence AS e SET window_id=?1 WHERE window_id IS NULL AND session=?2 AND interval=?3 AND state<>'forgotten' AND first_frame>=?4 AND end_frame<=?5
            AND EXISTS(SELECT 1 FROM people_live_sources l JOIN sources s ON s.id=l.source_id AND s.window_id=l.window_id
                       WHERE l.window_id=?1 AND l.ordinal=e.source AND s.display_name=e.label)",params![window_id,session,interval,origin,cutoff])?;
        // For a source's ordered turns, an overlapping predecessor exists iff
        // the greatest earlier end exceeds this start. The very next start
        // tests overlap on the other side (including identical start times).
        tx.execute("WITH timed AS (
            SELECT turn_id,window_id,ordinal,first_frame,end_frame,
                max(end_frame) OVER (PARTITION BY ordinal ORDER BY first_frame,turn_id
                    ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS prior_end,
                lead(first_frame) OVER (PARTITION BY ordinal ORDER BY first_frame,turn_id) AS next_start
            FROM people_live_turns WHERE window_id=?1 AND end_frame>first_frame)
            INSERT OR IGNORE INTO people_voice_passages(example_id,turn_id)
            SELECT e.id,f.turn_id FROM timed f
            JOIN people_live_sources l ON l.window_id=f.window_id AND l.ordinal=f.ordinal
            JOIN turns t ON t.id=f.turn_id AND t.window_id=f.window_id AND t.source_id=l.source_id
            JOIN sources s ON s.id=l.source_id AND s.window_id=f.window_id
            JOIN people_voice_evidence e ON e.session=?2 AND e.interval=?3 AND e.source=f.ordinal AND e.label=s.display_name
                AND e.window_id=f.window_id AND e.first_frame>f.first_frame-144000
                AND e.first_frame<f.end_frame AND e.end_frame>f.first_frame
            WHERE e.state<>'forgotten' AND (f.prior_end IS NULL OR f.prior_end<=f.first_frame)
                AND (f.next_start IS NULL OR f.next_start>=f.end_frame)",params![window_id,session,interval])?;
        let mut st = tx.prepare(
            "SELECT f.turn_id FROM people_live_turns f WHERE f.window_id=?1
            AND EXISTS(SELECT 1 FROM people_voice_passages p WHERE p.turn_id=f.turn_id)",
        )?;
        let rows = st.query_map([window_id], |r| r.get::<_, String>(0))?;
        for id in rows {
            reconcile_turn(tx, &id?)?;
        }
        drop(st);
        // An abstention is also a result. Keep one explanation per reason,
        // without an audit flood on retries or modifying a reviewed example.
        tx.execute("WITH reasons AS (
            SELECT e.id,e.person_id,CASE
                WHEN e.first_frame<?4 OR e.end_frame>?5 THEN 'Frames outside this sealed interval'
                WHEN e.window_id IS NOT ?1 THEN 'Source ordinal and label did not match the sealed journal'
                WHEN NOT EXISTS(SELECT 1 FROM people_voice_passages p WHERE p.example_id=e.id)
                    THEN 'No unambiguous timed passage on this source'
                WHEN NOT EXISTS(SELECT 1 FROM people_voice_passages p JOIN turns t ON t.id=p.turn_id
                    WHERE p.example_id=e.id AND t.person_id=e.person_id)
                    THEN 'Whole passage not attributed: incomplete, uncertain, conflicting, or previously reviewed evidence'
                END AS why
            FROM people_voice_evidence e WHERE e.session=?2 AND e.interval=?3 AND e.state IN ('candidate','matched','pending'))
            INSERT INTO people_voice_history(example_id,action,old_person,new_person,detail,created_at)
            SELECT r.id,'abstained',r.person_id,r.person_id,r.why,?6 FROM reasons r WHERE r.why IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM people_voice_history h WHERE h.example_id=r.id AND h.action='abstained' AND h.detail=r.why)",
            params![window_id,session,interval,origin,cutoff,now_ms()])?;
        Ok(true)
    }
}

fn decision(conn: &Connection, id: &str) -> Result<(Option<String>, String)> {
    conn.query_row(
        "SELECT person_id,state FROM people_voice_evidence WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| ArchiveError::NotFound("voice example".into()))
}

pub(super) fn record_live_index(
    conn: &Connection,
    input: &LiveIndexWindow<'_>,
    p: &LiveIndexProvenance<'_>,
    fresh: Option<&[Turn]>,
) -> Result<()> {
    let (origin, cutoff) = (clock(p.origin)?, clock(p.cutoff)?);
    if p.session.is_empty()
        || p.interval.is_empty()
        || cutoff < origin
        || input.turns.len() != p.turn_frames.len()
        || input.sources.len() > usize::from(u16::MAX) + 1
    {
        return Err(invalid("Invalid live interval provenance."));
    }
    let prior: Option<(String, String, i64, i64)> = conn
        .query_row(
            "SELECT session,interval,origin,cutoff FROM people_live_intervals WHERE window_id=?1",
            [input.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let known = prior.is_some();
    if let Some((s, i, a, b)) = prior {
        if s != p.session || i != p.interval || a != origin || b != cutoff {
            return Err(invalid("Journal identity or capture clock changed."));
        }
    } else {
        conn.execute(
            "INSERT INTO people_live_intervals VALUES(?1,?2,?3,?4,?5)",
            params![input.id, p.session, p.interval, origin, cutoff],
        )?;
    }
    let source_count: i64 = conn.query_row(
        "SELECT count(*) FROM sources WHERE window_id=?1",
        [input.id],
        |r| r.get(0),
    )?;
    if source_count != input.sources.len() as i64 {
        return Err(invalid("Journal source inventory changed."));
    }
    let mut ordinals = HashMap::with_capacity(input.sources.len());
    for (i, source) in input.sources.iter().enumerate() {
        let i = i as i64;
        if source.label.is_empty() || ordinals.insert(source.id,i).is_some() || !conn.query_row("SELECT EXISTS(SELECT 1 FROM sources WHERE id=?1 AND window_id=?2 AND display_name=?3)",params![source.id,input.id,source.label],|r|r.get::<_,bool>(0))? {
            return Err(invalid("Journal source ID/name differs from the archived source."));
        }
        if known {
            if !conn.query_row("SELECT EXISTS(SELECT 1 FROM people_live_sources WHERE window_id=?1 AND ordinal=?2 AND source_id=?3)",params![input.id,i,source.id],|r|r.get::<_,bool>(0))? {return Err(invalid("Journal source order changed."));}
        } else {
            conn.execute(
                "INSERT INTO people_live_sources VALUES(?1,?2,?3)",
                params![input.id, i, source.id],
            )?;
        }
    }
    // Historical text imports did not retain exact frames. A verified reimport
    // may backfill them only when every row still matches the original import
    // order, source, text and rounded bounds, never by selecting a name or time.
    let bind = |n: usize, id: &str| -> Result<()> {
        let turn = &input.turns[n];
        let (a, b) = (clock(p.turn_frames[n].0)?, clock(p.turn_frames[n].1)?);
        let ordinal = turn
            .source_id
            .and_then(|s| ordinals.get(s))
            .ok_or_else(|| invalid("Unknown source for a journal passage."))?;
        if a < origin
            || b > cutoff
            || b < a
            || (a - origin) / 48 != turn.start_ms
            || ((b - origin) / 48 + i64::from((b - origin) % 48 != 0)) != turn.end_ms
        {
            return Err(invalid("Journal turn frames and timestamps differ."));
        }
        if known {
            if !conn.query_row("SELECT EXISTS(SELECT 1 FROM people_live_turns WHERE turn_id=?1 AND window_id=?2 AND ordinal=?3 AND first_frame=?4 AND end_frame=?5)",params![id,input.id,ordinal,a,b],|r|r.get::<_,bool>(0))? {return Err(invalid("Journal turn frames changed."));}
        } else {
            conn.execute(
                "INSERT INTO people_live_turns VALUES(?1,?2,?3,?4,?5)",
                params![id, input.id, ordinal, a, b],
            )?;
        }
        Ok(())
    };
    if let Some(turns) = fresh {
        for (n, turn) in turns.iter().enumerate() {
            bind(n, &turn.id)?;
        }
    } else {
        let mut st=conn.prepare("SELECT t.id,t.source_id,t.start_ms,t.end_ms,t.text FROM turns t JOIN transcripts tr ON tr.id=t.transcript_id
            WHERE tr.window_id=?1 AND t.window_id=?1 AND tr.revision=1 AND tr.engine='live-index' ORDER BY t.rowid")?;
        let mut rows = st.query([input.id])?;
        for (n, turn) in input.turns.iter().enumerate() {
            let row = rows
                .next()?
                .ok_or_else(|| invalid("Archived journal lost a passage."))?;
            if row.get::<_, Option<String>>(1)?.as_deref() != turn.source_id
                || row.get::<_, i64>(2)? != turn.start_ms
                || row.get::<_, i64>(3)? != turn.end_ms
                || row.get_ref(4)?.as_str().ok() != Some(turn.text)
            {
                return Err(invalid(
                    "Archived passage does not match the supplied journal.",
                ));
            }
            bind(n, &row.get::<_, String>(0)?)?;
        }
        if rows.next()?.is_some() {
            return Err(invalid("Archived journal has extra passages."));
        }
    }
    Ok(())
}

pub(super) fn reconcile_turn(conn: &Connection, turn: &str) -> Result<()> {
    let (a,b,current,owner,previous):(i64,i64,Option<String>,Option<String>,Option<String>)=conn.query_row("SELECT f.first_frame,f.end_frame,t.person_id,v.owner,v.person_id
        FROM people_live_turns f JOIN turns t ON t.id=f.turn_id LEFT JOIN people_voice_assignments v ON v.turn_id=t.id WHERE t.id=?1",[turn],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    if owner.as_deref() == Some("review") || current != previous {
        return Ok(());
    } // existing/manual association is authoritative
    let mut st=conn.prepare("SELECT e.person_id,e.state,e.first_frame,e.end_frame FROM people_voice_passages p JOIN people_voice_evidence e ON e.id=p.example_id
        WHERE p.turn_id=?1 AND e.state<>'forgotten' ORDER BY e.first_frame,e.end_frame")?;
    let mut rows = st.query([turn])?;
    let (mut candidate, mut last, mut covered) = (None::<String>, a, 0_i64);
    let mut ambiguous = false;
    while let Some(r) = rows.next()? {
        let person: Option<String> = r.get(0)?;
        let state: String = r.get(1)?;
        if person.is_none()
            || !matches!(state.as_str(), "matched" | "manual")
            || (candidate.is_some() && candidate != person)
        {
            ambiguous = true;
            break;
        }
        if candidate.is_none() {
            candidate = person;
        }
        let first = r.get::<_, i64>(2)?.max(a).max(last);
        let end = r.get::<_, i64>(3)?.min(b);
        if end > first {
            covered += end - first;
            last = end;
        }
    }
    drop(rows);
    drop(st);
    let unobserved = b - a - covered;
    if ambiguous || unobserved > (b - a) / 10 || unobserved > 9_600 {
        candidate = None;
    }
    if let Some(person) = &candidate {
        if owner.as_deref()!=Some("correction") && conn.query_row("SELECT EXISTS(SELECT 1 FROM match_suggestions WHERE turn_id=?1 AND (state='accepted' OR (person_id=?2 AND state='rejected')))",params![turn,person],|r|r.get::<_,bool>(0))? {candidate=None;}
    }
    if current == candidate {
        return Ok(());
    }
    conn.execute(
        "UPDATE turns SET person_id=?2 WHERE id=?1",
        params![turn, candidate],
    )?;
    conn.execute("INSERT INTO people_voice_assignments(turn_id,person_id,owner) VALUES(?1,?2,'evidence') ON CONFLICT(turn_id) DO UPDATE SET person_id=excluded.person_id",params![turn,candidate])?;
    conn.execute("INSERT INTO people_voice_history(example_id,action,old_person,new_person,detail,created_at)
        SELECT example_id,'passage',?2,?3,?4,?5 FROM people_voice_passages WHERE turn_id=?1",
        params![turn,current,candidate,format!("Exact-source passage {turn}; whole-turn corroboration recomputed"),now_ms()])?;
    conn.execute("UPDATE notes SET state='stale',updated_at=?2 WHERE state='current' AND id IN(SELECT note_id FROM note_sources WHERE turn_id=?1)",params![turn,now_ms()])?;
    conn.execute("INSERT INTO outbox(topic,payload,created_at) SELECT 'transcript.changed',window_id,?2 FROM turns WHERE id=?1",params![turn,now_ms()])?;
    Ok(())
}

pub(super) fn mark_reviewed_turn(conn: &Connection, turn: &str, person: &str) -> Result<()> {
    conn.execute("INSERT INTO people_voice_assignments(turn_id,person_id,owner,revision) VALUES(?1,?2,'review',1)
        ON CONFLICT(turn_id) DO UPDATE SET person_id=excluded.person_id,owner='review',revision=revision+1",params![turn,person])?;
    Ok(())
}

pub(super) fn reject_turn(conn: &Connection, turn: &str, person: &str) -> Result<()> {
    if conn.execute("UPDATE turns SET person_id=NULL WHERE id=?1 AND person_id=?2
        AND EXISTS(SELECT 1 FROM people_voice_assignments WHERE turn_id=?1 AND person_id=?2 AND owner='evidence')",
        params![turn,person])?==1 {
        conn.execute("UPDATE people_voice_assignments SET person_id=NULL,revision=revision+1 WHERE turn_id=?1",[turn])?;
        conn.execute("INSERT INTO people_voice_history(example_id,action,old_person,detail,created_at)
            SELECT example_id,'rejected',?2,'Operator rejected the suggested passage association',?3
            FROM people_voice_passages WHERE turn_id=?1",params![turn,person,now_ms()])?;
    }
    Ok(())
}
type MergeEvidence = (Vec<(String, i64)>, HashMap<String, i64>);
pub(super) fn merge_evidence(conn: &Connection, from: &str, into: &str) -> Result<MergeEvidence> {
    let mut st =
        conn.prepare("SELECT id,revision FROM people_voice_evidence WHERE person_id=?1")?;
    let examples = st
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, i64)>>>()?;
    let mut ts =
        conn.prepare("SELECT turn_id,revision FROM people_voice_assignments WHERE person_id=?1")?;
    let decisions = ts
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    for (id, _) in &examples {
        log(
            conn,
            id,
            "merge",
            Some(from),
            Some(into),
            "Operator merged profiles",
        )?;
    }
    conn.execute(
        "UPDATE people_voice_evidence SET person_id=?2 WHERE person_id=?1",
        params![from, into],
    )?;
    conn.execute(
        "UPDATE people_voice_assignments SET person_id=?2 WHERE person_id=?1",
        params![from, into],
    )?;
    Ok((examples, decisions))
}
pub(super) fn unmerge_evidence(
    conn: &Connection,
    record: &MergeRecord,
    detail: &MergeDetail,
) -> Result<()> {
    for (id, revision) in &detail.voices {
        if conn.execute("UPDATE people_voice_evidence SET person_id=?2 WHERE id=?1 AND person_id=?3 AND revision=?4 AND state<>'forgotten'",params![id,record.from_id,record.into_id,revision])?==1 {
            log(conn,id,"unmerge",Some(&record.into_id),Some(&record.from_id),"Restored pre-merge sample ownership")?;
        }
    }
    Ok(())
}
