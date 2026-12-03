//! Local, explicit People replay. A `people` receipt is keyed by recording key; its stamp
//! binds the model, physical recording, current transcript and bounded set of exact turns.
//! No clip, embedding, transcript text or person name is stored in that receipt.

use super::{hash_field, invalid, mark, number, write_tx};
use crate::archive::{Result, Store, voices::NewEvidence};
use crate::catchup::{Recording, VoiceClip, VoiceTurn, VoiceWork};
use crate::voice_models::MODEL_ID;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

const PASSAGES: usize = 48;
const PASSAGES_SQL: i64 = PASSAGES as i64;

struct Lane {
    source: Option<String>,
    ordinal: Option<u16>,
    display: String,
    recorded: String,
    available: usize,
    take: usize,
}
struct Binding {
    id: String,
    lane: usize,
}
struct Selected {
    work: VoiceWork,
    first: i64,
    end: i64,
    lanes: Vec<Lane>,
    bindings: Vec<Binding>,
}

// Forgotten rows deliberately still participate. A live example can already exist before
// publication of the journal (window_id NULL), or after its text was imported elsewhere.
fn has_clock_evidence(
    conn: &Connection,
    key: &str,
    window: &str,
    session: &str,
    interval: &str,
    first: i64,
    end: i64,
) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM people_voice_evidence WHERE session=?2 AND interval=?3)
        OR EXISTS(SELECT 1 FROM people_voice_evidence e WHERE e.session=?2 AND e.first_frame>?5-144000
            AND e.first_frame<?6 AND e.end_frame>?5 AND (EXISTS(SELECT 1 FROM catchup_sources s
                  WHERE s.recording_key=?4 AND s.ordinal=e.source)
                OR EXISTS(SELECT 1 FROM catchup_turns t WHERE t.kind='live' AND t.window_id=?1 AND t.ordinal=e.source)))",
        params![window,session,interval,key,first,end],|r| r.get(0))?)
}

// Read at most 48+1 indexed starts per active source to set quotas, then fetch text only
// for the apportioned rows. Do not rank all words of an hours-long transcript in SQLite.
fn lanes(
    conn: &Connection,
    key: &str,
    window: &str,
    tr: &str,
    clock: &Recording,
) -> Result<Vec<Lane>> {
    let mut query=conn.prepare_cached("WITH lanes(source_id,ordinal,label) AS (
        SELECT s.id,b.ordinal,s.display_name FROM catchup_sources b JOIN sources s ON s.id=b.source_id
          WHERE b.recording_key=?1 AND s.window_id=?2
        UNION ALL SELECT NULL,NULL,'')
        SELECT source_id,ordinal,label FROM lanes l WHERE EXISTS(SELECT 1 FROM turns t
          WHERE t.transcript_id=?3 AND t.source_id IS l.source_id AND t.end_ms>t.start_ms)
        ORDER BY (ordinal IS NULL OR ordinal<0),ordinal,source_id LIMIT ?4")?;
    let mut counts = conn.prepare_cached(
        "SELECT count(*) FROM (SELECT 1 FROM turns WHERE transcript_id=?1
        AND source_id IS ?2 AND end_ms>start_ms ORDER BY start_ms,id LIMIT ?3)",
    )?;
    let mut rows = query.query(params![key, window, tr, PASSAGES_SQL])?;
    let mut lanes = Vec::new();
    while let Some(row) = rows.next()? {
        let source: Option<String> = row.get(0)?;
        let ordinal = row
            .get::<_, Option<i64>>(1)?
            .and_then(|n| u16::try_from(n).ok());
        let display: String = row.get(2)?;
        // No implicit attribution to a mixed or absent stem. The media analyzer separately
        // verifies the actual file identity, source isolation, gaps, and the PCM time map.
        let mut inputs = clock
            .tracks
            .iter()
            .filter(|t| t.ordinal.is_some() && t.ordinal == ordinal);
        let track = inputs
            .next()
            .filter(|t| !t.parts.is_empty() && inputs.next().is_none());
        let available: usize =
            counts.query_row(params![tr, source, PASSAGES_SQL + 1], |r| r.get(0))?;
        lanes.push(Lane {
            source,
            ordinal: track.and(ordinal),
            recorded: track.map_or_else(String::new, |t| t.label.clone()),
            display,
            available,
            take: 0,
        });
    }
    let mut left = PASSAGES;
    while left != 0 {
        let mut took = false;
        for lane in &mut lanes {
            if lane.take < lane.available {
                lane.take += 1;
                left -= 1;
                took = true;
                if left == 0 {
                    break;
                }
            }
        }
        if !took {
            break;
        }
    }
    Ok(lanes)
}

struct Passage {
    turn: VoiceTurn,
    binding: Binding,
    start_ms: i64,
    end_ms: i64,
}

fn passages(
    conn: &Connection,
    lanes: &[Lane],
    tr: &str,
    window: &str,
    first: i64,
    end: i64,
    blocked: bool,
    clock: &Recording,
) -> Result<Vec<Passage>> {
    let mut output = Vec::with_capacity(PASSAGES);
    let mut query=conn.prepare_cached("SELECT id,start_ms,end_ms,text,person_id IS NOT NULL OR EXISTS(
        SELECT 1 FROM people_voice_assignments a WHERE a.turn_id=t.id AND a.owner IN ('correction','review'))
        FROM turns t WHERE transcript_id=?1 AND source_id IS ?2 AND end_ms>start_ms ORDER BY start_ms,id LIMIT ?3")?;
    let mut provenance = conn.prepare_cached("SELECT c.first_frame,c.end_frame,c.ordinal,c.kind='batch',l.batch_input_path,l.batch_input_sha256
        FROM catchup_turns c LEFT JOIN catchup_ledger l ON l.kind='batch' AND c.kind=l.kind AND c.artifact=l.key AND l.outcome='added'
        WHERE c.turn_id=?1 AND c.window_id=?2")?;
    // Recording and transcript imports commit independently. A sidecar may disappear
    // before its next scan; its old words are not evidence about replacement media.
    let parts: std::collections::HashMap<_, _> = clock
        .tracks
        .iter()
        .flat_map(|t| &t.parts)
        .map(|p| (p.file.path.as_path(), p.sha256.as_str()))
        .collect();
    for (i, lane) in lanes.iter().enumerate() {
        let begin = output.len();
        let mut rows = query.query(params![tr, lane.source, lane.take as i64 + 1])?;
        let mut furthest = i64::MIN;
        while let Some(row) = rows.next()? {
            let start_ms: i64 = row.get(1)?;
            // An overlapping next start blocks the preceding passage, even if the next
            // passage is outside this run's quota. Rounding conservatively abstains rather
            // than deciding between two sub-millisecond boundaries on a shared source.
            if output.len() > begin {
                let previous: &mut Passage = output.last_mut().unwrap();
                if previous.end_ms > start_ms {
                    previous.turn.ordinal = None;
                }
            }
            if output.len() - begin == lane.take {
                break;
            }
            let id: String = row.get(0)?;
            let stop_ms: i64 = row.get(2)?;
            let reviewed: bool = row.get(4)?;
            let mut bindings = provenance.query(params![id, window])?;
            let mut bounds = None;
            let mut compatible = true;
            let mut batch = true;
            while let Some(r) = bindings.next()? {
                let coords = (
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                );
                if *bounds.get_or_insert(coords) != coords {
                    compatible = false;
                    break;
                }
                if r.get::<_, bool>(3)? {
                    let proof = r
                        .get_ref(4)?
                        .as_str()
                        .ok()
                        .and_then(|path| parts.get(std::path::Path::new(path)).copied());
                    if proof.is_none() || proof != r.get_ref(5)?.as_str().ok() {
                        compatible = false;
                        break;
                    }
                } else {
                    batch = false;
                }
            }
            let (a, b, source) = bounds.unwrap_or((first, first, None));
            let ord = lane.ordinal.filter(|n| {
                !blocked
                    && !reviewed
                    && furthest <= start_ms
                    && a >= first
                    && b <= end
                    && a < b
                    && compatible
                    && source == Some(i64::from(*n))
                    && (a - first) / 48 == start_ms
                    && super::end_ms((b - first) as u64) == stop_ms
            });
            output.push(Passage {
                turn: VoiceTurn {
                    ordinal: ord,
                    first: a.max(0) as u64,
                    end: b.max(0) as u64,
                    text: row.get(3)?,
                    batch: bounds.is_some() && batch,
                },
                binding: Binding { id, lane: i },
                start_ms,
                end_ms: stop_ms,
            });
            furthest = furthest.max(stop_ms);
        }
    }
    Ok(output)
}

fn select(conn: &Connection, key: &str) -> Result<Option<Selected>> {
    let Some((window, physical, detail, tr, revision)) = conn
        .query_row(
            "SELECT l.window_id,l.stamp,l.detail,t.id,t.revision
        FROM catchup_ledger l JOIN transcripts t ON t.window_id=l.window_id AND t.revision=(
            SELECT max(revision) FROM transcripts WHERE window_id=l.window_id)
        WHERE l.kind='recording' AND l.key=?1 AND l.outcome='added'
        AND NOT EXISTS(SELECT 1 FROM people_voice_evidence WHERE window_id=l.window_id)
        AND NOT EXISTS(SELECT 1 FROM voice_samples WHERE window_id=l.window_id) AND EXISTS(
            SELECT 1 FROM turns WHERE transcript_id=t.id)",
            [key],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let clock: Recording = serde_json::from_str(&detail)
        .map_err(|_| invalid("The library has unreadable recording timing information."))?;
    let session = if clock.session.is_empty() {
        format!("catchup-session:{key}")
    } else {
        clock.session.clone()
    };
    let interval = format!("catchup:{key}");
    let (first, end) = (number(clock.first)?, number(clock.end)?);
    if has_clock_evidence(conn, key, &window, &session, &interval, first, end)? {
        return Ok(None);
    }
    // An existing live journal's authorization is never replaced with a synthetic scope.
    let blocked: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM people_live_intervals WHERE window_id=?1
        OR (session=?2 AND interval=?3))",
        params![window, session, interval],
        |r| r.get(0),
    )?;
    let lanes = lanes(conn, key, &window, &tr, &clock)?;
    let mut rows = passages(conn, &lanes, &tr, &window, first, end, blocked, &clock)?;
    rows.sort_unstable_by(|a, b| {
        (a.turn.first, a.turn.end, &a.binding.id).cmp(&(b.turn.first, b.turn.end, &b.binding.id))
    });
    let mut h = Sha256::new();
    for value in [
        MODEL_ID, key, &window, &physical, &detail, &session, &interval, &tr,
    ] {
        hash_field(&mut h, value);
    }
    h.update(revision.to_le_bytes());
    h.update([u8::from(blocked)]);
    for lane in &lanes {
        hash_field(&mut h, lane.source.as_deref().unwrap_or(""));
        hash_field(&mut h, &lane.display);
        hash_field(&mut h, &lane.recorded);
    }
    for p in &rows {
        hash_field(&mut h, &p.binding.id);
        hash_field(&mut h, &p.turn.text);
        h.update(p.start_ms.to_le_bytes());
        h.update(p.end_ms.to_le_bytes());
        h.update(p.turn.first.to_le_bytes());
        h.update(p.turn.end.to_le_bytes());
        h.update(p.turn.ordinal.map_or(-1, i64::from).to_le_bytes());
        h.update([u8::from(p.turn.batch)]);
    }
    let stamp = format!("{:x}", h.finalize());
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM catchup_ledger WHERE kind='people' AND key=?1 AND window_id=?2
        AND stamp=?3 AND outcome IN ('done','skipped'))",
        params![key, window, stamp],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let (turns, bindings) = rows.into_iter().map(|p| (p.turn, p.binding)).unzip();
    Ok(Some(Selected {
        work: VoiceWork {
            key: key.into(),
            window,
            session,
            interval,
            stamp,
            turns,
            recording: clock,
        },
        first,
        end,
        lanes,
        bindings,
    }))
}

impl Store {
    pub fn catchup_voice_work(&self) -> Result<Vec<VoiceWork>> {
        let tx = self.conn.unchecked_transaction()?;
        let mut out = Vec::new();
        {
            let mut keys=tx.prepare("SELECT key FROM catchup_ledger WHERE kind='recording' AND outcome='added' AND window_id IS NOT NULL ORDER BY key")?;
            for key in keys.query_map([], |r| r.get::<_, String>(0))? {
                if let Some(selected) = select(&tx, &key?)? {
                    out.push(selected.work);
                }
            }
        }
        tx.commit()?;
        Ok(out)
    }

    pub fn catchup_finish_voices(
        &self,
        w: &VoiceWork,
        clips: &[VoiceClip],
        outcome: &str,
        detail: &str,
    ) -> Result<u32> {
        if !matches!(outcome, "done" | "skipped" | "retry")
            || (!clips.is_empty() && outcome != "done")
        {
            return Err(invalid(
                "The People result does not match its retained examples.",
            ));
        }
        let tx = write_tx(&self.conn)?;
        let Some(s) = select(&tx, &w.key)? else {
            return Ok(0);
        };
        if s.work.stamp != w.stamp
            || s.work.window != w.window
            || s.work.session != w.session
            || s.work.interval != w.interval
        {
            return Ok(0);
        }
        if clips.len() > PASSAGES {
            return Err(invalid(
                "The People result contains more examples than the recording's passage budget.",
            ));
        }
        let mut added = 0;
        if !clips.is_empty() {
            tx.execute("INSERT INTO people_live_intervals(window_id,session,interval,origin,cutoff) VALUES(?1,?2,?3,?4,?5)",
                params![w.window,w.session,w.interval,s.first,s.end])?;
            for lane in &s.lanes {
                if let (Some(ordinal), Some(id)) = (lane.ordinal, lane.source.as_deref()) {
                    tx.execute("INSERT INTO people_live_sources(window_id,ordinal,source_id) VALUES(?1,?2,?3)",params![w.window,ordinal,id])?;
                }
            }
            for (t, binding) in s.work.turns.iter().zip(&s.bindings) {
                if let Some(ordinal) = t.ordinal {
                    tx.execute("INSERT INTO people_live_turns(turn_id,window_id,ordinal,first_frame,end_frame) VALUES(?1,?2,?3,?4,?5)",
                        params![binding.id,w.window,ordinal,number(t.first)?,number(t.end)?])?;
                }
            }
            for clip in clips {
                let mut owners = s.work.turns.iter().zip(&s.bindings).filter(|(turn, _)| {
                    turn.ordinal == Some(clip.ordinal)
                        && clip.first >= turn.first
                        && clip.end <= turn.end
                });
                let (_,binding)=owners.next().filter(|_|owners.next().is_none())
                    .ok_or_else(||invalid("The voice example is not within one selected passage on its original source."))?;
                let lane = &s.lanes[binding.lane];
                if clip.label != lane.recorded {
                    return Err(invalid(
                        "The source of this voice example differs from the recorded source.",
                    ));
                }
                // A prior manual file import can have a different displayed label. Its
                // persistent source ID/ordinal was checked above; use its library label.
                added += u32::from(Self::remember_catchup_voice(
                    &tx,
                    NewEvidence {
                        session: &w.session,
                        interval: &w.interval,
                        source: clip.ordinal,
                        label: &lane.display,
                        first: clip.first,
                        end: clip.end,
                        pcm: &clip.pcm,
                        embedding: &clip.embedding,
                        quality: clip.quality,
                    },
                )?);
            }
            Self::link_voice_rows(&tx, &w.session, &w.interval, &w.window, s.first, s.end)?;
        }
        mark(
            &tx,
            "people",
            &w.key,
            &w.stamp,
            outcome,
            detail,
            Some(&w.window),
        )?;
        tx.commit()?;
        Ok(added)
    }
}

// Link explicitly enrolled live examples to the *current* catch-up pieces, not the
// journal's never-created standalone window. Each example has one recording owner;
// ambiguous clocks, mixed audio and overlaps must not choose a person by accident.
pub(in crate::archive) fn link_projected_voices(
    tx: &rusqlite::Transaction<'_>,
    session: &str,
    interval: &str,
    window: &str,
    origin: i64,
) -> Result<Option<bool>> {
    let Some((journal,cutoff)) = tx.query_row(
        "SELECT id,end_frame FROM catchup_journals j WHERE session=?1 AND interval=?2 AND first_frame=?3
         AND (anchor=?4 OR EXISTS(SELECT 1 FROM catchup_turns WHERE kind='live' AND artifact=j.id AND window_id=?4))
         AND (anchor<>id OR EXISTS(SELECT 1 FROM catchup_turns WHERE kind='live' AND artifact=j.id AND window_id<>j.id))",
        params![session,interval,origin,window],|r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?))).optional()? else {return Ok(None)};
    let mut examples = tx.prepare("SELECT id,source,label,first_frame,end_frame,window_id FROM people_voice_evidence
        WHERE session=?1 AND interval=?2 AND state<>'forgotten' AND first_frame>=?3 AND end_frame<=?4")?;
    let mut rows = examples.query(params![session, interval, origin, cutoff])?;
    let mut pieces = tx.prepare("SELECT DISTINCT c.window_id,b.recording_key,t.source_id,c.turn_id,c.first_frame,c.end_frame,
            coalesce(json_extract(l.detail,'$.first'),?6),coalesce(json_extract(l.detail,'$.end'),?7)
        FROM catchup_turns c JOIN turns t ON t.id=c.turn_id AND t.window_id=c.window_id
        JOIN sources s ON s.id=t.source_id AND s.window_id=t.window_id
        LEFT JOIN catchup_sources b ON b.source_id=s.id AND b.ordinal=c.ordinal
        LEFT JOIN catchup_ledger l ON l.kind='recording' AND l.key=b.recording_key AND l.window_id=c.window_id
        WHERE c.kind='live' AND c.artifact=?1 AND c.ordinal=?2 AND s.display_name=?3
          AND c.first_frame<?5 AND c.end_frame>?4 AND c.end_frame>c.first_frame
          AND ((c.window_id=?1 AND EXISTS(SELECT 1 FROM people_live_sources v WHERE v.window_id=c.window_id
              AND v.ordinal=c.ordinal AND v.source_id=t.source_id)) OR (l.key IS NOT NULL AND json_valid(l.detail)
              AND json_extract(l.detail,'$.session')=?8))
          AND (c.first_frame-coalesce(json_extract(l.detail,'$.first'),?6))/48=t.start_ms
          AND (c.end_frame-coalesce(json_extract(l.detail,'$.first'),?6)+47)/48=t.end_ms
          AND t.transcript_id=(SELECT id FROM transcripts WHERE window_id=c.window_id ORDER BY revision DESC LIMIT 1)
          AND NOT EXISTS(SELECT 1 FROM catchup_turns d WHERE d.kind='live' AND d.artifact=c.artifact
              AND d.ordinal=c.ordinal AND d.slot<>c.slot AND d.first_frame<c.end_frame AND d.end_frame>c.first_frame)")?;
    let mut changed = false;
    while let Some(row) = rows.next()? {
        let (example, ordinal, label, first, end, owner) = (
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
        );
        let hits = pieces
            .query_map(
                params![journal, ordinal, label, first, end, origin, cutoff, session],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some((w, key, source, _, _, _, start, stop)) = hits.first() else {
            continue;
        };
        if first < *start
            || end > *stop
            || owner.as_ref().is_some_and(|id| id != w)
            || hits.iter().any(|h| h.0 != *w)
        {
            continue;
        }
        // The v2 People schema keys physical source/turn coordinates by recording. Use
        // the recording's existing replay scope, but retain the evidence's original
        // sealed session and interval. Never replace another capture's source authority.
        let scope = key.as_ref().map(|key| format!("catchup:{key}"));
        let scope = scope.as_deref().unwrap_or(interval);
        if key.is_some() {
            tx.execute(
                "INSERT INTO people_live_intervals VALUES(?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING",
                params![w, session, scope, start, stop],
            )?;
        }
        tx.execute("INSERT INTO people_live_sources SELECT window_id,?4,?5 FROM people_live_intervals
            WHERE window_id=?1 AND session=?2 AND interval=?3 AND origin=?6 AND cutoff=?7 ON CONFLICT DO NOTHING",
            params![w,session,scope,ordinal,source,start,stop])?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM people_live_sources s JOIN people_live_intervals i ON i.window_id=s.window_id
            WHERE s.window_id=?1 AND i.session=?2 AND i.interval=?3 AND s.ordinal=?4 AND s.source_id=?5
            AND i.origin=?6 AND i.cutoff=?7)",params![w,session,scope,ordinal,source,start,stop],|r| r.get::<_,bool>(0))? {continue}
        for (_, _, _, turn, a, b, _, _) in &hits {
            tx.execute("INSERT INTO people_live_turns VALUES(?1,?2,?3,?4,?5) ON CONFLICT(turn_id) DO NOTHING",
                params![turn,w,ordinal,a,b])?;
            tx.execute("INSERT INTO people_voice_passages SELECT ?1,turn_id FROM people_live_turns
                WHERE turn_id=?2 AND window_id=?3 AND ordinal=?4 AND first_frame=?5 AND end_frame=?6 ON CONFLICT DO NOTHING",
                params![example,turn,w,ordinal,a,b])?;
            if tx.query_row("SELECT EXISTS(SELECT 1 FROM people_voice_passages WHERE example_id=?1 AND turn_id=?2)",
                params![example,turn],|r| r.get::<_,bool>(0))? {
                tx.execute("UPDATE people_voice_evidence SET window_id=?2 WHERE id=?1 AND window_id IS NULL",params![example,w])?;
                crate::archive::voices::reconcile_turn(tx,turn)?;
            }
        }
        changed = true;
    }
    Ok(Some(changed))
}

// A cumulative catchup transcript sometimes needs a new revision. Its copied turns
// must remain attached to the same evidence, not just inherit a person_id which a
// later correction or Forget could no longer reach. Do not duplicate any PCM or
// alter the original live-journal coordinate tables for independent archive-live work.
pub(super) fn carry_replay_links(
    conn: &Connection,
    window: &str,
    old_transcript: &str,
    replacements: &std::collections::HashMap<&str, String>,
) -> Result<()> {
    let mut q=conn.prepare_cached("SELECT f.turn_id FROM catchup_ledger l JOIN people_live_intervals i
        ON i.window_id=l.window_id AND i.interval='catchup:'||l.key JOIN people_live_turns f ON f.window_id=i.window_id
        JOIN turns t ON t.id=f.turn_id WHERE l.kind='recording' AND l.window_id=?1 AND t.transcript_id=?2")?;
    let old = q
        .query_map(params![window, old_transcript], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in old {
        let Some(new) = replacements.get(id.as_str()) else {
            continue;
        };
        conn.execute("INSERT INTO people_live_turns(turn_id,window_id,ordinal,first_frame,end_frame)
            SELECT ?2,window_id,ordinal,first_frame,end_frame FROM people_live_turns WHERE turn_id=?1",params![id,new])?;
        conn.execute(
            "INSERT INTO people_voice_passages(example_id,turn_id)
            SELECT example_id,?2 FROM people_voice_passages WHERE turn_id=?1",
            params![id, new],
        )?;
        conn.execute(
            "INSERT INTO people_voice_assignments(turn_id,person_id,owner,revision)
            SELECT ?2,person_id,owner,revision FROM people_voice_assignments WHERE turn_id=?1",
            params![id, new],
        )?;
    }
    Ok(())
}
