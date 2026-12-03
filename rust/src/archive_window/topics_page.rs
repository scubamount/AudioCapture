//! Topic passages and the notes that cite them.
use super::*;
use crate::archive::{NewNoteSource, Note, NoteSource, NoteState, TopicPassage, TopicSummary};
use passage::Bounds;

const FILTER: i32 = 9100;
const TOPICS: i32 = 9101;
pub(super) const PASSAGES: i32 = 9102;
const PASSAGE_TEXT: i32 = 9103;
pub(super) const OPEN: i32 = 9104;
const NOTE_BODY: i32 = 9105;
const SAVE_NOTE: i32 = 9106;
const NOTES: i32 = 9107;
const NOTE_DETAIL: i32 = 9108;
const NOTE_SOURCES: i32 = 9109;
const REVIEW_SOURCE: i32 = 9110;
const REVIEW_CHANGES: i32 = 9111;
const ALL_NOTES: i32 = 9112;
const CLICK: u16 = BN_CLICKED as u16;
const SOURCE_CHANGE: u16 = CBN_SELCHANGE as u16;

pub(super) const CONTROLS: &[(i32, &str)] = &[
    (FILTER, ""),
    (TOPICS, "Topics"),
    (PASSAGES, "Passages"),
    (PASSAGE_TEXT, ""),
    (OPEN, "Open in Recordings"),
    (NOTE_BODY, ""),
    (SAVE_NOTE, "Save note"),
    (NOTES, "Saved notes"),
    (NOTE_DETAIL, ""),
    (NOTE_SOURCES, ""),
    (REVIEW_SOURCE, "Review source"),
    (REVIEW_CHANGES, "Review changes"),
    (ALL_NOTES, "All saved notes"),
];

pub(super) fn control_style(id: i32) -> Option<(&'static str, u32)> {
    let field = WS_TABSTOP | WS_BORDER;
    let reader = field | WS_VSCROLL | (ES_MULTILINE | ES_AUTOVSCROLL | ES_NOHIDESEL) as u32;
    Some(match id {
        FILTER => ("EDIT", field | ES_AUTOHSCROLL as u32),
        TOPICS | PASSAGES | NOTES => (
            "LISTBOX",
            field
                | WS_VSCROLL
                | WS_HSCROLL
                | LBS_NOTIFY
                | controls::LIST_ROWS
                | LBS_NOINTEGRALHEIGHT,
        ),
        PASSAGE_TEXT | NOTE_DETAIL => ("EDIT", reader | ES_READONLY as u32),
        NOTE_BODY => ("EDIT", reader | ES_WANTRETURN as u32),
        NOTE_SOURCES => (
            "COMBOBOX",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32,
        ),
        OPEN | SAVE_NOTE | REVIEW_SOURCE | REVIEW_CHANGES | ALL_NOTES => {
            ("BUTTON", WS_TABSTOP | BS_OWNERDRAW as u32)
        }
        _ => return None,
    })
}

pub(super) fn list(id: i32) -> bool {
    matches!(id, TOPICS | PASSAGES | NOTES)
}

pub(super) fn multiline(id: i32) -> bool {
    matches!(id, PASSAGE_TEXT | NOTE_BODY | NOTE_DETAIL)
}

pub(super) fn combo(id: i32) -> bool {
    id == NOTE_SOURCES
}

#[derive(Default)]
pub(super) struct View {
    has_topics: bool,
    topics: Vec<TopicSummary>,
    passages: Vec<TopicPassage>,
    displayed_passage: Option<String>,
    from_recording: Option<TopicPassage>,
    draft: Option<DraftSource>,
    all_notes: bool,
    notes: Vec<Note>,
    sources: Vec<SourceRow>,
    review: Option<Review>,
}

struct DraftSource {
    recording: String,
    turn: String,
    start_ms: i64,
    end_ms: i64,
    caption: String,
}

#[derive(PartialEq)]
struct SourceRow {
    citation: NoteSource,
    title: String,
}

struct Review {
    note: String,
    revision: i64,
    turns: Vec<Turn>,
    text: String,
}

impl Review {
    fn matches(&self, note: &Note) -> bool {
        self.note == note.id && self.revision == note.revision && note.state == NoteState::Stale
    }
}

fn row_index(h: HWND, id: i32, msg: u32) -> Option<usize> {
    unsafe { SendMessageW(control(h, id), msg, 0, 0) }
        .try_into()
        .ok()
}

fn selected<'a, T>(h: HWND, id: i32, rows: &'a [T]) -> Option<&'a T> {
    rows.get(row_index(h, id, LB_GETCURSEL)?)
}

struct Selection {
    same_id: bool,
    changed: bool,
}

/// Use indices only to read native selection/scroll, then restore exact row identities.
fn sync_list<T: PartialEq>(
    h: HWND,
    id: i32,
    rows: &mut Vec<T>,
    next: Vec<T>,
    key: impl Fn(&T) -> &str,
    caption: impl Fn(&T) -> String,
    prefer: Option<&str>,
) -> Selection {
    let old_index = row_index(h, id, LB_GETCURSEL);
    let old = old_index.and_then(|i| rows.get(i));
    let index = prefer
        .or_else(|| old.map(&key))
        .and_then(|id| next.iter().position(|row| key(row) == id))
        .or_else(|| (!next.is_empty()).then_some(0));
    let new = index.and_then(|i| next.get(i));
    let selection = Selection {
        same_id: old.zip(new).is_some_and(|(a, b)| key(a) == key(b)),
        changed: old != new,
    };
    let list = control(h, id);
    if *rows != next {
        let top = row_index(h, id, LB_GETTOPINDEX)
            .and_then(|i| rows.get(i))
            .and_then(|old_top| next.iter().position(|row| key(row) == key(old_top)));
        unsafe {
            SendMessageW(list, LB_RESETCONTENT, 0, 0);
            for row in &next {
                let row = wide(&caption(row));
                SendMessageW(list, LB_ADDSTRING, 0, row.as_ptr() as _);
            }
            fit_extent(list);
            SendMessageW(list, LB_SETCURSEL, index.unwrap_or(usize::MAX), 0);
            if let Some(first) = top.filter(|_| selection.same_id).or(index) {
                SendMessageW(list, LB_SETTOPINDEX, first, 0);
            }
        }
        *rows = next;
    } else if old_index != index {
        unsafe {
            SendMessageW(list, LB_SETCURSEL, index.unwrap_or(usize::MAX), 0);
            if let Some(index) = index {
                SendMessageW(list, LB_SETTOPINDEX, index, 0);
            }
        }
    }
    selection
}

/// Let the horizontal scroll bar reach the end of the widest row in the list's current font.
fn fit_extent(list: HWND) {
    unsafe {
        let dc = GetDC(list);
        if dc.is_null() {
            return;
        }
        let font = SendMessageW(list, WM_GETFONT, 0, 0);
        let previous_font = if font != 0 {
            SelectObject(dc, font as _)
        } else {
            null_mut()
        };
        let count = SendMessageW(list, LB_GETCOUNT, 0, 0).max(0) as usize;
        let mut extent = 0;
        let mut row = Vec::new();
        for index in 0..count {
            let length = SendMessageW(list, LB_GETTEXTLEN, index, 0);
            if length <= 0 {
                continue;
            }
            row.resize(length as usize + 1, 0u16);
            let n = SendMessageW(list, LB_GETTEXT, index, row.as_mut_ptr() as _);
            let mut size = SIZE { cx: 0, cy: 0 };
            if n > 0 && GetTextExtentPoint32W(dc, row.as_ptr(), n as i32, &mut size) != 0 {
                extent = extent.max(size.cx + 16 * GetDpiForWindow(list).max(96) as i32 / 96);
            }
        }
        if !previous_font.is_null() {
            SelectObject(dc, previous_font);
        }
        ReleaseDC(list, dc);
        SendMessageW(list, LB_SETHORIZONTALEXTENT, extent as usize, 0);
    }
}

/// After a font change (a move to a display with another DPI), re-measure the topic lists.
pub(super) fn fit_extents(h: HWND) {
    for id in [TOPICS, PASSAGES, NOTES] {
        fit_extent(control(h, id));
    }
}

fn local_stamp(ms: i64) -> String {
    format!("{} {}", super::super::day_label(ms), clock(ms))
}

fn topic_caption(topic: &TopicSummary) -> String {
    let unit = if topic.recordings == 1 {
        "recording"
    } else {
        "recordings"
    };
    format!("{} · {} {unit}", topic.phrase, topic.recordings)
}

fn passage_caption(row: &TopicPassage) -> String {
    format!(
        "{} · {} · {}",
        row.title,
        local_stamp(row.started_at),
        passage_time(row.turn.start_ms)
    )
}

fn passage_text(title: &str, started_at: i64, turn: &Turn) -> String {
    format!(
        "{}\r\n{}–{}\r\n\r\n{} · {}",
        edit_text(&turn.text),
        passage_time(turn.start_ms),
        passage_time(turn.end_ms),
        edit_text(title),
        local_stamp(started_at),
    )
}

fn note_caption(note: &Note) -> String {
    if note.state == NoteState::Stale {
        format!("{} · Source changes", note.title)
    } else {
        note.title.clone()
    }
}

fn update_reader(h: HWND, id: i32, text: &str, preserve: bool) {
    let position = preserve.then(|| ReaderPosition::get(h, id));
    label(h, id, text);
    if let Some(position) = position {
        position.restore();
    }
}

fn library_error(error: archive::ArchiveError) -> String {
    use archive::ArchiveError::*;
    match error {
        Invalid(reason) => reason,
        NotFound(_) => "The library item is no longer available.".into(),
        Sql(rusqlite::Error::QueryReturnedNoRows) => {
            "The source passage is no longer available.".into()
        }
        Sql(error) => format!("Could not read or update the library: {error}"),
        Io(error) => format!("Could not open the library file: {error}"),
    }
}

fn entry_value(h: HWND, id: i32) -> String {
    unsafe {
        let edit = control(h, id);
        let mut buffer = vec![0; GetWindowTextLengthW(edit) as usize + 1];
        let count = GetWindowTextW(edit, buffer.as_mut_ptr(), buffer.len() as i32);
        String::from_utf16_lossy(&buffer[..count as usize])
    }
}

fn source_rows(store: &Store, note: &Note) -> FormResult<Vec<SourceRow>> {
    let mut citations = store.note_sources(&note.id).map_err(library_error)?;
    // Match the order of note_review so confirmation can keep the chosen source selected.
    citations.sort_unstable_by(|a, b| (&a.window_id, &a.turn_id).cmp(&(&b.window_id, &b.turn_id)));
    let mut title = String::new();
    let mut rows: Vec<SourceRow> = Vec::with_capacity(citations.len());
    for citation in citations {
        if !rows
            .last()
            .is_some_and(|row| row.citation.window_id == citation.window_id)
        {
            title = store
                .get_window(&citation.window_id)
                .map_err(library_error)?
                .map_or_else(
                    || "Recording unavailable".into(),
                    |w| format!("{} · {}", w.title, local_stamp(w.started_at)),
                );
        }
        rows.push(SourceRow {
            title: format!("{} · {title}", passage_time(citation.start_ms)),
            citation,
        });
    }
    Ok(rows)
}

impl State {
    pub(super) fn load_topics(&mut self, h: HWND) -> FormResult<()> {
        cue(h, FILTER, "Filter topics");
        self.reload_topics(h, true)
    }

    fn reload_topics(&mut self, h: HWND, keep_note: bool) -> FormResult<()> {
        let filter = entry_value(h, FILTER).trim().to_lowercase();
        let mut topics = self.store.topics().map_err(library_error)?;
        let view = &mut self.actions.topics;
        view.has_topics = !topics.is_empty();
        if !filter.is_empty() {
            topics.retain(|row| row.phrase.to_lowercase().contains(&filter));
        }
        sync_list(
            h,
            TOPICS,
            &mut view.topics,
            topics,
            |row| &row.key,
            topic_caption,
            None,
        );
        self.load_topic_passages(h, None)?;
        self.load_topic_notes(h, None, keep_note)
    }

    fn load_topic_passages(&mut self, h: HWND, prefer: Option<&str>) -> FormResult<()> {
        // WM_SETTEXT on a multiline EDIT need not send EN_CHANGE. Capture its *old*
        // displayed source before a refresh or deliberate selection replaces any rows.
        self.bind_draft(h);
        let view = &mut self.actions.topics;
        let mut passages = match selected(h, TOPICS, &view.topics) {
            Some(topic) => self
                .store
                .topic_passages(&topic.key)
                .map_err(library_error)?,
            None => Vec::new(),
        };
        if let Some(from) = &mut view.from_recording {
            if passages.iter().any(|row| row.turn.id == from.turn.id) {
                view.from_recording = None;
            } else if let Some(recording) = self
                .store
                .get_window(&from.turn.window_id)
                .map_err(library_error)?
            {
                from.title = recording.title;
                passages.push(from.clone());
            } else {
                view.from_recording = None;
            }
        }
        let from = view.from_recording.as_ref().map(|row| row.turn.id.as_str());
        let update = sync_list(
            h,
            PASSAGES,
            &mut view.passages,
            passages,
            |row| &row.turn.id,
            |row| {
                let caption = passage_caption(row);
                if from == Some(row.turn.id.as_str()) {
                    format!("From Recordings · {caption}")
                } else {
                    caption
                }
            },
            prefer,
        );
        if update.changed {
            self.show_topic_passage(h, update.same_id);
        }
        self.topic_passage_buttons(h);
        Ok(())
    }

    pub(in crate::archive_window) fn enter_topics_from(
        &mut self,
        h: HWND,
        from: Option<&Turn>,
    ) -> FormResult<()> {
        let Some(turn) = from else { return Ok(()) };
        self.bind_draft(h);
        let view = &mut self.actions.topics;
        if let Some(i) = view.passages.iter().position(|row| row.turn.id == turn.id) {
            unsafe { SendMessageW(control(h, PASSAGES), LB_SETCURSEL, i, 0) };
            self.show_topic_passage(h, false);
            return Ok(());
        }
        // Respect the filter. Prefer an actual association when one of this recording's
        // visible topics contains the exact turn; membership in a recording isn't enough.
        let topics = self
            .store
            .recording_topics(&turn.window_id)
            .map_err(library_error)?;
        let current = row_index(h, TOPICS, LB_GETCURSEL);
        for (i, topic) in view.topics.iter().enumerate() {
            if Some(i) == current
                || !topics
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&topic.phrase))
            {
                continue;
            }
            let rows = self
                .store
                .topic_passages(&topic.key)
                .map_err(library_error)?;
            if rows.iter().any(|row| row.turn.id == turn.id) {
                view.from_recording = None;
                unsafe { SendMessageW(control(h, TOPICS), LB_SETCURSEL, i, 0) };
                sync_list(
                    h,
                    PASSAGES,
                    &mut view.passages,
                    rows,
                    |row| &row.turn.id,
                    passage_caption,
                    Some(&turn.id),
                );
                self.show_topic_passage(h, false);
                self.topic_passage_buttons(h);
                return self.load_topic_notes(h, None, false);
            }
        }
        let recording = self
            .store
            .get_window(&turn.window_id)
            .map_err(library_error)?
            .ok_or("The source recording is no longer available.")?;
        view.from_recording = Some(TopicPassage {
            title: recording.title,
            started_at: recording.started_at,
            turn: turn.clone(),
        });
        self.load_topic_passages(h, Some(&turn.id))
    }

    fn show_topic_passage(&mut self, h: HWND, preserve: bool) {
        let view = &mut self.actions.topics;
        let passage = selected(h, PASSAGES, &view.passages);
        view.displayed_passage = passage.map(|row| row.turn.id.clone());
        let text = passage.map_or_else(String::new, |row| {
            passage_text(&row.title, row.started_at, &row.turn)
        });
        update_reader(h, PASSAGE_TEXT, &text, preserve);
    }

    fn topic_passage_buttons(&self, h: HWND) {
        let view = &self.actions.topics;
        let passage = selected(h, PASSAGES, &view.passages).is_some();
        enable(h, PASSAGE_TEXT, passage);
        enable(h, OPEN, passage);
        enable(h, NOTE_BODY, passage || view.draft.is_some());
        enable(h, SAVE_NOTE, passage || view.draft.is_some());
    }

    fn bind_draft(&mut self, h: HWND) {
        let view = &mut self.actions.topics;
        if unsafe { GetWindowTextLengthW(control(h, NOTE_BODY)) } == 0 {
            view.draft = None;
        } else if view.draft.is_none()
            && let Some(id) = &view.displayed_passage
            && let Some(row) = view.passages.iter().find(|row| row.turn.id == *id)
        {
            view.draft = Some(DraftSource {
                recording: row.turn.window_id.clone(),
                turn: row.turn.id.clone(),
                start_ms: row.turn.start_ms,
                end_ms: row.turn.end_ms,
                caption: format!("Cites {} · {}", passage_time(row.turn.start_ms), row.title),
            });
        }
    }

    fn save_topic_note(&mut self, h: HWND) -> FormResult<()> {
        self.bind_draft(h);
        let body = entry_value(h, NOTE_BODY);
        if body.trim().is_empty() {
            return Err("Enter your note before saving.".into());
        }
        let source = self
            .actions
            .topics
            .draft
            .as_ref()
            .ok_or("Choose a passage before writing a note.")?;
        // A historical passage can still be cited exactly, but a removed one cannot.
        self.store.cited_turn(&source.recording, &source.turn).map_err(|err| match err {
            archive::ArchiveError::Sql(rusqlite::Error::QueryReturnedNoRows) =>
                "The draft's source is no longer available. Clear the draft to choose another passage.".into(),
            other => library_error(other),
        })?;
        let note = self
            .store
            .create_note(
                "",
                body.trim(),
                &[NewNoteSource {
                    window_id: &source.recording,
                    turn_id: &source.turn,
                    start_ms: source.start_ms,
                    end_ms: source.end_ms,
                }],
            )
            .map_err(library_error)?;
        label(h, NOTE_BODY, "");
        self.actions.topics.draft = None;
        self.topic_passage_buttons(h);
        self.load_topic_notes(h, Some(&note.id), true)?;
        label(h, STATUS, "Note saved with its source passage.");
        Ok(())
    }

    fn load_topic_notes(&mut self, h: HWND, prefer: Option<&str>, keep: bool) -> FormResult<()> {
        let view = &mut self.actions.topics;
        let mut notes = if view.all_notes {
            self.store.all_topic_notes().map_err(library_error)?
        } else {
            match selected(h, TOPICS, &view.topics) {
                Some(topic) => self.store.topic_notes(&topic.key).map_err(library_error)?,
                None => Vec::new(),
            }
        };
        let desired =
            prefer.or_else(|| selected(h, NOTES, &view.notes).map(|note| note.id.as_str()));
        if keep
            && !view.all_notes
            && let Some(id) = desired
            && !notes.iter().any(|note| note.id == id)
        {
            let all = self.store.all_topic_notes().map_err(library_error)?;
            if all.iter().any(|note| note.id == id) {
                view.all_notes = true;
                notes = all;
            }
        }
        let selection = sync_list(
            h,
            NOTES,
            &mut view.notes,
            notes,
            |note| &note.id,
            note_caption,
            prefer,
        );
        label(
            h,
            ALL_NOTES,
            if view.all_notes {
                "Notes for topic"
            } else {
                "All saved notes"
            },
        );
        self.show_topic_note(h, selection.changed, selection.same_id)
    }

    fn show_topic_note(&mut self, h: HWND, redraw: bool, preserve: bool) -> FormResult<()> {
        let view = &mut self.actions.topics;
        let note = selected(h, NOTES, &view.notes);
        let (next, source_error) =
            match note.map_or(Ok(Vec::new()), |note| source_rows(&self.store, note)) {
                Ok(rows) => (rows, None),
                Err(error) => (Vec::new(), Some(error)),
            };
        let cleared_review = view.review.as_ref().is_some_and(|review| {
            source_error.is_some() || !note.is_some_and(|note| review.matches(note))
        });
        if cleared_review {
            view.review = None;
        }
        if redraw || cleared_review {
            if let Some(review) = &view.review {
                update_reader(h, NOTE_DETAIL, &review.text, preserve);
            } else {
                let detail = note.map_or_else(String::new, |note| {
                    format!(
                        "{}{}\r\n\r\n{}",
                        edit_text(&note.title),
                        if note.state == NoteState::Stale {
                            "\r\nSources have changed."
                        } else {
                            ""
                        },
                        edit_text(&note.body),
                    )
                });
                update_reader(h, NOTE_DETAIL, &detail, preserve);
            }
        }
        if view.sources != next {
            let old = row_index(h, NOTE_SOURCES, CB_GETCURSEL).and_then(|i| view.sources.get(i));
            let index = old
                .and_then(|old| {
                    next.iter().position(|row| {
                        row.citation.note_id == old.citation.note_id
                            && row.citation.window_id == old.citation.window_id
                            && row.citation.turn_id == old.citation.turn_id
                    })
                })
                .unwrap_or(0);
            options(
                h,
                NOTE_SOURCES,
                next.iter().map(|row| row.title.as_str()),
                index,
            );
        }
        let has_sources = !next.is_empty();
        enable(h, NOTE_DETAIL, note.is_some());
        enable(h, NOTE_SOURCES, has_sources);
        enable(
            h,
            REVIEW_SOURCE,
            has_sources && row_index(h, NOTE_SOURCES, CB_GETCURSEL).is_some(),
        );
        enable(
            h,
            REVIEW_CHANGES,
            has_sources && note.is_some_and(|note| note.state == NoteState::Stale),
        );
        label(
            h,
            REVIEW_CHANGES,
            if view.review.is_some() {
                "Confirm sources"
            } else {
                "Review changes"
            },
        );
        view.sources = next;
        source_error.map_or(Ok(()), Err)
    }

    fn review_topic_note(&mut self, h: HWND) -> FormResult<()> {
        let view = &mut self.actions.topics;
        let note = selected(h, NOTES, &view.notes)
            .filter(|note| note.state == NoteState::Stale)
            .ok_or("Choose a note with changed sources.")?;
        if let Some(review) = view.review.take().filter(|review| review.matches(note)) {
            let selected =
                row_index(h, NOTE_SOURCES, CB_GETCURSEL).and_then(|i| review.turns.get(i));
            if let Err(error) =
                self.store
                    .confirm_note(&review.note, review.revision, &review.turns)
            {
                self.show_topic_note(h, true, false)?;
                return Err(library_error(error));
            }
            self.load_topic_notes(h, Some(&review.note), true)?;
            if let Some(turn) = selected
                && let Some(index) = self.actions.topics.sources.iter().position(|row| {
                    row.citation.turn_id == turn.id && row.citation.window_id == turn.window_id
                })
            {
                choose(h, NOTE_SOURCES, index);
            }
            label(h, STATUS, "Note sources confirmed.");
        } else {
            let turns = self.store.note_review(&note.id).map_err(library_error)?;
            if turns.is_empty() {
                return Err("This note has no sources to review.".into());
            }
            let mut text =
                "Review each current passage before confirming the note's sources:".to_string();
            for turn in &turns {
                let recording = self
                    .store
                    .get_window(&turn.window_id)
                    .map_err(library_error)?
                    .ok_or("A source recording is no longer available.")?;
                text.push_str("\r\n\r\n");
                text.push_str(&passage_text(&recording.title, recording.started_at, turn));
            }
            update_reader(h, NOTE_DETAIL, &text, false);
            label(h, REVIEW_CHANGES, "Confirm sources");
            view.review = Some(Review {
                note: note.id.clone(),
                revision: note.revision,
                turns,
                text,
            });
        }
        Ok(())
    }

    pub(super) fn topic_action(&mut self, h: HWND, id: i32, code: u16) -> FormResult<bool> {
        match (id, code) {
            (FILTER, EN_CHANGE) => {
                self.actions.topics.from_recording = None;
                self.reload_topics(h, false)?;
            }
            (TOPICS, LBN_SELCHANGE) => {
                self.actions.topics.from_recording = None;
                self.actions.topics.all_notes = false;
                self.load_topic_passages(h, None)?;
                self.load_topic_notes(h, None, false)?;
            }
            (PASSAGES, LBN_SELCHANGE) => {
                self.bind_draft(h);
                self.show_topic_passage(h, false);
                self.topic_passage_buttons(h);
            }
            (OPEN, CLICK) => {
                let row = selected(h, PASSAGES, &self.actions.topics.passages)
                    .ok_or("Select a passage first.")?;
                self.open_turn(h, row.turn.clone())?;
            }
            (NOTE_BODY, EN_CHANGE) => {
                self.bind_draft(h);
                self.topic_passage_buttons(h);
            }
            (SAVE_NOTE, CLICK) => self.save_topic_note(h)?,
            (NOTES, LBN_SELCHANGE) => self.show_topic_note(h, true, false)?,
            (NOTE_SOURCES, SOURCE_CHANGE) => {
                enable(
                    h,
                    REVIEW_SOURCE,
                    row_index(h, NOTE_SOURCES, CB_GETCURSEL).is_some(),
                );
            }
            (REVIEW_SOURCE, CLICK) => {
                let row = row_index(h, NOTE_SOURCES, CB_GETCURSEL)
                    .and_then(|i| self.actions.topics.sources.get(i))
                    .ok_or("Select a note source first.")?;
                let turn = self
                    .store
                    .current_citation(&row.citation)
                    .map_err(library_error)?;
                self.open_turn(h, turn)?;
            }
            (REVIEW_CHANGES, CLICK) => self.review_topic_note(h)?,
            (ALL_NOTES, CLICK) => {
                self.actions.topics.all_notes = !self.actions.topics.all_notes;
                self.load_topic_notes(h, None, false)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(in crate::archive_window) fn focus_topics(&self, h: HWND) {
        let view = &self.actions.topics;
        let id = if view.all_notes && !view.notes.is_empty() {
            NOTES
        } else if view.from_recording.is_some() {
            PASSAGES
        } else if !view.topics.is_empty() {
            TOPICS
        } else if view.draft.is_some() {
            NOTE_BODY
        } else {
            FILTER
        };
        unsafe { SetFocus(control(h, id)) };
    }
}

struct Layout {
    filter: Bounds,
    topics: Bounds,
    passages: Bounds,
    passage_text: Bounds,
    open: Bounds,
    draft: Bounds,
    save: Bounds,
    notes: Bounds,
    detail: Bounds,
    sources: Bounds,
    review_source: Bounds,
    review: Bounds,
    all_notes: Bounds,
}

const INSET: i32 = 24;
const HEADER: i32 = 132;
const BUTTON: i32 = 26;
const GAP: i32 = 6;
const FILTER_LABEL_W: i32 = 54;
const OPEN_W: i32 = 176;

impl Layout {
    fn new(width: i32, height: i32) -> Self {
        let width = (width - 2 * INSET).max(24);
        let bottom = height - 54;
        let rect = Bounds::new;
        let pair = |x, y, w, h| {
            let left = (w - GAP) / 2;
            (
                rect(x, y, left, h),
                rect(x + left + GAP, y, w - left - GAP, h),
            )
        };
        let wide = width >= 700;
        let (left, notes_x, notes_w) = if wide {
            let left = (width / 3).min(410);
            (left, INSET + left + 16, width - left - 16)
        } else {
            (width, INSET, width)
        };
        let tight = width < 480;
        let filter_start = INSET + if tight { 100 } else { 0 } + FILTER_LABEL_W + GAP;
        let filter = rect(
            filter_start,
            if tight { 63 } else { HEADER },
            (INSET + left - filter_start).max(1),
            BUTTON,
        );
        // The tight header keeps its filter beside the title, so its lists start higher.
        let list_top = if tight { 156 } else { HEADER + BUTTON + 20 };
        let review_y = (bottom - BUTTON).max(list_top + 70);
        if wide {
            // The full-height topic list is the master. All passages, their reader
            // and the topic's notes share one detail pane, not two narrow lists.
            let x = notes_x;
            let w = notes_w;
            let pass_y = HEADER + 21;
            let content = (review_y - pass_y - 54).max(4);
            let pass_h = content / 4;
            let reader_y = pass_y + pass_h + 4;
            let reader_h = content / 4;
            let draft_y = reader_y + reader_h + 22;
            let draft_h = (content / 6).clamp(1, 80);
            let notes_y = draft_y + draft_h + 22;
            let notes_h = (review_y - notes_y - 6).max(1);
            let notes_list_w = (w * 2 / 5).min(300);
            let source_w = w - 136 - 142 - 2 * GAP;
            Self {
                filter,
                topics: rect(INSET, list_top, left, (review_y - list_top - GAP).max(1)),
                passages: rect(x, pass_y, w, pass_h.max(1)),
                passage_text: rect(x, reader_y, w - OPEN_W - GAP, reader_h.max(1)),
                open: rect(
                    x + w - OPEN_W,
                    reader_y,
                    OPEN_W,
                    BUTTON.min(reader_h.max(1)),
                ),
                draft: rect(x, draft_y, w - 106, draft_h),
                save: rect(x + w - 100, draft_y, 100, BUTTON.min(draft_h)),
                notes: rect(x, notes_y, notes_list_w, notes_h),
                detail: rect(
                    x + notes_list_w + GAP,
                    notes_y,
                    w - notes_list_w - GAP,
                    notes_h,
                ),
                sources: rect(x, review_y, source_w, BUTTON),
                review_source: rect(x + source_w + GAP, review_y, 136, BUTTON),
                review: rect(x + w - 142, review_y, 142, BUTTON),
                all_notes: rect(INSET, review_y, left, BUTTON),
            }
        } else {
            // Pair short lists and notes at narrow widths; the native fields scroll independently.
            let source_y = review_y - BUTTON - 4;
            let (sources, review_source) = pair(notes_x, source_y, notes_w, BUTTON);
            let (review, all_notes) = pair(notes_x, review_y, notes_w, BUTTON);
            let row_h = ((source_y - list_top - 32) / 4).max(1);
            let (topics, passages) = pair(INSET, list_top, left, row_h);
            let preview_y = list_top + row_h + 4;
            let open_w = OPEN_W.min((left - GAP) * 2 / 3);
            let note_y = preview_y + row_h + 20;
            let (draft, notes) = pair(INSET, note_y, left, row_h);
            let detail_y = note_y + row_h + 4;
            Self {
                filter,
                topics,
                passages,
                passage_text: rect(INSET, preview_y, left - open_w - GAP, row_h),
                open: rect(INSET + left - open_w, preview_y, open_w, row_h.min(BUTTON)),
                draft,
                save: rect(draft.x, detail_y, draft.w.min(100), row_h.min(BUTTON)),
                notes,
                detail: rect(notes.x, detail_y, notes.w, row_h),
                sources,
                review_source,
                review,
                all_notes,
            }
        }
    }
}

impl State {
    pub(super) fn layout_topics(
        &self,
        h: HWND,
        width: i32,
        height: i32,
        put: &mut impl FnMut(i32, i32, i32, i32, i32),
    ) {
        let r = Layout::new(width, height);
        for (id, bounds) in [
            (FILTER, r.filter),
            (TOPICS, r.topics),
            (PASSAGES, r.passages),
            (PASSAGE_TEXT, r.passage_text),
            (OPEN, r.open),
            (NOTE_BODY, r.draft),
            (SAVE_NOTE, r.save),
            (NOTES, r.notes),
            (NOTE_DETAIL, r.detail),
            (NOTE_SOURCES, r.sources),
            (REVIEW_SOURCE, r.review_source),
            (REVIEW_CHANGES, r.review),
            (ALL_NOTES, r.all_notes),
        ] {
            put(id, bounds.x, bounds.y, bounds.w, bounds.h);
        }
        unsafe {
            let drop_width = (width - r.sources.x - INSET).max(1);
            SendMessageW(
                control(h, NOTE_SOURCES),
                CB_SETDROPPEDWIDTH,
                scaled(self.dpi, drop_width) as _,
                0,
            );
        }
    }

    pub(in super::super) fn draw_topics(&self, hdc: HDC, width: i32, height: i32) {
        let r = Layout::new(width, height);
        let view = &self.actions.topics;
        let width = width - 2 * INSET;
        let lines = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
        let tight = r.filter.y < HEADER;
        let filter_label_x = r.filter.x - FILTER_LABEL_W - GAP;
        let title_w = if tight {
            filter_label_x - INSET - GAP
        } else {
            width
        };
        text(
            hdc,
            "Topics",
            INSET,
            if tight { 56 } else { 66 },
            title_w,
            40,
            self.title,
            paper(),
            lines,
        );
        text(
            hdc,
            "Filter",
            filter_label_x,
            r.filter.y,
            FILTER_LABEL_W,
            r.filter.h,
            self.bold,
            paper(),
            lines,
        );
        let description = if !view.has_topics {
            "Topics appear here once a recording has a transcript."
        } else if view.topics.is_empty() {
            "No topics match this filter."
        } else {
            "Browse recording passages and save cited notes."
        };
        if tight {
            text(
                hdc,
                description,
                INSET,
                92,
                width,
                42,
                self.font,
                mist(),
                DT_LEFT | DT_WORDBREAK,
            );
        } else {
            text(
                hdc,
                description,
                INSET,
                104,
                width,
                20,
                self.font,
                mist(),
                lines,
            );
        }
        let section =
            |s, b: Bounds| text(hdc, s, b.x, b.y - 19, b.w, 19, self.bold, paper(), lines);
        section("Topic phrases", r.topics);
        section(
            if view.passages.is_empty() {
                "No passages"
            } else {
                "Passages"
            },
            r.passages,
        );
        section(
            view.draft
                .as_ref()
                .map_or("New note", |draft| &draft.caption),
            r.draft,
        );
        let notes = match (view.all_notes, view.notes.is_empty()) {
            (true, true) => "No saved notes yet",
            (true, false) => "All saved notes",
            (false, true) => "No notes for topic",
            (false, false) => "Notes for topic",
        };
        section(notes, r.notes);
        if r.notes.y == r.detail.y {
            section(
                if view.review.is_some() {
                    "Sources to confirm"
                } else {
                    "Note details"
                },
                r.detail,
            );
        }
    }
}
