//! Queries behind the native archive controls. Apply filters before pagination.
use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passage_context_is_bounded_to_the_cited_revision_and_window() {
        let store = Store::open_in_memory().unwrap();
        let window = store.create_window("fixture", "First recording").unwrap();
        let other = store.create_window("fixture", "Other recording").unwrap();
        let turns: Vec<_> = (0..9)
            .map(|n| NewTurn {
                source_id: None,
                start_ms: (n / 2) * 1000,
                end_ms: (n / 2) * 1000 + 500,
                text: if n == 4 { "old anchor" } else { "old neighbor" },
                confidence: None,
                person_id: None,
            })
            .collect();
        store
            .insert_transcript(&window.id, "fixture", None, "complete", &turns)
            .unwrap();
        let hit = store
            .browse_passages("anchor", 0, "", None, 0, 4)
            .unwrap()
            .remove(0);
        let others = [NewTurn {
            text: "new anchor",
            ..turns[4]
        }];
        store
            .insert_transcript(&window.id, "fixture", None, "complete", &others)
            .unwrap();
        store
            .insert_transcript(&other.id, "fixture", None, "complete", &others)
            .unwrap();

        let (revision, rows, matched) = store
            .passage_context(&hit.window_id, &hit.turn_id)
            .unwrap()
            .unwrap();
        assert_eq!(revision, 1);
        assert_eq!(rows.len(), 5);
        assert_eq!(matched, 2);
        assert_eq!(rows[matched].id, hit.turn_id);
        assert!(
            rows.iter()
                .all(|row| row.window_id == window.id && row.text.starts_with("old "))
        );
        assert!(
            rows.windows(2)
                .all(|w| (w[0].start_ms, &w[0].id) < (w[1].start_ms, &w[1].id))
        );
        assert!(
            store
                .passage_context(&other.id, &hit.turn_id)
                .unwrap()
                .is_none()
        );
    }
}

impl Store {
    pub fn browse_windows(
        &self,
        title: &str,
        since: i64,
        coverage: &str,
        offset: usize,
    ) -> Result<Vec<Window>> {
        let mut query = self.conn.prepare("SELECT id,origin,title,started_at,ended_at,state,revision,source_hash,folder,created_at,updated_at FROM windows w WHERE instr(lower(title),lower(?1))>0 AND (?2=0 OR started_at>=?2) AND (?3='' OR EXISTS(SELECT 1 FROM coverage c WHERE c.window_id=w.id AND c.state=?3)) ORDER BY started_at DESC,id LIMIT 80 OFFSET ?4")?;
        let rows = query.query_map(
            params![title, since, coverage, offset as i64],
            row_to_window,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn browse_passages(
        &self,
        text: &str,
        since: i64,
        source: &str,
        person: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let words = fts_query(text);
        if words.is_empty()
            && (!text.trim().is_empty() || (source.is_empty() && person.is_none() && since == 0))
        {
            return Ok(Vec::new());
        }
        let (projection, from, condition, order) = if words.is_empty() {
            (
                "t.text,0.0",
                "turns t JOIN transcripts tr ON tr.id=t.transcript_id",
                "tr.revision=(SELECT MAX(revision) FROM transcripts WHERE window_id=t.window_id) AND ?1=''",
                "w.started_at DESC,t.start_ms,t.id",
            )
        } else {
            (
                "snippet(turns_fts,0,'<mark>','</mark>','...',12),bm25(turns_fts)",
                "turns_fts JOIN turns t ON t.id=turns_fts.turn_id",
                "turns_fts MATCH ?1",
                "bm25(turns_fts),w.started_at DESC,t.start_ms,t.id",
            )
        };
        // Only these fixed SQL fragments are interpolated. All filter values are parameters.
        let mut query=self.conn.prepare(&format!("SELECT t.id,t.window_id,t.source_id,t.start_ms,t.end_ms,{projection} FROM {from} JOIN windows w ON w.id=t.window_id LEFT JOIN sources s ON s.id=t.source_id WHERE {condition} AND (?2=0 OR w.started_at>=?2) AND (?3='' OR s.display_name=?3) AND (?4 IS NULL OR (?4='' AND t.person_id IS NULL) OR t.person_id=?4) ORDER BY {order} LIMIT ?6 OFFSET ?5"))?;
        let rows = query.query_map(
            params![
                words,
                since,
                source,
                person,
                offset as i64,
                limit.clamp(1, 80) as i64
            ],
            |r| {
                Ok(SearchHit {
                    turn_id: r.get(0)?,
                    window_id: r.get(1)?,
                    source_id: r.get(2)?,
                    start_ms: r.get(3)?,
                    end_ms: r.get(4)?,
                    text: r.get(5)?,
                    rank: r.get(6)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn source_labels(&self) -> Result<Vec<String>> {
        let mut query=self.conn.prepare("SELECT DISTINCT display_name FROM sources ORDER BY display_name COLLATE NOCASE,display_name")?;
        Ok(query
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn cited_turn(&self, window: &str, id: &str) -> Result<Turn> {
        Ok(self.conn.query_row("SELECT id,transcript_id,window_id,source_id,start_ms,end_ms,text,confidence,person_id,created_at FROM turns WHERE window_id=?1 AND id=?2",params![window,id],row_to_turn)?)
    }

    /// Two neighbors on each side of the immutable turn, in one SQLite snapshot.
    pub fn passage_context(
        &self,
        window: &str,
        id: &str,
    ) -> Result<Option<(i64, Vec<Turn>, usize)>> {
        let mut query = self.conn.prepare(
            "WITH anchor AS (
                SELECT t.id, t.window_id, t.transcript_id, t.start_ms, tr.revision
                FROM turns t JOIN transcripts tr ON tr.id=t.transcript_id AND tr.window_id=t.window_id
                WHERE t.window_id=?1 AND t.id=?2
            ), earlier AS (
                SELECT t.id FROM anchor a JOIN turns t ON t.window_id=a.window_id AND t.transcript_id=a.transcript_id
                WHERE t.start_ms<=a.start_ms AND (t.start_ms,t.id)<(a.start_ms,a.id)
                ORDER BY t.start_ms DESC,t.id DESC LIMIT 2
            ), later AS (
                SELECT t.id FROM anchor a JOIN turns t ON t.window_id=a.window_id AND t.transcript_id=a.transcript_id
                WHERE t.start_ms>=a.start_ms AND (t.start_ms,t.id)>(a.start_ms,a.id)
                ORDER BY t.start_ms,t.id LIMIT 2
            ), context AS (
                SELECT id FROM earlier UNION ALL SELECT id FROM anchor UNION ALL SELECT id FROM later
            )
            SELECT t.id,t.transcript_id,t.window_id,t.source_id,t.start_ms,t.end_ms,t.text,t.confidence,t.person_id,t.created_at,a.revision
            FROM context c JOIN turns t ON t.id=c.id CROSS JOIN anchor a ORDER BY t.start_ms,t.id",
        )?;
        let mut rows = query.query(params![window, id])?;
        let mut turns = Vec::with_capacity(5);
        let mut matched = None;
        while let Some(row) = rows.next()? {
            let turn = row_to_turn(row)?;
            if turn.id == id {
                matched = Some((row.get(10)?, turns.len()));
            }
            turns.push(turn);
        }
        Ok(matched.map(|(revision, index)| (revision, turns, index)))
    }

    pub fn transcript_revision(&self, window: &str, transcript: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT revision FROM transcripts WHERE window_id=?1 AND id=?2",
            params![window, transcript],
            |row| row.get(0),
        )?)
    }

    /// Only an unambiguous passage on the original source can replace a citation.
    pub fn current_citation(&self, c: &NoteSource) -> Result<Turn> {
        let old = self.cited_turn(&c.window_id, &c.turn_id)?;
        let latest = self.turns_for_window(&c.window_id)?;
        if let Some(t) = latest.iter().find(|t| old.id == t.id) {
            return Ok(t.clone());
        }
        let mut rows = latest.into_iter().filter(|t| {
            t.source_id == old.source_id
                && (t.start_ms == c.start_ms && t.end_ms == c.end_ms
                    || t.start_ms < c.end_ms && c.start_ms < t.end_ms)
        });
        let first = rows.next().ok_or_else(|| {
            ArchiveError::Invalid(
                "No current passage covers this citation. The note was not changed.".into(),
            )
        })?;
        if rows.next().is_some() {
            return Err(ArchiveError::Invalid(
                "This citation overlaps multiple current passages. The note was not changed."
                    .into(),
            ));
        }
        Ok(first)
    }

    pub fn note_review(&self, id: &str) -> Result<Vec<Turn>> {
        let mut refs = self.note_sources(id)?;
        refs.sort_by(|a, b| (&a.window_id, &a.turn_id).cmp(&(&b.window_id, &b.turn_id)));
        refs.iter().map(|c| self.current_citation(c)).collect()
    }

    pub fn confirm_note(&self, id: &str, revision: i64, reviewed: &[Turn]) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let current = self.note_review(id)?;
        let unique: std::collections::HashSet<_> = current.iter().map(|t| &t.id).collect();
        if current.is_empty() || unique.len() != current.len() || reviewed != current {
            return Err(ArchiveError::Invalid(
                "The source changed. Review the citations again.".into(),
            ));
        }
        let now = now_ms();
        if tx.execute("UPDATE notes SET state='current',revision=revision+1,updated_at=?3 WHERE id=?1 AND state='stale' AND revision=?2",params![id,revision,now])?!=1 {return Err(ArchiveError::Invalid("The note changed. Review it again.".into()));}
        tx.execute("INSERT OR IGNORE INTO note_citation_history SELECT note_id,?2,window_id,turn_id,start_ms,end_ms FROM note_sources WHERE note_id=?1",params![id,revision])?;
        tx.execute("DELETE FROM note_sources WHERE note_id=?1", [id])?;
        for t in &current {
            tx.execute("INSERT INTO note_sources(note_id,window_id,turn_id,start_ms,end_ms) VALUES(?1,?2,?3,?4,?5)",params![id,t.window_id,t.id,t.start_ms,t.end_ms])?;
        }
        tx.execute("INSERT INTO note_revisions(note_id,revision,body,state,created_at) SELECT id,revision,body,state,updated_at FROM notes WHERE id=?1",[id])?;
        tx.execute(
            "INSERT INTO outbox(topic,payload,created_at) VALUES('note.reviewed',?1,?2)",
            params![id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn archive_totals(&self) -> Result<(i64, i64, i64, i64)> {
        Ok(self.conn.query_row("SELECT (SELECT count(*) FROM windows),(SELECT coalesce(sum(duration_ms),0) FROM segments),(SELECT count(*) FROM sources),(SELECT count(*) FROM jobs WHERE state IN ('queued','running'))",[], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?)
    }
}
