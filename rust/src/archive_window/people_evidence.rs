//! Native People browser. Selecting a profile or example reads metadata only.
use super::*;
use crate::archive::voices::VoiceExample;
use crate::archive_window::player::{VoiceOutput, VoiceRequest};
use std::fmt::Write as _;

pub(super) const PROFILE: i32 = 9070;
pub(super) const EXAMPLES: i32 = 9071;
pub(super) const PASSAGE: i32 = 9072;
pub(super) const RAW: i32 = 9073;
pub(super) const ISOLATED: i32 = 9074;
pub(super) const DESTINATION: i32 = 9075;
pub(super) const ASSIGN: i32 = 9076;
pub(super) const UNASSIGN: i32 = 9077;
pub(super) const FORGET: i32 = 9078;
pub(super) const HISTORY: i32 = 9079;
pub(super) const STOP_VOICE: i32 = 9080;
pub(super) const SWITCH: i32 = 9081;
pub(super) const MODEL_STATUS: i32 = 9082;
pub(super) const PROFILE_LABEL: i32 = 9083;
pub(super) const EXAMPLES_LABEL: i32 = 9084;
pub(super) const HISTORY_LABEL: i32 = 9085;
pub(super) const UNDO_MERGE: i32 = 9086;
pub(super) const USAGE: i32 = 9087;
const PAGE_ROWS: usize = 100;

pub(super) const CONTROLS: &[(i32, &str)] = &[
    (SWITCH, "Profiles and suggestions"),
    (MODEL_STATUS, ""),
    (PROFILE_LABEL, "Profile / candidate"),
    (PROFILE, ""),
    (EXAMPLES_LABEL, "Retained examples"),
    (EXAMPLES, "Retained voice examples"),
    (HISTORY_LABEL, "Details and history"),
    (HISTORY, ""),
    (RAW, "Listen raw"),
    (ISOLATED, "Listen isolated"),
    (STOP_VOICE, "Stop"),
    (PASSAGE, "Open linked passage"),
    (DESTINATION, ""),
    (ASSIGN, "Assign / reassign"),
    (UNASSIGN, "Unassign"),
    (FORGET, "Forget example…"),
    (UNDO_MERGE, "Undo latest merge…"),
    (USAGE, ""),
];

#[derive(Default)]
pub(super) struct View {
    filter: Option<String>,
    selected: Option<String>,
    last_forgotten: Option<String>,
    offset: usize,
    more: bool,
    row_width: i32, // logical pixels, rescaled with the native list font
    rows: Vec<VoiceExample>,
    pub(super) managing: bool,
    chosen_view: Option<bool>,
    pending: Option<(VoiceRequest, bool)>,
    output: Option<VoiceOutput>,
    status: Option<Receiver<String>>,
}

impl View {
    pub(super) fn listening(&self) -> bool {
        self.pending.is_some() || self.output.is_some()
    }
    pub(super) fn stop(&mut self) {
        self.pending = None; // cancels the process and drops its private result channel
        self.output = None; // releases the selected device and PCM buffer
    }
    fn example(&self) -> Option<&VoiceExample> {
        let id = self.selected.as_ref()?;
        self.rows.iter().find(|row| &row.id == id)
    }
}

fn profile_label(p: &Person) -> String {
    let kind = match p.state {
        PersonState::Confirmed => "reviewed profile",
        PersonState::Inferred => "inferred profile",
        PersonState::Suggested => "candidate profile",
        PersonState::Unknown => "unconfirmed profile",
    };
    format!("{} ({kind})", p.display_name)
}

fn association(state: &str) -> &str {
    match state {
        "candidate" => "Candidate example (automatic)",
        "matched" => "Automatic match (provisional)",
        "manual" => "Corrected by review",
        "unassigned" => "Unassigned by review",
        "pending" => "Pending (no confident match)",
        _ => "Uncertain association",
    }
}

fn timestamp(frame: u64) -> String {
    let ms = (frame / 48) as i64; // source's original 48 kHz capture clock
    format!("{}.{:03}", clock_ms(ms), ms % 1000)
}

fn row_label(row: &VoiceExample, profile: &str) -> String {
    format!(
        "{}–{}  |  {}  |  {}  |  {}",
        timestamp(row.first),
        timestamp(row.end),
        row.source,
        association(&row.state),
        profile
    )
}

fn append_history(text: &mut String, events: Vec<String>) {
    if events.is_empty() {
        text.push_str("No changes recorded.\r\n");
    }
    for event in events {
        if let Some((time, rest)) = event.split_once(" | ")
            && let Ok(ms) = time.parse::<i64>()
        {
            let _ = write!(text, "{} {} | {rest}\r\n", day_label(ms), clock(ms));
        } else {
            let _ = write!(text, "{event}\r\n");
        }
    }
}

impl State {
    pub(super) fn layout_people(
        &self,
        h: HWND,
        left: i32,
        width: i32,
        ht: i32,
        mut put: impl FnMut(i32, i32, i32, i32, i32),
    ) {
        for id in [PROFILE, DESTINATION, SECOND, TARGET] {
            unsafe {
                SendMessageW(
                    control(h, id),
                    CB_SETDROPPEDWIDTH,
                    scaled(self.dpi, width.min(640)) as _,
                    0,
                )
            };
        }
        unsafe {
            SendMessageW(
                control(h, EXAMPLES),
                LB_SETHORIZONTALEXTENT,
                scaled(self.dpi, self.actions.voices.row_width) as _,
                0,
            );
        }
        let right = left + width;
        // Size from the real fonts: fixed widths clipped captions and let the usage
        // line overlap the heading at larger text sizes.
        let dc = unsafe { GetDC(h) };
        let heading = if dc.is_null() {
            96
        } else {
            text_width(dc, "People", self.title) // the heading font is created at 96 DPI
        };
        let button = |caption: &str| {
            let device = if dc.is_null() {
                scaled(self.dpi, caption.chars().count() as i32 * 8)
            } else {
                text_width(dc, caption, self.search_font)
            };
            logical(self.dpi, device) + 24
        };
        let toggle = button("Profiles and suggestions")
            .max(button("Voice evidence"))
            .min(width / 2);
        let undo_w = button("Undo latest merge…").max(152);
        let assign_w = button("Assign / reassign").max(122);
        let unassign_w = button("Unassign").max(80);
        let forget_w = button("Forget example…").max(120);
        if !dc.is_null() {
            unsafe { ReleaseDC(h, dc) };
        }
        put(SWITCH, right - toggle, 65, toggle, 29);
        let usage_x = left + heading + 14;
        put(
            USAGE,
            usage_x,
            72,
            (right - toggle - 8 - usage_x).max(1),
            20,
        );
        put(MODEL_STATUS, left, 99, width, 23);
        let bottom = ht - 54; // shared status is below this line
        if self.actions.voices.managing {
            let half = (width - 8) / 2;
            put(PICK, left, 128, width, 28);
            let detail_h = ((bottom - 220) / 3).clamp(36, 86);
            put(DETAIL, left, 161, width, detail_h);
            let y = 167 + detail_h;
            let approve_w = ((width - undo_w - 16) / 2).clamp(1, 100);
            put(ACCEPT, left, y, approve_w, 28);
            put(REJECT, left + approve_w + 8, y, approve_w, 28);
            put(UNDO_MERGE, right - undo_w, y, undo_w, 28);
            put(SECOND, left, y + 34, half, 28);
            put(TARGET, left + half + 8, y + 34, width - half - 8, 28);
            let entry_w = (width / 3).min(260);
            put(ENTRY, left, y + 68, entry_w, 28);
            let bw = (width - entry_w - 18) / 3;
            for (n, id) in [RENAME, MENTIONS, MERGE].into_iter().enumerate() {
                put(id, left + entry_w + 6 + n as i32 * (bw + 6), y + 68, bw, 28);
            }
            put(HISTORY_LABEL, left, y + 102, width, 19);
            put(HISTORY, left, y + 122, width, (bottom - y - 122).max(1));
            return;
        }
        let filter_w = (width - 88) / 2;
        put(PROFILE_LABEL, left, 124, width, 19);
        put(PROFILE, left, 145, filter_w, 28);
        put(ENTRY, left + filter_w + 6, 145, width - filter_w - 88, 28);
        put(RENAME, right - 76, 145, 76, 28);

        let split = width >= 730;
        let correction_y = bottom - 29;
        let listen_y = correction_y - if split { 35 } else { 70 };
        let list_y = 198;
        let pane_bottom = listen_y - 7;
        let pane_w = if split { (width - 10) / 2 } else { width };
        let list_h = if split {
            pane_bottom - list_y
        } else {
            (pane_bottom - list_y - 25) * 45 / 100
        };
        if self.actions.voices.offset != 0 || self.actions.voices.more {
            put(EXAMPLES_LABEL, left, 177, pane_w - 142, 19);
            put(NEWER, left + pane_w - 139, 174, 76, 23);
            put(OLDER, left + pane_w - 59, 174, 59, 23);
        } else {
            put(EXAMPLES_LABEL, left, 177, pane_w, 19);
        }
        put(EXAMPLES, left, list_y, pane_w, list_h.max(1));
        let (hx, hy, hw) = if split {
            (left + pane_w + 10, 177, width - pane_w - 10)
        } else {
            (left, list_y + list_h.max(1) + 4, width)
        };
        put(HISTORY_LABEL, hx, hy, hw, 19);
        put(HISTORY, hx, hy + 21, hw, (pane_bottom - hy - 21).max(1));

        let unit = (width - 18) / 10;
        let mut x = left;
        for (id, count) in [(RAW, 2), (ISOLATED, 3), (STOP_VOICE, 1)] {
            put(id, x, listen_y, unit * count, 29);
            x += unit * count + 6;
        }
        put(PASSAGE, x, listen_y, right - x, 29);
        if split {
            let target_w = (width - assign_w - unassign_w - forget_w - 18).max(80);
            let mut x = left + target_w + 6;
            put(DESTINATION, left, correction_y, target_w, 29);
            put(ASSIGN, x, correction_y, assign_w, 29);
            x += assign_w + 6;
            put(UNASSIGN, x, correction_y, unassign_w, 29);
            x += unassign_w + 6;
            put(FORGET, x, correction_y, (right - x).max(1), 29);
        } else {
            let assign_w = assign_w.max(126);
            let forget_w = forget_w.max(144);
            put(
                DESTINATION,
                left,
                correction_y - 35,
                (width - assign_w - 6).max(1),
                29,
            );
            put(ASSIGN, right - assign_w, correction_y - 35, assign_w, 29);
            put(UNASSIGN, left, correction_y, unassign_w.max(96), 29);
            put(FORGET, right - forget_w, correction_y, forget_w, 29);
        }
    }

    pub(in crate::archive_window) fn check_people_models(&mut self, h: HWND) {
        if self
            .actions
            .voices
            .status
            .as_ref()
            .is_some_and(|rx| matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            return;
        }
        self.actions.voices.status = None;
        let (send, recv) = mpsc::channel();
        match std::thread::Builder::new()
            .name("people-model-status".into())
            .spawn(move || {
                let _ = send.send(crate::voice_models::model_status());
            }) {
            Ok(_) => {
                self.actions.voices.status = Some(recv);
                label(h, MODEL_STATUS, "Checking installed local People models…");
            }
            Err(_) => label(h, MODEL_STATUS, "Model status unavailable. See Settings."),
        }
    }

    pub(super) fn tick_people(&mut self, h: HWND) {
        let voices = &mut self.actions.voices;
        if let Some(status) = &voices.status {
            match status.try_recv() {
                Ok(s) => {
                    voices.status = None;
                    let line = match s.as_str() {
                        "ready" => "Local models ready. Matches do not establish identity.",
                        "missing" => "People models not installed. See Settings.",
                        "invalid" => "People models need repair. See Settings.",
                        _ => "Model status unavailable. Raw examples still work.",
                    };
                    label(h, MODEL_STATUS, line);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    voices.status = None;
                    label(h, MODEL_STATUS, "Cannot check local models. See Settings.");
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if !voices.listening() {
            return;
        }
        if self.tab != Tab::People || unsafe { IsWindowVisible(h) } == 0 {
            voices.stop();
            enable(h, STOP_VOICE, false);
            return;
        }
        if let Some((request, isolated)) = &voices.pending {
            let isolated = *isolated;
            let response = match request.result.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("The local clip worker stopped unexpectedly.".into())
                }
                Ok(result) => result,
            };
            voices.pending = None;
            match response.and_then(VoiceOutput::play) {
                Ok(output) => {
                    voices.output = Some(output);
                    label(
                        h,
                        STATUS,
                        if isolated {
                            "Playing isolated example (local Focus)."
                        } else {
                            "Playing raw retained example."
                        },
                    );
                }
                Err(error) => {
                    label(h, STATUS, &error);
                    enable(h, STOP_VOICE, false);
                }
            }
        } else if voices.output.as_mut().is_some_and(VoiceOutput::finished) {
            voices.output = None;
            enable(h, STOP_VOICE, false);
            label(h, STATUS, "Voice playback finished.");
        }
    }

    pub(super) fn load_people(&mut self, h: HWND) -> FormResult<()> {
        self.read_people(h, false)
    }

    pub(super) fn refresh_people(&mut self, h: HWND) -> FormResult<()> {
        let history = ReaderPosition::get(h, HISTORY);
        let detail = ReaderPosition::get(h, DETAIL);
        if let Err(error) = self.read_people(h, true) {
            self.invalidate_people(h);
            return Err(error);
        }
        history.restore();
        detail.restore();
        Ok(())
    }

    fn read_people(&mut self, h: HWND, preserve: bool) -> FormResult<()> {
        let person_id = |id, skip| {
            index(h, id)
                .checked_sub(skip)
                .and_then(|i| self.actions.people.get(i))
                .map(|p| p.id.clone())
        };
        let retained = preserve.then(|| {
            (
                person_id(SECOND, 0),
                person_id(TARGET, 1),
                person_id(DESTINATION, 1),
                self.actions
                    .review
                    .get(index(h, PICK))
                    .map(|s| s.id.clone()),
                self.actions
                    .voices
                    .rows
                    .get(
                        unsafe { SendMessageW(control(h, EXAMPLES), LB_GETTOPINDEX, 0, 0) }.max(0)
                            as usize,
                    )
                    .map(|row| row.id.clone()),
            )
        });
        if !preserve {
            self.actions.voices.stop();
        }
        self.actions.people = self.store.list_people().map_err(message)?;
        self.actions.review = self.store.review_queue().map_err(message)?;
        self.pending_suggestions = self.actions.review.len();
        let (count, pcm_bytes) = self.store.voice_usage(None).map_err(message)?;
        label(
            h,
            USAGE,
            &format!(
                "All People: {count} clips · {} raw PCM",
                byte_size(pcm_bytes)
            ),
        );
        if self
            .actions
            .voices
            .filter
            .as_ref()
            .is_some_and(|id| !self.actions.people.iter().any(|p| &p.id == id))
        {
            self.actions.voices.filter = None;
            self.actions.voices.offset = 0;
        }
        let view = &mut self.actions.voices;
        let mut rows = self
            .store
            .voice_examples_page(view.filter.as_deref(), view.offset, PAGE_ROWS + 1)
            .map_err(message)?;
        if rows.is_empty() && view.offset != 0 {
            // The end page can disappear if this or another reviewer forgets its last example.
            view.offset = 0;
            rows = self
                .store
                .voice_examples_page(view.filter.as_deref(), 0, PAGE_ROWS + 1)
                .map_err(message)?;
        }
        view.more = rows.len() > PAGE_ROWS;
        rows.truncate(PAGE_ROWS);
        view.rows = rows;
        let people = &self.actions.people;
        let voices = &mut self.actions.voices;
        voices.managing = voices.chosen_view.unwrap_or(
            voices.filter.is_none()
                && voices.rows.is_empty()
                && (!people.is_empty() || !self.actions.review.is_empty()),
        );
        label(
            h,
            SWITCH,
            if voices.managing {
                "Voice evidence"
            } else {
                "Profiles and suggestions"
            },
        );
        let mut counts = HashMap::new();
        for p in people {
            *counts.entry(p.display_name.as_str()).or_insert(0usize) += 1;
        }
        let profiles: Vec<_> = people
            .iter()
            .map(|p| {
                let mut name = profile_label(p);
                if counts[p.display_name.as_str()] > 1 {
                    let _ = write!(name, " · {}", p.id);
                }
                name
            })
            .collect();
        let which = people
            .iter()
            .position(|p| Some(&p.id) == voices.filter.as_ref());
        let position = |id: &Option<String>| people.iter().position(|p| Some(&p.id) == id.as_ref());
        options(
            h,
            PROFILE,
            std::iter::once("All voice evidence").chain(profiles.iter().map(String::as_str)),
            which.map_or(0, |n| n + 1),
        );
        options(
            h,
            DESTINATION,
            std::iter::once("Assign to profile…").chain(profiles.iter().map(String::as_str)),
            retained
                .as_ref()
                .and_then(|r| position(&r.2))
                .map_or(0, |i| i + 1),
        );
        options(
            h,
            SECOND,
            &profiles,
            retained
                .as_ref()
                .and_then(|r| position(&r.0))
                .or(which)
                .unwrap_or(0),
        );
        options(
            h,
            TARGET,
            std::iter::once("Merge destination…").chain(profiles.iter().map(String::as_str)),
            retained
                .as_ref()
                .and_then(|r| position(&r.1))
                .map_or(0, |i| i + 1),
        );
        cue(h, ENTRY, "New profile name");
        if !preserve {
            label(h, ENTRY, "");
        }
        let names: HashMap<_, _> = people
            .iter()
            .map(|p| (p.id.as_str(), p.display_name.as_str()))
            .collect();
        if self.actions.review.is_empty() {
            options(h, PICK, ["No suggestions to review"], 0);
        } else {
            options(
                h,
                PICK,
                self.actions.review.iter().map(|s| {
                    format!(
                        "{}  |  {:.0}% proposed match",
                        names
                            .get(s.person_id.as_str())
                            .copied()
                            .unwrap_or("Unknown speaker"),
                        s.score * 100.0
                    )
                }),
                retained
                    .as_ref()
                    .and_then(|r| {
                        self.actions
                            .review
                            .iter()
                            .position(|s| Some(&s.id) == r.3.as_ref())
                    })
                    .unwrap_or(0),
            );
        }
        let list = control(h, EXAMPLES);
        let mut matched = None;
        let (mut extent, mut added_rows) = (0, 0);
        let dc = unsafe { GetDC(list) };
        let old_font = (!dc.is_null()).then(|| unsafe { SelectObject(dc, self.search_font as _) });
        unsafe { SendMessageW(list, LB_RESETCONTENT, 0, 0) };
        for (n, example) in voices.rows.iter().enumerate() {
            let who = example
                .person_id
                .as_deref()
                .and_then(|p| names.get(p).copied())
                .unwrap_or("Unknown speaker");
            let row = wide(&row_label(example, who));
            let added = unsafe { SendMessageW(list, LB_ADDSTRING, 0, row.as_ptr() as _) };
            if added != n as isize {
                break;
            }
            added_rows += 1;
            if !dc.is_null() {
                let mut size: SIZE = unsafe { zeroed() };
                if unsafe {
                    GetTextExtentPoint32W(dc, row.as_ptr(), (row.len() - 1) as i32, &mut size)
                } != 0
                {
                    extent = extent.max(size.cx);
                }
            }
            if Some(&example.id) == voices.selected.as_ref() {
                matched = Some(n);
            }
        }
        if let Some(old) = old_font {
            unsafe {
                SelectObject(dc, old);
                ReleaseDC(list, dc);
            }
        }
        if added_rows != voices.rows.len() {
            return Err("Cannot display the retained examples.".into());
        }
        voices.row_width = logical(self.dpi, extent) + 12;
        if matched.is_none() {
            voices.selected = None;
        }
        unsafe { SendMessageW(list, LB_SETCURSEL, matched.unwrap_or(usize::MAX), 0) };
        if let Some(top) = retained.as_ref().and_then(|r| r.4.as_ref())
            && let Some(i) = voices.rows.iter().position(|row| &row.id == top)
        {
            unsafe { SendMessageW(list, LB_SETTOPINDEX, i, 0) };
        }
        let count = voices.rows.len();
        let summary = if voices.offset != 0 || voices.more {
            format!("Examples {}–{}", voices.offset + 1, voices.offset + count)
        } else {
            format!("Retained examples ({count}) · source and capture time")
        };
        label(h, EXAMPLES_LABEL, &summary);
        enable(h, NEWER, voices.offset != 0);
        enable(h, OLDER, voices.more);
        if voices.managing {
            self.show_review(h)?;
        } else {
            label(
                h,
                STATUS,
                "Examples stay local until forgotten. Listening starts only on request.",
            );
        }
        self.show_voice_history(h)
    }

    pub(super) fn invalidate_people(&mut self, h: HWND) {
        // Never let an old list index authorize an action after a failed refresh.
        self.actions.voices.stop();
        self.actions.voices.rows.clear();
        self.actions.voices.selected = None;
        self.actions.people.clear();
        self.actions.review.clear();
        unsafe { SendMessageW(control(h, EXAMPLES), LB_RESETCONTENT, 0, 0) };
        for id in [PROFILE, DESTINATION, SECOND, TARGET, PICK] {
            options(h, id, ["Unavailable"], 0);
        }
        label(h, EXAMPLES_LABEL, "Retained examples unavailable");
        label(
            h,
            HISTORY,
            "The library could not be refreshed. Revisit People to retry.",
        );
        label(h, DETAIL, "Library unavailable.");
        self.pending_suggestions = 0;
        label(h, USAGE, "Voice storage unavailable");
        for id in [
            PASSAGE, RAW, ISOLATED, STOP_VOICE, ASSIGN, UNASSIGN, FORGET, RENAME, ACCEPT, REJECT,
            MERGE, UNDO_MERGE, MENTIONS,
        ] {
            enable(h, id, false);
        }
        self.layout_actions(h);
    }

    pub(super) fn voice_profile(&self, h: HWND) -> Option<&Person> {
        if self.actions.voices.managing {
            return self.actions.people.get(index(h, SECOND));
        }
        let view = &self.actions.voices;
        let id = view
            .filter
            .as_ref()
            .or_else(|| view.example()?.person_id.as_ref())?;
        self.actions.people.iter().find(|p| &p.id == id)
    }

    pub(super) fn keep_profile(&mut self, id: String) {
        let view = &mut self.actions.voices;
        view.chosen_view = Some(view.managing);
        if view.filter.as_ref() != Some(&id) {
            view.offset = 0;
            view.filter = Some(id);
        }
    }

    pub(super) fn show_voice_history(&self, h: HWND) -> FormResult<()> {
        let view = &self.actions.voices;
        let row = (!view.managing).then(|| view.example()).flatten();
        let p = self.voice_profile(h);
        let mut text = String::new();
        if let Some(row) = row {
            let name = p
                .map(|p| p.display_name.as_str())
                .unwrap_or("Unknown speaker / no assigned profile");
            let _ = write!(
                text,
                "{name} — {}\r\nSource: {} · {}–{} (capture clock)\r\nExample: {}\r\n",
                association(&row.state),
                row.source,
                timestamp(row.first),
                timestamp(row.end),
                row.id
            );
            if let (Some(w), Some(t)) = (&row.window_id, &row.turn_id) {
                let window = self.store.get_window(w).map_err(message)?;
                if let Some(w) = window {
                    let _ = write!(
                        text,
                        "Recording: {} · {}\r\n",
                        w.title,
                        day_label(w.started_at)
                    );
                }
                let _ = write!(text, "Linked passage: {t}\r\n");
            } else {
                text.push_str("No verified transcript passage is linked.\r\n");
            }
            text.push_str("\r\nAssociation history\r\n");
            append_history(
                &mut text,
                self.store.voice_history(&row.id).map_err(message)?,
            );
        } else if let Some(id) = view.last_forgotten.as_ref().filter(|_| !view.managing) {
            let _ = write!(
                text,
                "Forgotten example: {id}\r\nNo audio or fingerprint remains available.\r\n\r\nAssociation history\r\n"
            );
            append_history(&mut text, self.store.voice_history(id).map_err(message)?);
        } else if !view.managing {
            text.push_str(if view.rows.is_empty() {
                "No retained voice examples in this view. Only captures explicitly approved for People can add examples.\r\n"
            } else {
                "Select an example to see its source and association history. No audio plays on selection.\r\n"
            });
        }
        let mut can_undo = false;
        if let Some(p) = p {
            let _ = write!(
                text,
                "\r\nProfile history: {}\r\nProfile ID: {}\r\n",
                profile_label(p),
                p.id
            );
            append_history(
                &mut text,
                self.store.person_history(&p.id).map_err(message)?,
            );
            if view.managing {
                if let Some(last) = self.store.latest_merge(&p.id).map_err(message)? {
                    can_undo = true;
                    let _ = write!(
                        text,
                        "\r\nLatest active merge: {} ({}) into {} ({}).\r\n",
                        last.from_name, last.from_id, p.display_name, p.id
                    );
                }
            } else {
                text.push_str("\r\nThree compatible, independent examples can support a provisional match. Later examples can strengthen or challenge it.\r\n");
            }
        } else if view.managing {
            text.push_str("No profile selected.");
        }
        label(h, HISTORY, &text);
        enable(h, RENAME, p.is_some());
        enable(h, MENTIONS, p.is_some());
        enable(h, MERGE, p.is_some() && self.actions.people.len() > 1);
        enable(h, UNDO_MERGE, can_undo);
        enable(
            h,
            PASSAGE,
            row.is_some_and(|r| r.window_id.is_some() && r.turn_id.is_some()),
        );
        for id in [RAW, ISOLATED, FORGET] {
            enable(h, id, row.is_some());
        }
        enable(h, UNASSIGN, row.is_some_and(|r| r.state != "unassigned"));
        enable(
            h,
            DESTINATION,
            row.is_some() && !self.actions.people.is_empty(),
        );
        enable(h, ASSIGN, row.is_some() && index(h, DESTINATION) != 0);
        enable(h, STOP_VOICE, view.listening());
        Ok(())
    }

    fn undo_latest_merge(&mut self, h: HWND) -> FormResult<()> {
        self.actions.pending_merge = None;
        label(h, MERGE, "Merge into");
        let person = self
            .voice_profile(h)
            .ok_or("Choose the surviving profile.")?;
        let last = self
            .store
            .latest_merge(&person.id)
            .map_err(message)?
            .ok_or("No active merge for this profile.")?;
        let question = format!(
            "Restore {} ({}) as a separate profile from {} ({})?\n\nOnly the selected merge is being undone. Later corrections remain separate decisions.",
            last.from_name, last.from_id, person.display_name, person.id
        );
        let answer = unsafe {
            MessageBoxW(
                h,
                wide(&question).as_ptr(),
                wide("Undo profile merge?").as_ptr(),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
            )
        };
        if answer != IDYES {
            label(h, STATUS, "Merge kept.");
            return Ok(());
        }
        if self.voice_profile(h).map(|p| &p.id) != Some(&last.into_id)
            || self
                .store
                .latest_merge(&last.into_id)
                .map_err(message)?
                .as_ref()
                != Some(&last)
        {
            self.populate(h)?;
            return Err("The selected merge changed during review. Review the current history before undoing.".into());
        }
        self.store.unmerge_people(&last).map_err(message)?;
        self.keep_profile(last.from_id);
        self.populate(h)?;
        label(
            h,
            STATUS,
            "Merge undone. The restored profile is selected; its history is preserved.",
        );
        Ok(())
    }

    pub(super) fn voice_action(&mut self, h: HWND, id: i32, notification: u16) -> FormResult<bool> {
        if notification == 0 && id == SWITCH {
            let view = &mut self.actions.voices;
            view.chosen_view = Some(!view.managing);
            view.last_forgotten = None;
            self.populate(h)?;
            self.focus_queue(h);
            return Ok(true);
        }
        if self.actions.voices.managing && id == UNDO_MERGE && notification == 0 {
            self.undo_latest_merge(h)?;
            return Ok(true);
        }
        if self.actions.voices.managing {
            return Ok(false);
        }
        match (id, notification) {
            (OLDER | NEWER, 0) => {
                let view = &mut self.actions.voices;
                if id == OLDER && view.more {
                    view.offset += PAGE_ROWS;
                } else if id == NEWER && view.offset > 0 {
                    view.offset = view.offset.saturating_sub(PAGE_ROWS);
                } else {
                    return Ok(true);
                }
                view.selected = None;
                view.last_forgotten = None;
                self.populate(h)?;
            }
            (PROFILE, 1) => {
                self.actions.voices.filter = index(h, PROFILE)
                    .checked_sub(1)
                    .and_then(|i| self.actions.people.get(i))
                    .map(|p| p.id.clone());
                self.actions.voices.chosen_view = Some(false);
                self.actions.voices.selected = None;
                self.actions.voices.offset = 0;
                self.actions.voices.last_forgotten = None;
                self.populate(h)?;
            }
            (EXAMPLES, LBN_SELCHANGE) => {
                let n = unsafe { SendMessageW(control(h, EXAMPLES), LB_GETCURSEL, 0, 0) };
                let view = &mut self.actions.voices;
                view.stop();
                view.last_forgotten = None;
                view.selected = usize::try_from(n)
                    .ok()
                    .and_then(|i| view.rows.get(i))
                    .map(|r| r.id.clone());
                choose(h, DESTINATION, 0);
                label(h, ENTRY, "");
                label(
                    h,
                    STATUS,
                    "Selected example. No audio plays until you choose Listen.",
                );
                self.show_voice_history(h)?;
            }
            (DESTINATION, 1) => enable(
                h,
                ASSIGN,
                self.actions.voices.example().is_some() && index(h, DESTINATION) != 0,
            ),
            (STOP_VOICE, 0) => {
                self.actions.voices.stop();
                enable(h, STOP_VOICE, false);
                label(h, STATUS, "Voice playback stopped.");
            }
            (PASSAGE | RAW | ISOLATED | ASSIGN | UNASSIGN | FORGET, 0) => {
                let row = self
                    .actions
                    .voices
                    .example()
                    .ok_or("Select a retained voice example first.")?;
                match id {
                    PASSAGE => {
                        let (w, t) = row
                            .window_id
                            .as_deref()
                            .zip(row.turn_id.as_deref())
                            .ok_or("This example has no verified passage link.")?;
                        let turn = self.store.cited_turn(w, t).map_err(message)?;
                        self.actions.voices.stop();
                        self.open_turn(h, turn)?;
                        unsafe { SetFocus(control(h, DETAIL)) };
                    }
                    RAW | ISOLATED => {
                        let key = row.id.clone();
                        let db = self
                            .store
                            .path()
                            .ok_or("No local library file.")?
                            .to_owned();
                        let isolated = id == ISOLATED;
                        self.actions.voices.stop();
                        enable(h, STOP_VOICE, false);
                        let archive_id = self.store.library_id().map_err(message)?;
                        let request = VoiceRequest::start(db, archive_id, key, isolated)?;
                        self.actions.voices.pending = Some((request, isolated));
                        enable(h, STOP_VOICE, true);
                        label(
                            h,
                            STATUS,
                            if isolated {
                                "Preparing isolated playback with local Focus…"
                            } else {
                                "Opening raw retained example…"
                            },
                        );
                    }
                    ASSIGN | UNASSIGN => {
                        let key = row.id.clone();
                        let to = if id == ASSIGN {
                            let p = index(h, DESTINATION)
                                .checked_sub(1)
                                .and_then(|i| self.actions.people.get(i))
                                .ok_or("Choose the profile to assign.")?;
                            Some(p.id.clone())
                        } else {
                            None
                        };
                        self.actions.voices.stop();
                        enable(h, STOP_VOICE, false);
                        self.store
                            .correct_voice(&key, to.as_deref())
                            .map_err(message)?;
                        // Follow the same sample after a move out of a filtered profile.
                        let view = &mut self.actions.voices;
                        if view.filter.is_some() && view.filter != to {
                            view.filter = to;
                            view.offset = 0;
                        }
                        self.populate(h)?;
                        label(
                            h,
                            STATUS,
                            "Association corrected. The decision is recorded in history.",
                        );
                    }
                    FORGET => {
                        let prompt = format!(
                            "Permanently forget this example and its fingerprint?\n\n{}\nExample: {}\n\nOther examples and the transcript are kept.",
                            row_label(
                                row,
                                self.voice_profile(h)
                                    .map(|p| p.display_name.as_str())
                                    .unwrap_or("Unknown speaker")
                            ),
                            row.id
                        );
                        let key = row.id.clone();
                        self.actions.voices.stop();
                        enable(h, STOP_VOICE, false);
                        let yes = unsafe {
                            MessageBoxW(
                                h,
                                wide(&prompt).as_ptr(),
                                wide("Forget voice example?").as_ptr(),
                                MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
                            )
                        };
                        if yes != IDYES {
                            label(h, STATUS, "Example kept.");
                            return Ok(true);
                        }
                        self.store.forget_voice(&key).map_err(message)?;
                        self.actions.voices.selected = None;
                        self.actions.voices.last_forgotten = Some(key);
                        self.actions.voices.chosen_view = Some(false);
                        self.populate(h)?;
                        label(
                            h,
                            STATUS,
                            "Selected example and fingerprint forgotten. Other evidence and transcript text were kept.",
                        );
                    }
                    _ => unreachable!(),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
