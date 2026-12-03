"""Packaged Win32 Search/Find checks on a private desktop; never click Play."""

import argparse
from contextlib import closing
import ctypes as c
from ctypes import wintypes as w
import hashlib
from pathlib import Path
import sqlite3
import tempfile
import time
import wave

from test_archive_ui import ArchiveDesktop, NAV_SEARCH
from test_live_ui_latency import WM_CLOSE, until
from test_local_mp4 import create_profile

QUERY, TRANSCRIPT, STATUS, DETAIL = 9001, 9003, 9006, 9007
DATE, SOURCE, PERSON, PICK = 9011, 9013, 9014, 9015
NEXT_PAGE, RESULT_LIST, PREVIEW = 9023, 9028, 9029
OPEN, BACK, PLAY, REASON = 9030, 9031, 9032, 9033
FIND, FIND_EDIT, FIND_PREV, FIND_NEXT, FIND_COUNT, STOP = range(9034, 9040)
WM_KEYDOWN, WM_LBUTTONDOWN, EM_GETSEL, EM_SETSEL = 0x100, 0x201, 0xB0, 0xB1


class SearchDesktop(ArchiveDesktop):
    def __init__(self):
        super().__init__()
        bind, user = self.bind, self.user
        bind(user, 'SetThreadDpiAwarenessContext', c.c_void_p, c.c_void_p)
        bind(user, 'GetDpiForWindow', w.UINT, w.HWND)
        bind(user, 'GetClientRect', w.BOOL, w.HWND, c.POINTER(w.RECT))
        bind(user, 'GetWindowRect', w.BOOL, w.HWND, c.POINTER(w.RECT))
        bind(user, 'ScreenToClient', w.BOOL, w.HWND, c.POINTER(w.POINT))
        bind(user, 'AdjustWindowRectExForDpi', w.BOOL, c.POINTER(w.RECT), w.DWORD, w.BOOL,
             w.DWORD, w.UINT)
        bind(user, 'SetWindowPos', w.BOOL, w.HWND, w.HWND, c.c_int, c.c_int, c.c_int,
             c.c_int, w.UINT)
        self.checked(user.SetThreadDpiAwarenessContext(c.c_void_p(-4)))  # per-monitor v2

    def size_client(self, window, logical_width, logical_height):
        dpi = self.user.GetDpiForWindow(window)
        pixels = ((logical_width * dpi + 95) // 96, (logical_height * dpi + 95) // 96)
        rect = w.RECT(0, 0, *pixels)
        style = self.user.GetWindowLongPtrW(window, -16)
        ex_style = self.user.GetWindowLongPtrW(window, -20)
        self.checked(self.user.AdjustWindowRectExForDpi(c.byref(rect), style, False, ex_style, dpi))
        # The private desktop can have a smaller work area. Size this test window
        # without the interactive drag-size clamp. Verify its actual client below.
        self.checked(self.user.SetWindowPos(window, None, 0, 0, rect.right - rect.left,
                                           rect.bottom - rect.top, 0x16 | 0x0400))  # SWP_NOSENDCHANGING
        actual = w.RECT()
        self.checked(self.user.GetClientRect(window, c.byref(actual)))
        assert (actual.right, actual.bottom) == pixels, (pixels, actual.right, actual.bottom)
        return dpi

    def child_bounds(self, window, child):
        rect = w.RECT()
        self.checked(self.user.GetWindowRect(child, c.byref(rect)))
        top = w.POINT(rect.left, rect.top)
        self.checked(self.user.ScreenToClient(window, c.byref(top)))
        return top.x, top.y, rect.right - rect.left, rect.bottom - rect.top


def build_fixture(db, root):
    now = time.time_ns() // 1_000_000 - 60_000
    audio = root / 'generated-silence.wav'
    with wave.open(str(audio), 'wb') as out:
        out.setparams((1, 2, 8000, 0, 'NONE', 'not compressed'))
        out.writeframes(bytes(20 * 8000 * 2))
    size = audio.stat().st_size
    digest = hashlib.sha256(audio.read_bytes()).hexdigest()
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.execute("insert into people values('reviewer','Synthetic reviewer','confirmed',1,?,?)", (now, now))
        for index in range(19):
            win = f'window-{index:02d}'
            program, mic = f'{win}-program', f'{win}-mic'
            started = now - index * 1000
            if index == 16:
                started -= 8 * 86_400_000  # Excluded by date only.
            conn.execute('insert into windows(id,origin,title,started_at,ended_at,state,revision,created_at,updated_at) '
                         "values(?,'fixture',?,?,?,'complete',1,?,?)",
                         (win, f'Fixture recording {index:02d}', started, started + 20_000, started, started))
            changed = conn.execute("update recording_topic_state set title_source='user' where window_id=?", (win,))
            assert changed.rowcount == 1, win
            for source_id, source_kind, title in [(program, 'process', 'Fixture program'),
                                                  (mic, 'microphone', 'Fixture microphone')]:
                conn.execute("insert into sources(id,window_id,kind,display_name,state,started_at,ended_at) "
                             "values(?,?,?,?,'complete',?,?)", (source_id, win, source_kind, title, started, started + 20_000))
            conn.execute("insert into transcripts values(?,?,1,'fixture',null,'complete',?)", (f'{win}-v1', win, started))
            turns = [(0, mic, 'Outside preview before', None),
                     (1000, mic, 'Neighbor before NEEDLE? NEEDLE?', None),
                     (2000, program, 'Needle? second passage', None),
                     (3000, mic if index == 17 else program, 'routeword target',
                      None if index == 18 else 'reviewer'),  # Excluded by source or person only.
                     (4000, mic, 'Neighbor after', None),
                     (5000, program, 'Neighbor after needle? third passage', None),
                     (6000, program, 'Outside preview after', None)]
            for j, (start, source, text, person) in enumerate(turns):
                turn = f'{win}-turn-{j}'
                conn.execute('insert into turns values(?,?,?,?,?,?,?,null,?,?)',
                             (turn, f'{win}-v1', win, source, start, start + 450, text, person, started))
                conn.execute('insert into turns_fts(text,turn_id,window_id) values(?,?,?)', (text, turn, win))
            # 00 and 12 are playable, 01's path is missing, 02 is transcript-only, 03 has a gap.
            if index in (0, 1, 3, 4, 12):
                path = root / 'nonexistent.wav' if index == 1 else audio
                start = 7000 if index == 3 else 0
                conn.execute("insert into segments values(?,?,?,0,?,?,10000,?,?,'complete',?)",
                             (f'{win}-segment', win, program, str(path), start, size, digest, started))
                if index == 4:
                    conn.execute("insert into segments values(?,?,?,1,?,2000,10000,?,?,'complete',?)",
                                 (f'{win}-overlap', win, program, str(path), size, digest, started))


def replace_indexed_revision(db):
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.execute("insert into transcripts values('window-12-v2','window-12',2,'fixture',null,'complete',1)")
        conn.execute("insert into turns values('window-12-v2-anchor','window-12-v2','window-12',"
                     "'window-12-program',8500,8950,'routeword REPLACEMENT',null,'reviewer',1)")
        conn.execute("delete from turns_fts where window_id='window-12'")
        conn.execute("insert into turns_fts values('routeword REPLACEMENT','window-12-v2-anchor','window-12')")


def run(exe):
    api = SearchDesktop()
    with tempfile.TemporaryDirectory(prefix='ac-archive-search-') as tmp, api.desktop() as (desktop, desk):
        root = Path(tmp) / 'profile'
        _, env = create_profile(root)
        db = root / 'search.sqlite'
        env['AUDIO_CAPTURE_ARCHIVE'] = str(db)
        env['USERPROFILE'] = str(root)
        api.archive_command(exe, desktop, env, root, 'list')
        build_fixture(db, root)
        with api.process(exe, desktop, env, root) as proc:
            recorder = until('packaged recorder', lambda: api.window(desk, proc.pid, 'Audio Capture'))
            window = until('library pane', lambda: api.archive_page(recorder))
            assert api.shown(window), 'Recordings is not visible on normal launch'

            def check_library_bounds():
                client = w.RECT()
                api.checked(api.user.GetClientRect(recorder, c.byref(client)))
                x, y, width, height = api.child_bounds(recorder, window)
                nav_x, _, nav_w, _ = api.child_bounds(recorder, api.control(recorder, NAV_SEARCH))
                assert 0 < nav_x + nav_w <= x and y == 0, (nav_x, nav_w, x, y)
                assert (x + width, y + height) == (client.right, client.bottom)

            child = lambda ident: api.control(window, ident)
            text = lambda ident: api.read_text(child(ident))
            shown = lambda ident: api.shown(child(ident))
            enabled = lambda ident: bool(api.user.IsWindowEnabled(child(ident)))
            button = lambda ident: api.button(window, ident)
            key = lambda ident, vk: api.post(child(ident), WM_KEYDOWN, vk)
            check_focus = lambda ident: until(f'focus on {ident}', lambda: api.focus(window) == child(ident))

            def held_preview(title):
                until(title, lambda: shown(PREVIEW) and title in text(PREVIEW) and enabled(OPEN))
                assert not shown(TRANSCRIPT) and not shown(STOP), text(STATUS)

            wide_dpi = api.size_client(recorder, 1366, 768)
            check_library_bounds()
            api.section(recorder, NAV_SEARCH)
            api.set_text(child(QUERY), 'routeword')
            api.choose(window, DATE, 2)
            api.choose(window, SOURCE, 2)
            api.choose(window, PERSON, 2)
            filters = {i: text(i) for i in (QUERY, DATE, SOURCE, PERSON)}
            assert filters == {QUERY: 'routeword', DATE: 'Last 7 days', SOURCE: 'Fixture program',
                               PERSON: 'Synthetic reviewer'}, filters
            x, _, _, _ = api.child_bounds(window, child(QUERY))
            left, _, width, _ = api.child_bounds(window, child(PREVIEW))
            list_x, _, _, _ = api.child_bounds(window, child(RESULT_LIST))
            assert 0 < x == list_x and left - x >= 348 * wide_dpi // 96 and width >= 360 * wide_dpi // 96

            def click_card_y(y):
                api.send(window, WM_LBUTTONDOWN, 1, (y * wide_dpi // 96 << 16) | (x + 12 * wide_dpi // 96))

            click_card_y(271)  # 196 + 72 .. 196 + 80 is the gap.
            assert not enabled(OPEN), 'the card gap selected a passage'
            api.send(child(QUERY), EM_SETSEL, 9, 9)
            key(QUERY, 0x28)  # Down and Enter keep native edit behavior.
            key(QUERY, 0x0D)
            key(QUERY, 0x25)
            until('native query caret moves left', lambda: api.send(child(QUERY), EM_GETSEL) & 0xffff == 8)
            assert not enabled(OPEN) and text(QUERY) == 'routeword'

            click_card_y(216)
            held_preview('Fixture recording 00')
            check_focus(RESULT_LIST)
            assert enabled(PLAY), text(REASON)
            key(RESULT_LIST, 0x28)
            held_preview('Fixture recording 01')
            assert not enabled(PLAY) and 'no playable file' in text(REASON).lower(), text(REASON)
            key(RESULT_LIST, 0x28)
            held_preview('Fixture recording 02')
            assert not enabled(PLAY) and 'transcript-only' in text(REASON).lower(), text(REASON)
            key(RESULT_LIST, 0x28)
            held_preview('Fixture recording 03')
            assert not enabled(PLAY) and 'covers this passage' in text(REASON).lower(), text(REASON)
            key(RESULT_LIST, 0x28)
            held_preview('Fixture recording 04')
            assert not enabled(PLAY) and 'multiple audio segments' in text(REASON).lower(), text(REASON)
            assert shown(QUERY) and shown(RESULT_LIST)

            button(NEXT_PAGE)
            assert 'Page 2' in text(RESULT_LIST)
            key(RESULT_LIST, 0x0D)
            held_preview('Fixture recording 12')
            context = text(PREVIEW)
            assert ('routeword target' in context and 'MATCH' in context and '00:00:03.000' in context
                    and 'Fixture microphone' in context and 'Fixture program' in context
                    and 'Neighbor before' in context and 'Neighbor after' in context
                    and 'Outside preview' not in context), context
            for index in (13, 14, 15):
                key(RESULT_LIST, 0x28)
                held_preview(f'Fixture recording {index:02d}')
            key(RESULT_LIST, 0x28)
            key(RESULT_LIST, 0x26)
            held_preview('Fixture recording 14')  # Down was clamped: all three decoys were excluded.
            for index in (13, 12):
                key(RESULT_LIST, 0x26)
                held_preview(f'Fixture recording {index:02d}')
            narrow_dpi = api.size_client(recorder, 800, 600)
            check_library_bounds()
            assert shown(RESULT_LIST) and not shown(PREVIEW)
            check_focus(RESULT_LIST)
            key(RESULT_LIST, 0x28)
            assert shown(RESULT_LIST) and not shown(PREVIEW)
            key(RESULT_LIST, 0x0D)
            held_preview('Fixture recording 13')
            assert not shown(QUERY) and not shown(RESULT_LIST)
            check_focus(BACK)
            key(BACK, 0x1B)
            until('Escape leaves only the narrow preview', lambda: shown(RESULT_LIST) and not shown(PREVIEW))
            check_focus(RESULT_LIST)
            key(RESULT_LIST, 0x0D)
            held_preview('Fixture recording 13')
            api.size_client(recorder, 1366, 768)
            check_library_bounds()
            check_focus(BACK)
            held_preview('Fixture recording 13')
            button(BACK)
            check_focus(RESULT_LIST)
            key(RESULT_LIST, 0x26)
            held_preview('Fixture recording 12')
            button(OPEN)
            assert shown(TRANSCRIPT) and not shown(PREVIEW)
            assert 'Fixture recording 12' in text(DETAIL) and 'Outside preview before' in text(DETAIL)
            assert text(PICK).startswith('00:00:03'), text(PICK)
            assert '00:00:03.000' in text(DETAIL), text(DETAIL)
            button(BACK)
            check_focus(RESULT_LIST)
            held_preview('Fixture recording 12')
            assert 'Page 2' in text(RESULT_LIST) and filters == {i: text(i) for i in filters}

            replace_indexed_revision(db)
            # Wait for the idle refresh without leaving the selected result. Its exact
            # cached turn must remain readable even though the new index no longer lists it.
            with closing(sqlite3.connect(db)) as conn:
                until('library indexed the replacement', lambda: conn.execute(
                    "select indexed_revision from recording_topic_state where window_id='window-12'"
                ).fetchone() == (2,))
            assert 'routeword target' in text(PREVIEW) and 'REPLACEMENT' not in text(PREVIEW)
            button(OPEN)
            body = text(DETAIL)
            assert 'routeword target' in body and '00:00:03.000' in body and 'REPLACEMENT' not in body, body
            check_focus(DETAIL)
            selection = lambda: api.send(child(DETAIL), EM_GETSEL)
            original = selection()
            button(FIND)
            assert text(FIND_COUNT) == '0 of 0' and not enabled(FIND_NEXT)
            check_focus(FIND_EDIT)
            api.set_text(child(FIND_EDIT), 'needle?')
            assert text(FIND_COUNT) == '1 of 3' and selection() != original
            first = selection()
            button(FIND_PREV)
            assert text(FIND_COUNT) == '3 of 3' and selection() != first
            key(FIND_EDIT, 0x0D)
            until('Find Enter wraps', lambda: text(FIND_COUNT) == '1 of 3' and selection() == first)
            api.set_text(child(FIND_EDIT), 'needle[')
            assert text(FIND_COUNT) == '0 of 0' and not enabled(FIND_PREV) and not enabled(FIND_NEXT)
            api.set_text(child(FIND_EDIT), '')
            assert text(FIND_COUNT) == '0 of 0' and text(DETAIL) == body
            key(FIND_EDIT, 0x1B)
            until('Escape closes Find only', lambda: not shown(FIND_EDIT) and shown(TRANSCRIPT))
            check_focus(DETAIL)
            assert not shown(STOP) and not shown(9022), text(STATUS)
            button(BACK)
            check_focus(RESULT_LIST)
            assert 'no longer' in text(STATUS) and not enabled(OPEN), text(STATUS)
            assert 'Page 2' in text(RESULT_LIST) and filters == {i: text(i) for i in filters}
            key(RESULT_LIST, 0x0D)
            held_preview('Fixture recording 12')
            assert 'routeword REPLACEMENT' in text(PREVIEW) and '00:00:08.500' in text(PREVIEW), text(PREVIEW)
            button(OPEN)
            assert 'routeword REPLACEMENT' in text(DETAIL) and 'routeword target' not in text(DETAIL), text(DETAIL)
            assert text(PICK).startswith('00:00:08'), text(PICK)
            with closing(sqlite3.connect(db)) as conn, conn:
                conn.execute("delete from turns_fts where window_id between 'window-12' and 'window-15'")
            button(BACK)
            check_focus(QUERY)
            assert 'no longer' in text(STATUS) and filters == {i: text(i) for i in filters}, text(STATUS)
            api.set_text(child(QUERY), 'no-such-passage')
            assert 'No passages' in text(STATUS) and not enabled(OPEN), text(STATUS)
            api.post(recorder, WM_CLOSE)
            until('root application closes', lambda: not api.window(desk, proc.pid, 'Audio Capture'))
        image_hash = hashlib.sha256(exe.read_bytes()).hexdigest()
        print(f'Private desktop passed: 1366x768 at {wide_dpi} DPI; 800x600 at {narrow_dpi} DPI; '
              f'audio-capture.exe SHA-256 {image_hash}. No playback requested.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=Path)
    run(parser.parse_args().exe.resolve())
