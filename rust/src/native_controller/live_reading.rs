use std::borrow::Cow;
use std::sync::Arc;

pub(crate) const MAX_PREVIEW: usize = 2048; // Defensive scalar limit for one worker fragment.
const MAX_ROWS: usize = 256;
const MAX_BYTES: usize = 16 * 1024;
const MAX_PROVISIONAL_BYTES: usize = 8 * 1024;
const PROVISIONAL_PREFIX: &str = "Provisional — ";

fn bounded_tail(value: &str) -> &str {
    if value.len() <= MAX_PREVIEW {
        return value;
    }
    let from = value
        .char_indices()
        .rev()
        .nth(MAX_PREVIEW.saturating_sub(1))
        .map_or(0, |(index, _)| index);
    &value[from..]
}

fn clean_row(row: &str) -> Cow<'_, str> {
    if row.contains(char::is_control) {
        Cow::Owned(row.replace(char::is_control, " "))
    } else {
        Cow::Borrowed(row)
    }
}

#[derive(Clone, Default)]
struct SourceHypothesis {
    pending: Option<u64>,
    row: Option<Arc<str>>,
    resolved: Option<u64>,
}

/// Accumulate on the pipe reader before a slower UI poll can skip a phrase.
#[derive(Clone, Default)]
pub(crate) struct PreviewHistory {
    text: Arc<str>,
    rows: usize,
    hypotheses: Arc<[SourceHypothesis]>,
    provisional: Arc<str>,
}

impl PreviewHistory {
    pub(crate) fn push(&mut self, fragment: &str) {
        let row = bounded_tail(fragment.trim());
        if row.is_empty() {
            return;
        }
        // A wire fragment represents one spoken line, not edit-control markup.
        let row = clean_row(row);
        let mut kept = &*self.text;
        if self.rows == MAX_ROWS || kept.len() + 1 + row.len() > MAX_BYTES {
            // Batch eviction: one native edit reset per batch instead of one per new row.
            while self.rows != 0
                && (self.rows >= MAX_ROWS * 7 / 8 || kept.len() + 1 + row.len() > MAX_BYTES * 7 / 8)
            {
                kept = kept.split_once('\n').map_or("", |(_, rest)| rest);
                self.rows -= 1;
            }
        }
        self.text = if kept.is_empty() {
            row.as_ref().into()
        } else {
            format!("{kept}\n{row}").into()
        };
        self.rows += 1;
    }

    pub(crate) fn set_hypothesis(
        &mut self,
        sources: &[String],
        source: u16,
        first: u64,
        text: &str,
    ) {
        let index = usize::from(source);
        let Some(label) = sources.get(index) else {
            return;
        };
        let slot = self.hypothesis_slot(index, sources.len());
        if slot.pending != Some(first)
            && (slot.resolved.is_some_and(|resolved| first <= resolved)
                || slot.pending.is_some_and(|pending| first < pending))
        {
            return;
        }
        let text = bounded_tail(text.trim());
        if text.is_empty() {
            if slot.pending == Some(first) && slot.row.take().is_some() {
                self.refresh_hypotheses();
            }
            return;
        }
        // Reserve room for every confirmed source label and each row's separator.
        let limit =
            MAX_PROVISIONAL_BYTES / sources.len() - PROVISIONAL_PREFIX.len() - label.len() - 3;
        let mut start = text.len().saturating_sub(limit);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let words = clean_row(&text[start..]);
        slot.pending = Some(first);
        let prefix_len = PROVISIONAL_PREFIX.len() + label.len() + 2;
        if slot.row.as_deref().is_some_and(|row| {
            row.len() == prefix_len + words.len() && row.ends_with(words.as_ref())
        }) {
            return;
        }
        slot.row = Some(format!("{PROVISIONAL_PREFIX}{label}: {words}").into());
        self.refresh_hypotheses();
    }

    pub(crate) fn resolve_hypothesis(
        &mut self,
        source_count: usize,
        source: u16,
        first: u64,
    ) -> bool {
        let index = usize::from(source);
        if index >= source_count {
            // Ignore unrecognized optional metadata, not the legacy committed fragment.
            return true;
        }
        let slot = self.hypothesis_slot(index, source_count);
        let matched = slot.pending == Some(first);
        // Completions advance in source order, but an earlier chunk may finish
        // after the next provisional row is already visible.
        if !matched && slot.resolved.is_some_and(|resolved| first <= resolved) {
            return false;
        }
        slot.resolved = Some(slot.resolved.map_or(first, |resolved| resolved.max(first)));
        if matched {
            slot.pending = None;
            if slot.row.take().is_some() {
                self.refresh_hypotheses();
            }
        }
        true
    }

    fn hypothesis_slot(&mut self, index: usize, source_count: usize) -> &mut SourceHypothesis {
        if self.hypotheses.is_empty() {
            self.hypotheses = (0..source_count)
                .map(|_| SourceHypothesis::default())
                .collect();
        }
        &mut Arc::make_mut(&mut self.hypotheses)[index]
    }

    fn refresh_hypotheses(&mut self) {
        let mut rows = self.hypotheses.iter().filter_map(|slot| slot.row.as_ref());
        self.provisional = if let Some(first) = rows.next() {
            let rest_bytes: usize = rows.clone().map(|row| row.len() + 1).sum();
            if rest_bytes == 0 {
                Arc::clone(first)
            } else {
                let mut text = String::with_capacity(first.len() + rest_bytes);
                text.push_str(first);
                for row in rows {
                    text.push('\n');
                    text.push_str(row);
                }
                text.into()
            }
        } else {
            Arc::default()
        };
    }

    pub(crate) fn clear_hypotheses(&mut self) {
        if !self.hypotheses.is_empty() {
            self.hypotheses = Arc::default();
            self.provisional = Arc::default();
        }
    }

    pub(crate) fn provisional_text(&self) -> &str {
        &self.provisional
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
impl<T: AsRef<str>> From<T> for PreviewHistory {
    fn from(value: T) -> Self {
        let mut history = Self::default();
        for line in value.as_ref().lines() {
            history.push(line);
        }
        history
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Selection {
    pub start: u32,
    pub end: u32,
}

impl Selection {
    pub(crate) fn is_nonempty(self) -> bool {
        self.start != self.end
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FrozenSnapshot {
    // Only committed text is frozen; live guesses can still be retracted.
    pub text: Arc<str>,
    pub first_visible_line: i32,
    pub selection: Selection,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Presentation<'a> {
    pub text: &'a str,
    pub edit: Edit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Edit {
    Keep,
    Reset,
    ResetReading(u32),
    AppendFrom(usize),
}

fn unchanged_native_prefix(before: &str, after: &str) -> u32 {
    before
        .chars()
        .zip(after.chars())
        .take_while(|(old, new)| old == new)
        .map(|(ch, _)| if ch == '\n' { 2 } else { ch.len_utf16() as u32 })
        .sum()
}

#[derive(Default)]
pub(crate) struct ReadingDisplay {
    interval: Option<String>,
    latest_tail: Arc<str>,
    latest_provisional: Option<Arc<str>>,
    displayed: Arc<str>,
    snapshot: Option<FrozenSnapshot>,
    follow_bottom_line: Option<i32>,
    force_present: bool,
}

impl ReadingDisplay {
    pub(crate) fn begin_interval(&mut self, interval: impl Into<String>) {
        self.interval = Some(interval.into());
        self.latest_tail = Arc::default();
        self.latest_provisional = None;
        self.snapshot = None;
        self.follow_bottom_line = None;
        self.force_present = true;
    }

    pub(crate) fn present(
        &mut self,
        interval: Option<&str>,
        history: &PreviewHistory,
        show_hypotheses: bool,
    ) -> Presentation<'_> {
        if self.interval.is_none()
            && let Some(id) = interval
        {
            self.begin_interval(id);
        }
        let force = std::mem::take(&mut self.force_present);
        let mut repaint = force;
        if self.interval.as_deref() == interval {
            if !Arc::ptr_eq(&self.latest_tail, &history.text) {
                self.latest_tail = Arc::clone(&history.text);
                repaint |= self.snapshot.is_none();
            }
            let provisional = (show_hypotheses && !history.provisional.is_empty())
                .then_some(&history.provisional);
            let same = match (&self.latest_provisional, provisional) {
                (Some(before), Some(after)) => Arc::ptr_eq(before, after),
                (None, None) => true,
                _ => false,
            };
            if !same {
                self.latest_provisional = provisional.cloned();
                repaint = true;
            }
        }
        let edit = if repaint {
            let committed = self
                .snapshot
                .as_ref()
                .map_or(&self.latest_tail, |snapshot| &snapshot.text);
            let next = match &self.latest_provisional {
                Some(provisional) if committed.is_empty() => Arc::clone(provisional),
                Some(provisional) => format!("{committed}\n{provisional}").into(),
                None => Arc::clone(committed),
            };
            let edit = if force {
                Edit::Reset
            } else if self.snapshot.is_some() {
                if next == self.displayed {
                    Edit::Keep
                } else {
                    Edit::ResetReading(unchanged_native_prefix(&self.displayed, &next))
                }
            } else {
                match next.strip_prefix(&*self.displayed) {
                    Some("") => Edit::Keep,
                    Some(_) => Edit::AppendFrom(self.displayed.len()),
                    None => Edit::Reset,
                }
            };
            self.displayed = next;
            edit
        } else {
            Edit::Keep
        };
        Presentation {
            text: &self.displayed,
            edit,
        }
    }

    pub(crate) fn detach(&mut self, first_visible_line: i32, selection: Selection) -> bool {
        // Until Jump or a new interval repaints, the selection belongs to the old display.
        if self.force_present || self.snapshot.is_some() || self.interval.is_none() {
            return false;
        }
        self.snapshot = Some(FrozenSnapshot {
            text: Arc::clone(&self.latest_tail),
            first_visible_line,
            selection,
        });
        true
    }

    pub(crate) fn user_scrolled(&mut self, first_visible_line: i32, selection: Selection) -> bool {
        self.follow_bottom_line
            .is_some_and(|bottom| first_visible_line < bottom)
            && self.detach(first_visible_line, selection)
    }

    pub(crate) fn note_follow_position(&mut self, first_visible_line: i32) {
        if self.snapshot.is_none() {
            self.follow_bottom_line = Some(first_visible_line);
        }
    }

    pub(crate) fn jump_to_live(&mut self) {
        if self.snapshot.take().is_some() {
            self.follow_bottom_line = None;
            self.force_present = true;
        }
    }

    pub(crate) fn is_reading(&self) -> bool {
        self.snapshot.is_some()
    }

    #[cfg(test)]
    pub(crate) fn latest_tail(&self) -> &str {
        &self.latest_tail
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<&FrozenSnapshot> {
        self.snapshot.as_ref()
    }

    pub(crate) fn interval(&self) -> Option<&str> {
        self.interval.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ReadingDisplay {
        fn update(&mut self, id: Option<&str>, value: &str) -> Presentation<'_> {
            self.present(id, &PreviewHistory::from(value), true)
        }
    }

    #[test]
    fn new_phrases_append_once_even_when_the_ui_skips_updates() {
        let mut history = PreviewHistory::default();
        let mut reader = ReadingDisplay::default();
        history.push("first");
        assert_eq!(
            reader.present(Some("one"), &history, true).edit,
            Edit::Reset
        );
        history.push("again");
        history.push("again");
        history.push("  ");
        let paint = reader.present(Some("one"), &history, true);
        assert_eq!(paint.edit, Edit::AppendFrom("first".len()));
        assert_eq!(paint.text, "first\nagain\nagain");
        assert_eq!(reader.present(Some("one"), &history, true).edit, Edit::Keep);
    }

    #[test]
    fn long_intervals_evict_whole_rows_and_keep_frozen_text() {
        let mut history = PreviewHistory::default();
        let mut reader = ReadingDisplay::default();
        history.push("first 🙂");
        reader.present(Some("one"), &history, true);
        assert!(reader.detach(0, Selection { start: 0, end: 2 }));
        for n in 0..4096 {
            let row = format!(
                "{n} {}",
                if n < 3000 {
                    "語".repeat(80)
                } else {
                    "🙂".into()
                }
            );
            history.push(&row);
            assert!(history.rows <= MAX_ROWS && history.text().len() <= MAX_BYTES);
            let paint = reader.present(Some("one"), &history, true);
            assert_eq!(paint.text, "first 🙂");
            assert_eq!(paint.edit, Edit::Keep);
        }
        reader.jump_to_live();
        let paint = reader.present(Some("one"), &history, true);
        assert_eq!(paint.edit, Edit::Reset);
        assert!(paint.text.ends_with("4095 🙂") && !paint.text.contains("first"));
        assert!(
            paint
                .text
                .lines()
                .all(|row| row.split_once(' ').unwrap().0.parse::<usize>().is_ok())
        );
    }

    #[test]
    fn tail_limit_counts_supplementary_unicode_scalars() {
        let input = format!("{}tail", "🙂".repeat(MAX_PREVIEW));
        let tail = bounded_tail(&input);
        assert_eq!(tail.chars().count(), MAX_PREVIEW);
        assert!(tail.starts_with('🙂'));
        assert!(tail.ends_with("tail"));
    }

    #[test]
    fn following_replaces_the_tail_and_requests_end_scroll_only_on_change() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-1");
        let first = reading.update(Some("synthetic-1"), "first\nturn");
        assert_eq!(first.text, "first\nturn");
        assert_eq!(first.edit, Edit::Reset);

        reading.note_follow_position(4);
        let unchanged = reading.update(Some("synthetic-1"), "first\nturn");
        assert_eq!(unchanged.edit, Edit::Keep);

        let latest = reading.update(Some("synthetic-1"), "latest turn");
        assert_eq!(latest.text, "latest turn");
        assert_eq!(latest.edit, Edit::Reset);
    }

    #[test]
    fn detached_snapshot_keeps_text_first_line_and_utf16_selection() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-1");
        let first = reading.update(Some("synthetic-1"), "A🙂B\nolder line");
        assert_eq!(first.text, "A🙂B\nolder line");
        reading.note_follow_position(9);
        let selection = Selection { start: 1, end: 3 };
        assert!(selection.is_nonempty());
        assert!(reading.detach(9, selection));

        for tail in ["new speech", &"🙂x".repeat(MAX_PREVIEW + 5)] {
            let update = reading.update(Some("synthetic-1"), tail);
            assert_eq!(update.text, "A🙂B\nolder line");
            assert_eq!(update.edit, Edit::Keep);
        }

        let snapshot = reading.snapshot().unwrap();
        assert_eq!(&*snapshot.text, "A🙂B\nolder line");
        assert_eq!(snapshot.first_visible_line, 9);
        assert_eq!(snapshot.selection, selection);
        assert_eq!(reading.latest_tail().chars().count(), MAX_PREVIEW);
    }

    #[test]
    fn only_a_user_scroll_above_the_follow_position_detaches() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-1");
        reading.update(Some("synthetic-1"), "turn");
        reading.note_follow_position(12);

        assert!(!reading.user_scrolled(12, Selection::default()));
        assert!(!reading.user_scrolled(13, Selection::default()));
        assert!(reading.user_scrolled(11, Selection::default()));
        assert_eq!(reading.snapshot().unwrap().first_visible_line, 11);
    }

    #[test]
    fn jump_to_live_shows_the_latest_tail_and_resumes_following() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-1");
        reading.update(Some("synthetic-1"), "original");
        reading.note_follow_position(3);
        reading.detach(2, Selection { start: 1, end: 3 });
        reading.update(Some("synthetic-1"), "latest while reading");

        reading.jump_to_live();
        assert!(!reading.is_reading());
        assert!(!reading.detach(2, Selection { start: 1, end: 3 }));
        let jumped = reading.update(Some("synthetic-1"), "latest while reading");
        assert_eq!(jumped.text, "latest while reading");
        assert_eq!(jumped.edit, Edit::Reset);

        let next = reading.update(Some("synthetic-1"), "next update");
        assert_eq!(next.text, "next update");
        assert_eq!(next.edit, Edit::Reset);
    }

    #[test]
    fn a_new_interval_clears_the_old_snapshot_and_starts_following() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-1");
        reading.update(Some("synthetic-1"), "old interval");
        reading.detach(4, Selection { start: 0, end: 3 });
        reading.update(Some("synthetic-1"), "old interval tail");

        reading.begin_interval("synthetic-2");
        assert!(!reading.detach(4, Selection { start: 0, end: 3 }));
        let next = reading.update(Some("synthetic-2"), "new interval");
        assert_eq!(next.text, "new interval");
        assert_eq!(next.edit, Edit::Reset);
        assert!(!reading.is_reading());
        assert!(reading.snapshot().is_none());
        assert!(reading.detach(0, Selection { start: 0, end: 3 }));
    }

    #[test]
    fn a_stale_interval_update_cannot_reset_a_frozen_snapshot() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-2");
        reading.update(Some("synthetic-2"), "current interval");
        let selection = Selection { start: 1, end: 3 };
        reading.detach(6, selection);

        let stale = reading.update(Some("synthetic-1"), "stale older tail");
        assert_eq!(stale.text, "current interval");
        assert_eq!(stale.edit, Edit::Keep);
        assert_eq!(reading.interval(), Some("synthetic-2"));
        assert_eq!(reading.snapshot().unwrap().selection, selection);
    }

    #[test]
    fn jump_restores_the_current_tail_even_if_the_refresh_is_stale() {
        let mut reading = ReadingDisplay::default();
        reading.begin_interval("synthetic-2");
        reading.update(Some("synthetic-2"), "current interval");
        reading.note_follow_position(5);
        reading.detach(2, Selection::default());
        reading.update(Some("synthetic-2"), "latest current tail");
        reading.jump_to_live();

        let restored = reading.update(Some("synthetic-1"), "stale older tail");
        assert_eq!(restored.text, "latest current tail");
        assert_eq!(restored.edit, Edit::Reset);
        assert!(!reading.is_reading());
    }

    #[test]
    fn frozen_reading_retracts_resolved_guesses_and_stop_clears_the_rest() {
        let sources = ["Program".into(), "Microphone".into()];
        let mut history = PreviewHistory::from("First\n🙂 read");
        history.set_hypothesis(&sources, 0, 100, "program guess");
        history.set_hypothesis(&sources, 1, 100, "mic guess");
        let mut reader = ReadingDisplay::default();
        let live = reader.present(Some("one"), &history, true);
        assert_eq!(
            live.text,
            "First\n🙂 read\nProvisional — Program: program guess\nProvisional — Microphone: mic guess"
        );
        let selection = Selection { start: 7, end: 9 };
        assert!(reader.detach(3, selection));

        assert!(history.resolve_hypothesis(sources.len(), 0, 100));
        history.push("Program: final words");
        let reading = reader.present(Some("one"), &history, true);
        assert_eq!(
            reading.text,
            "First\n🙂 read\nProvisional — Microphone: mic guess"
        );

        let stopped = reader.present(Some("one"), &history, false);
        assert_eq!(stopped.text, "First\n🙂 read");
        assert_eq!(stopped.edit, Edit::ResetReading(14)); // CRLF and the emoji each use two units.
        let snapshot = reader.snapshot().unwrap();
        assert_eq!(
            (snapshot.first_visible_line, snapshot.selection),
            (3, selection)
        );

        reader.jump_to_live();
        let final_view = reader.present(Some("one"), &history, false);
        assert_eq!(final_view.text, "First\n🙂 read\nProgram: final words");
        assert_eq!(final_view.edit, Edit::Reset);
    }

    #[test]
    fn a_late_provisional_row_cannot_cross_an_interval_switch() {
        let sources = ["Microphone".into()];
        let mut old = PreviewHistory::default();
        old.set_hypothesis(&sources, 0, 0, "old guess");
        let mut reader = ReadingDisplay::default();
        assert_eq!(
            reader.present(Some("old"), &old, true).text,
            "Provisional — Microphone: old guess"
        );

        reader.begin_interval("new");
        let mut new = PreviewHistory::default();
        new.set_hypothesis(&sources, 0, 0, "new guess");
        reader.present(Some("new"), &new, true);
        old.set_hypothesis(&sources, 0, 0, "late old revision");
        let paint = reader.present(Some("old"), &old, true);
        assert_eq!(paint.text, "Provisional — Microphone: new guess");
        assert_eq!(paint.edit, Edit::Keep);
    }

    #[test]
    fn provisional_unicode_rows_are_bounded_without_displacing_committed_history() {
        let sources: Vec<_> = (0..16)
            .map(|index| format!("{index:02}{}", "X".repeat(254)))
            .collect();
        let mut history = PreviewHistory::from("confirmed text");
        for source in 0..sources.len() {
            history.set_hypothesis(&sources, source as u16, 0, &"🙂".repeat(MAX_PREVIEW));
        }
        assert_eq!(history.text(), "confirmed text");
        let provisional = history.provisional_text();
        assert!(provisional.len() <= MAX_PROVISIONAL_BYTES);
        assert_eq!(provisional.lines().count(), sources.len());
        for (line, label) in provisional.lines().zip(&sources) {
            assert!(line.starts_with(&format!("{PROVISIONAL_PREFIX}{label}: ")));
            assert!(line.ends_with('🙂'));
        }
    }
}
