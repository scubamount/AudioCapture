//! Responsive placement for the navigation and the Transcribe pages.
//!
//! Coordinates are calculated in 96-DPI logical units, then scaled once for
//! the current display. The window owns the vertical scroll bar.

use super::native_window::*;

/// Width of the navigation on a wide window.
pub(crate) const SIDEBAR_WIDTH: i32 = 196;
const SIDEBAR_MIN_CLIENT: i32 = 760;

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

struct Rows<'a, F: Fn(i32) -> bool> {
    width: i32,
    x: i32,
    y: i32,
    row_height: i32,
    visible: &'a F,
    rects: Vec<(i32, Rect)>,
}

impl<'a, F: Fn(i32) -> bool> Rows<'a, F> {
    fn new(width: i32, visible: &'a F) -> Self {
        Self {
            width: width.max(32),
            x: 10,
            y: 10,
            row_height: 0,
            visible,
            rects: Vec::new(),
        }
    }

    fn add(&mut self, id: i32, preferred: i32, height: i32) {
        if !(self.visible)(id) {
            return;
        }
        let available = (self.width - 20).max(1);
        let item_width = preferred.min(available);
        if self.x > 10 && self.x + item_width > self.width - 10 {
            self.next();
        }
        self.rects.push((
            id,
            Rect {
                x: self.x,
                y: self.y,
                width: item_width,
                height,
            },
        ));
        self.x += item_width + 8;
        self.row_height = self.row_height.max(height);
    }

    fn fill(&mut self, id: i32, height: i32) {
        self.add(id, self.width - 20, height);
    }

    fn heading(&mut self, id: i32) {
        self.fill(id, 21);
        self.next();
    }

    fn field(
        &mut self,
        label: i32,
        label_width: i32,
        id: i32,
        preferred: i32,
        minimum: i32,
        height: i32,
    ) {
        if !(self.visible)(id) {
            self.add(label, label_width, 22);
            return;
        }
        if !(self.visible)(label) {
            self.add(id, preferred, height);
            return;
        }

        let needed = label_width + 8 + minimum;
        if self.x + needed > self.width - 10 {
            self.next();
        }
        self.add(label, label_width, 22);
        if needed > self.width - 20 {
            self.next();
        }
        self.add(id, preferred.min((self.width - self.x - 10).max(1)), height);
    }

    fn path(&mut self, label: i32, label_width: i32, id: i32, browse: i32) {
        const BROWSE_WIDTH: i32 = 81;
        const MINIMUM_PATH: i32 = 112;
        let available = self.width - 20 - label_width - 16 - BROWSE_WIDTH;
        let preferred = if available < MINIMUM_PATH {
            self.width
        } else {
            available
        };
        self.field(label, label_width, id, preferred, MINIMUM_PATH, 27);
        self.add(browse, BROWSE_WIDTH, 27);
    }

    fn next(&mut self) {
        if self.row_height > 0 {
            self.y += self.row_height + 5;
        }
        self.x = 10;
        self.row_height = 0;
    }

    fn recording_options(&mut self) {
        let input = 27;
        self.heading(RECORDING_SETTINGS_SECTION);
        self.field(PROFILE_LABEL, 114, PROFILE, PROFILE_WIDTH, 250, input);
        self.next();
        self.fill(PROFILE_HELP, if self.width < 475 { 40 } else { 23 });
        self.next();
        self.field(FORMAT_LABEL, 75, FORMAT, 214, 160, input);
        self.field(CHANNEL_LABEL, 75, CHANNEL, 105, 90, input);
        self.next();
        self.field(BITRATE_LABEL, 154, BITRATE, 123, 88, input);
        self.field(SAMPLE_LABEL, 112, SAMPLE, 140, 105, input);
        self.next();
        self.field(PRESET_LABEL, 105, PRESET, 205, 111, input);
        self.add(SAVE, 94, input);
        self.add(LOAD, 94, input);
        self.add(DELETE, 100, input);
        self.next();
        self.field(MONITOR_LABEL, 110, MONITOR, 215, 137, input);
        self.add(MONITOR_ONLY, 128, input);
        self.next();
        self.field(APP_GAIN_LABEL, 125, APP_GAIN, 150, 103, input);
        self.field(MIC_GAIN_LABEL, 125, MIC_GAIN, 150, 103, input);
        self.next();
        self.field(MODE_LABEL, 110, MODE, 171, 128, input);
        self.add(SILENCE, 113, input);
        self.next();
        self.path(FOLDER_LABEL, 110, FOLDER, BROWSE);
        self.next();
    }

    fn transcript_options(&mut self) {
        let input = 27;
        let width = self.width;
        self.heading(TRANSCRIPTION_SETTINGS_SECTION);
        self.path(LIVE_OUTPUT_DIR_LABEL, 160, LIVE_OUTPUT_DIR, LIVE_BROWSE);
        self.next();
        self.fill(LIVE_SERVER, input);
        self.next();
        self.add(LOAD_LIVE_CONFIG, 125, input);
        self.add(SAVE_LIVE_CONFIG, 125, input);
        self.next();
        self.field(LIVE_ENDPOINT_LABEL, 177, LIVE_ENDPOINT, width, 145, input);
        self.next();
        self.field(LIVE_MODEL_LABEL, 177, LIVE_MODEL, width, 145, input);
        self.next();
        self.field(LIVE_KEY_ENV_LABEL, 177, LIVE_KEY_ENV, width, 145, input);
        self.next();
        self.add(LIVE_GATE, 205, input);
        self.add(LIVE_TIMESTAMPS, 193, input);
        self.next();
        self.add(LIVE_SPEAKERS, 205, input);
        self.next();
        self.field(
            LIVE_SPEAKER_CONFIG_LABEL,
            177,
            LIVE_SPEAKER_CONFIG,
            width,
            145,
            input,
        );
        self.next();
    }
}

/// Wide windows keep the navigation in a fixed sidebar. Narrow ones wrap it
/// into a strip above the page, which scrolls with the page.
pub(crate) fn sidebar(logical_width: i32) -> bool {
    logical_width >= SIDEBAR_MIN_CLIENT
}

/// Navigation rectangles, then the left and top edges they leave to the page.
fn nav_positions(width: i32, height: i32) -> (Vec<(i32, Rect)>, i32, i32) {
    if sidebar(width) {
        let item = |y| Rect {
            x: 12,
            y,
            width: SIDEBAR_WIDTH - 24,
            height: 36,
        };
        let mut rects = vec![(NAV_TRANSCRIBE, item(84))];
        for (index, id) in [NAV_RECORDINGS, NAV_SEARCH, NAV_PEOPLE, NAV_TOPICS]
            .into_iter()
            .enumerate()
        {
            rects.push((id, item(164 + index as i32 * 40)));
        }
        rects.push((LIBRARY_SETUP, item((height - 92).max(340))));
        return (rects, SIDEBAR_WIDTH, 0);
    }
    let all = |_: i32| true;
    let mut row = Rows::new(width, &all);
    row.y = 8;
    for (id, preferred) in [
        (NAV_TRANSCRIBE, 96),
        (NAV_RECORDINGS, 96),
        (NAV_SEARCH, 72),
        (NAV_PEOPLE, 72),
        (NAV_TOPICS, 72),
        (LIBRARY_SETUP, 84),
    ] {
        row.add(id, preferred, 30);
    }
    row.next();
    (row.rects, 0, row.y + 3)
}

fn workspace_header<'a, F: Fn(i32) -> bool>(
    width: i32,
    visible: &'a F,
    title: i32,
    hint: i32,
) -> (Rows<'a, F>, i32) {
    let inset = if width >= 600 { 30 } else { 12 };
    let mut row = Rows::new((width - 2 * inset).min(1160), visible);
    let compact_live = title == LIVE_LOCAL_TITLE && width < 760;
    row.y = if compact_live { 6 } else { 18 };
    row.heading(LOCAL_KICKER);
    row.add(LOCAL_LIVE_AUDIO, 86, 31);
    row.add(LIVE_FILE_MODE, 86, 31);
    row.next();
    row.y += if compact_live { 3 } else { 6 };
    row.fill(title, if compact_live { 35 } else { 40 });
    row.next();
    row.fill(
        hint,
        if row.width >= 750 {
            24
        } else if row.width >= 425 {
            42
        } else {
            60
        },
    );
    row.next();
    row.y += if compact_live { 4 } else { 17 };
    (row, inset)
}

fn live_positions<F: Fn(i32) -> bool>(
    width: i32,
    height: i32,
    visible: &F,
    measure: &impl Fn(i32) -> i32,
) -> (Vec<(i32, Rect)>, i32) {
    let (mut head, inset) = workspace_header(width, visible, LIVE_LOCAL_TITLE, LIVE_LOCAL_HINT);
    let split = head.width >= 760;
    let left_width = if split {
        (head.width * 43 / 100).clamp(390, 455)
    } else {
        head.width
    };
    // Reading order: what to capture, what to keep, the reviewed scope, then Start.
    let mut setup = Rows::new(left_width, visible);
    setup.y = head.y;
    setup.heading(SOURCES_SECTION);
    setup.add(SELECT_PROGRAMS, 162, 34);
    setup.add(SOURCE_SUMMARY, (left_width - 190).max(100), 38);
    setup.next();
    setup.fill(PROCESS_LABEL, 34);
    setup.next();
    setup.fill(PROCESS_LIST, 125);
    setup.next();
    setup.add(REFRESH, 90, 28);
    setup.add(RECONNECT, 105, 28);
    setup.next();
    setup.add(FILTER, 251, 28);
    setup.add(SYSTEM, 195, 28);
    setup.next();
    setup.field(RECENT_LABEL, 110, RECENT_PICKER, 170, 140, 28);
    setup.add(USE_RECENT, 94, 28);
    setup.next();
    setup.add(RECENT_OPTIONS, 130, 28);
    setup.add(AUTO_SELECT_RECENT, 150, 28);
    setup.add(FORGET_RECENT, 105, 28);
    setup.add(CLEAR_RECENT, 99, 28);
    setup.next();
    setup.field(MIC_LABEL, 90, MIC, left_width, 140, 28);
    setup.next();
    setup.y += 3;
    setup.heading(KEEP_SECTION);
    setup.add(LIVE_TEXT, 152, 27);
    setup.add(LIVE_AUDIO, 112, 27);
    setup.add(LIVE_PEOPLE, 140, 27);
    setup.next();
    setup.heading(LOCAL_MODEL_LABEL);
    setup.fill(LOCAL_MODEL, 58);
    setup.next();
    setup.add(LOCAL_DOWNLOAD, 220, 31);
    setup.add(LOCAL_IMPORT, 141, 31);
    setup.next();
    setup.add(RECORDING_SETTINGS, 150, 27);
    setup.add(TRANSCRIPTION_SETTINGS, 150, 27);
    setup.add(LIVE_DETAILS, 100, 27);
    setup.next();
    setup.y += 3;
    if visible(LIVE_SCOPE) {
        setup.fill(LIVE_SCOPE, measure(setup.width - 20));
    }
    setup.next();
    setup.y += 3;
    setup.add(LIVE_CONSENT, 160, 38);
    setup.add(LIVE_TOGGLE, 214, 38);
    setup.next();
    setup.add(LIVE_STOP, 196, 30);
    setup.add(PAUSE, 132, 30);
    setup.add(MARK, 104, 30);
    setup.next();
    setup.recording_options();
    setup.transcript_options();
    let shift = if split { left_width + 24 } else { 0 };
    let mut reader = Rows::new(head.width - shift, visible);
    reader.y = if split { head.y } else { setup.y + 23 };
    reader.heading(LIVE_PREVIEW_LABEL);
    reader.fill(LIVE_PREVIEW, if split { 206 } else { 104 });
    reader.next();
    reader.add(JUMP_TO_LIVE, 120, 30);
    reader.next();
    reader.heading(LIVE_STATUS_LABEL);
    reader.fill(LIVE_STATUS, 68);
    reader.next();
    reader.heading(RECORDING_STATUS_LABEL);
    reader.fill(STATUS, 48);
    reader.next();
    reader.heading(LEVELS_LABEL);
    reader.fill(LEVELS, 62);
    reader.next();
    reader.add(LIVE_OPEN_TEXT, 135, 30);
    reader.add(LIVE_OPEN_FOLDER, 114, 30);
    reader.add(LIVE_CANCEL_PENDING, 180, 30);
    reader.next();
    // Give spare client height to text only after measuring the wrapped actions and status.
    let extra = (height - 24 - reader.y).max(0);
    if extra > 0
        && let Some(index) = reader.rects.iter().position(|(id, _)| *id == LIVE_PREVIEW)
    {
        reader.rects[index].1.height += extra;
        for (_, rect) in &mut reader.rects[index + 1..] {
            rect.y += extra;
        }
        reader.y += extra;
    }
    let end = setup.y.max(reader.y) + 24;
    head.rects.extend(setup.rects);
    for (id, mut rect) in reader.rects {
        rect.x += shift;
        head.rects.push((id, rect));
    }
    for (_, rect) in &mut head.rects {
        rect.x += inset;
    }
    (head.rects, end)
}

fn transcribe_positions<F: Fn(i32) -> bool>(width: i32, visible: &F) -> (Vec<(i32, Rect)>, i32) {
    let (mut row, inset) = workspace_header(width, visible, LOCAL_TITLE, LOCAL_HINT);
    row.heading(LOCAL_FILE_SECTION);
    row.add(LOCAL_INPUT_BROWSE, 182, 38);
    row.next();
    row.fill(LOCAL_FORMATS, if row.width >= 600 { 22 } else { 44 });
    row.next();
    row.field(LOCAL_INPUT_LABEL, 106, LOCAL_INPUT, row.width, 140, 27);
    row.next();
    row.add(LOCAL_OUTPUT_SUMMARY, (row.width - 200).max(120), 30);
    row.add(LOCAL_OUTPUT_EDIT, 157, 30);
    row.next();
    row.field(
        LOCAL_OUTPUT_LABEL,
        106,
        LOCAL_OUTPUT,
        (row.width - 274).max(140),
        110,
        27,
    );
    row.add(LOCAL_OUTPUT_BROWSE, 128, 28);
    row.next();
    row.heading(LOCAL_MODEL_LABEL);
    row.fill(LOCAL_MODEL, if row.width < 460 { 74 } else { 48 });
    row.next();
    row.add(LOCAL_DOWNLOAD, 220, 35);
    row.add(LOCAL_IMPORT, 142, 35);
    row.add(LOCAL_MODEL_BROWSE, 150, 35);
    row.next();
    row.heading(LOCAL_STATUS_LABEL);
    row.fill(LOCAL_STATUS, 70);
    row.next();
    row.add(LOCAL_APPROVE, 160, 38);
    row.add(LOCAL_PREVIEW, 140, 34);
    row.add(LOCAL_CANCEL, 164, 34);
    row.next();
    row.heading(LOCAL_REVIEW_LABEL);
    row.fill(LOCAL_REVIEW, 150);
    row.next();
    row.add(LOCAL_PREVIOUS, 125, 30);
    row.add(LOCAL_NEXT, 125, 30);
    row.next();
    row.y += 28;
    row.add(LOCAL_MORE, 138, 30);
    row.add(LOCAL_RECHECK, 150, 30);
    row.next();
    row.fill(LOCAL_SERVER_NOTE, if row.width >= 650 { 22 } else { 44 });
    row.next();
    row.add(ENDPOINT_FILES, 192, 32);
    row.add(ENDPOINT_QUEUE, 138, 32);
    row.next();
    row.field(ENDPOINT_REPLY_LABEL, 105, ENDPOINT_REPLY, 362, 130, 27);
    row.add(ENDPOINT_SEND, 108, 30);
    row.add(ENDPOINT_CLOSE, 125, 30);
    row.next();
    for (_, rect) in &mut row.rects {
        rect.x += inset;
    }
    (row.rects, row.y + 20)
}

fn logical(value: i32, dpi: i64) -> i32 {
    ((value.max(0) as i64 * 96) / dpi) as i32
}

/// Physical left and top edges of the area beside or below the navigation.
pub(crate) fn page_origin(width: i32, height: i32, dpi: u32) -> (i32, i32) {
    let dpi = dpi.max(1) as i64;
    let (_, left, top) = nav_positions(logical(width, dpi).max(1), logical(height, dpi));
    let scale = |value: i32| ((value as i64 * dpi + 48) / 96) as i32;
    (scale(left), scale(top))
}

/// Place the navigation and the visible page controls. Returns the full physical
/// content height.
pub fn layout(view: &View, width: i32, height: i32, dpi: u32, scroll: i32) -> i32 {
    let dpi = dpi.max(1) as i64;
    let logical_width = logical(width, dpi).max(1);
    let logical_height = logical(height, dpi);
    let scale = |value: i32| ((value as i64 * dpi + 48) / 96) as i32;
    let (nav, left, top) = nav_positions(logical_width, logical_height);
    // The strip is the first rows of the page; the sidebar stays put.
    let nav_scroll = if sidebar(logical_width) { 0 } else { scroll };
    for (id, rect) in nav {
        view.place(
            id,
            scale(rect.x),
            scale(rect.y) - nav_scroll,
            scale(rect.width),
            scale(rect.height),
        );
    }
    let visible = |id| view.visible(id);
    let measure = |width| view.measure_scope(width, dpi as u32);
    let page_width = (logical_width - left).max(1);
    let (rects, content_height) = if visible(LOCAL_TITLE) {
        transcribe_positions(page_width, &visible)
    } else if view.local_live_page() {
        live_positions(page_width, logical_height - top, &visible, &measure)
    } else {
        (Vec::new(), 0)
    };
    for (id, rect) in rects {
        view.place(
            id,
            scale(rect.x + left),
            scale(rect.y + top) - scroll,
            scale(rect.width),
            scale(rect.height),
        );
    }
    scale(content_height + top)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANELS: &[i32] = &[
        LIVE_STOP,
        PROCESS_LIST,
        PROCESS_LABEL,
        REFRESH,
        RECONNECT,
        FILTER,
        SYSTEM,
        RECENT_LABEL,
        RECENT_PICKER,
        USE_RECENT,
        RECENT_OPTIONS,
        AUTO_SELECT_RECENT,
        FORGET_RECENT,
        CLEAR_RECENT,
        LOCAL_MODEL,
        LOCAL_MODEL_LABEL,
        LOCAL_DOWNLOAD,
        LOCAL_IMPORT,
        PAUSE,
        MARK,
        RECORDING_STATUS_LABEL,
        STATUS,
        LEVELS_LABEL,
        LEVELS,
    ];

    fn idle(id: i32) -> bool {
        !PANELS.contains(&id) && !opened(id)
    }

    // Controls of the two collapsed option panels.
    fn opened(id: i32) -> bool {
        let all = |_: i32| true;
        let mut recording = Rows::new(455, &all);
        recording.recording_options();
        let mut transcript = Rows::new(455, &all);
        transcript.transcript_options();
        recording
            .rects
            .iter()
            .chain(&transcript.rects)
            .any(|(control, _)| *control == id)
    }

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
    }

    fn rect(rects: &[(i32, Rect)], id: i32) -> Rect {
        rects.iter().find(|(control, _)| *control == id).unwrap().1
    }

    #[test]
    fn navigation_is_a_sidebar_when_wide_and_a_strip_when_narrow() {
        for (width, height) in [(320, 570), (390, 570), (759, 600), (760, 600), (1366, 768)] {
            let (rects, left, top) = nav_positions(width, height);
            assert_eq!(rects.len(), NAV.len());
            for (i, (id, a)) in rects.iter().enumerate() {
                assert!(NAV.contains(id));
                assert!(a.x >= 0 && a.x + a.width <= width && a.y >= 0);
                assert!(rects[i + 1..].iter().all(|(_, b)| !overlaps(*a, *b)));
                if sidebar(width) {
                    assert!(a.x + a.width <= left && a.y + a.height <= height);
                } else {
                    assert!(a.y + a.height <= top);
                }
            }
            assert_eq!(
                (left, top == 0),
                (if width >= 760 { 196 } else { 0 }, width >= 760)
            );
        }
    }

    #[test]
    fn live_workspace_keeps_modes_and_review_before_start_at_each_width() {
        for client in [390, 660, 890, 1024, 1366] {
            let (_, left, top) = nav_positions(client, 768);
            let width = client - left;
            let (rects, _) = live_positions(width, 768 - top, &idle, &|_| 132);
            for (i, (_, a)) in rects.iter().enumerate() {
                assert!(a.x >= 0 && a.x + a.width <= width);
                assert!(rects[i + 1..].iter().all(|(_, b)| !overlaps(*a, *b)));
            }
            assert_eq!(
                rect(&rects, LOCAL_LIVE_AUDIO).y,
                rect(&rects, LIVE_FILE_MODE).y
            );
            let keep = rect(&rects, LIVE_TEXT);
            let scope = rect(&rects, LIVE_SCOPE);
            let approve = rect(&rects, LIVE_CONSENT);
            let start = rect(&rects, LIVE_TOGGLE);
            assert!(rect(&rects, SELECT_PROGRAMS).y < keep.y && keep.y < scope.y);
            assert!(scope.y + scope.height <= approve.y && approve.y <= start.y);
            assert!(rect(&rects, LIVE_PREVIEW).width >= 180);
            // Review and Start stay above the fold of a 768-pixel-high window.
            assert!(
                top + start.y + start.height <= 768,
                "{client}: Start ends at {}",
                top + start.y + start.height
            );
        }
    }

    #[test]
    fn upstream_reported_positions_overlap() {
        let filter = Rect {
            x: 120,
            y: 248,
            width: 280,
            height: 20,
        };
        let bitrate = Rect {
            x: 120,
            y: 248,
            width: 80,
            height: 20,
        };
        assert!(overlaps(filter, bitrate));
    }

    #[test]
    fn sources_keep_and_start_precede_the_option_panels() {
        for width in [296, 390, 660, 1024] {
            let (rects, _) = live_positions(width, 768, &|_| true, &|_| 132);
            let y = |id| rect(&rects, id).y;
            assert!(y(SELECT_PROGRAMS) < y(MIC));
            assert!(y(MIC) < y(LIVE_TEXT));
            assert!(y(LIVE_TEXT) < y(LIVE_SCOPE));
            assert!(y(LIVE_SCOPE) < y(LIVE_TOGGLE));
            assert!(y(LIVE_TOGGLE) < y(PROFILE));
            assert!(y(PROFILE) < y(FORMAT));
            assert!(y(FORMAT) < y(LIVE_ENDPOINT));
        }
    }

    #[test]
    fn narrow_status_and_preview_use_the_full_content_width() {
        let (rects, _) = live_positions(390, 570, &|_| true, &|_| 132);
        for (label, readout) in [
            (RECORDING_STATUS_LABEL, STATUS),
            (LIVE_STATUS_LABEL, LIVE_STATUS),
            (LIVE_PREVIEW_LABEL, LIVE_PREVIEW),
        ] {
            let label = rect(&rects, label);
            let readout = rect(&rects, readout);
            assert_eq!(readout.width, 346);
            assert!(readout.y >= label.y + label.height);
        }
    }

    #[test]
    fn dpi_matrix_keeps_every_control_and_codec_field_separate() {
        for dpi in [96, 120, 144, 192] {
            for logical_width in [296, 390, 660, 1024, 1170] {
                let (rects, content) = live_positions(logical_width, 570, &|_| true, &|_| 132);
                let scale = |n| (n * dpi + 48) / 96;
                let pixels = |r: Rect| Rect {
                    x: scale(r.x),
                    y: scale(r.y),
                    width: scale(r.width),
                    height: scale(r.height),
                };
                for (index, (id, r)) in rects.iter().enumerate() {
                    let bounds = pixels(*r);
                    assert!(
                        bounds.x >= 0 && bounds.x + bounds.width <= scale(logical_width),
                        "dpi {dpi}, width {logical_width}, id {id}, bounds {bounds:?}"
                    );
                    assert!(bounds.y >= 0 && bounds.y + bounds.height <= scale(content));
                    for (other_id, other) in &rects[index + 1..] {
                        assert!(
                            !overlaps(bounds, pixels(*other)),
                            "dpi {dpi}, width {logical_width}, id {id}, id {other_id}"
                        );
                    }
                }
                for (label, field, min_width) in
                    [(BITRATE_LABEL, BITRATE, 88), (SAMPLE_LABEL, SAMPLE, 105)]
                {
                    let label = rect(&rects, label);
                    let field = rect(&rects, field);
                    assert!(field.width >= min_width);
                    assert!(field.y == label.y || field.x == label.x);
                }
            }
        }
    }
}
