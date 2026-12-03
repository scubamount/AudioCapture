"""Exercise the recorder and library on a private desktop. Never select audio devices."""
import ctypes as c
from ctypes import wintypes as w
from contextlib import closing
from pathlib import Path
import json
import os
import shutil
import sqlite3
import sys
import tempfile
import wave
from test_live_ui_latency import BM_CLICK, until, WM_CLOSE, WM_COMMAND
from test_local_mp4 import IsolatedDesktop, create_profile

NAV_TRANSCRIBE, NAV_RECORDINGS, NAV_SEARCH, NAV_PEOPLE, NAV_TOPICS = range(260, 265)
(TOPIC_FILTER, TOPIC_LIST, PASSAGES, PASSAGE_TEXT, OPEN_PASSAGE, NOTE_BODY, SAVE_NOTE,
 NOTES, NOTE_DETAIL, NOTE_SOURCES, REVIEW_SOURCE, REVIEW_CHANGES, ALL_NOTES) = range(9100, 9113)
RECORDING_LIST = 9060


class GuiThreadInfo(c.Structure):
    _fields_ = [('cbSize', w.DWORD), ('flags', w.DWORD)] + [
        (field, w.HWND) for field in ('active', 'focus', 'capture', 'menu', 'move_size', 'caret')
    ] + [('rect', w.RECT)]


class ArchiveDesktop(IsolatedDesktop):
    def __init__(self):
        super().__init__()
        self.bind(self.user, 'GetWindowLongPtrW', c.c_ssize_t, w.HWND, c.c_int)
        self.bind(self.user, 'GetGUIThreadInfo', w.BOOL, w.DWORD, c.POINTER(GuiThreadInfo))
        self.bind(self.user, 'FindWindowExW', w.HWND, w.HWND, w.HWND, w.LPCWSTR, w.LPCWSTR)
        self.bind(self.user, 'GetAncestor', w.HWND, w.HWND, w.UINT)
        self.bind(self.user, 'GetWindowTextLengthW', c.c_int, w.HWND)

    def one_frame(self, desk, pid, app):
        frames = []
        @self.callback
        def collect(hwnd, unused):
            owner = w.DWORD()
            self.user.GetWindowThreadProcessId(hwnd, c.byref(owner))
            if owner.value == pid:
                name = c.create_unicode_buffer(128)
                self.user.GetClassNameW(hwnd, name, len(name))
                if name.value.startswith('AudioCapture') or (self.shown(hwnd) and self.user.GetWindowTextLengthW(hwnd)):
                    frames.append((hwnd, name.value))
            return True
        self.user.EnumDesktopWindows(desk, collect, 0)
        assert [h for h, _ in frames] == [app] and self.shown(app), f'Expected the original app window only; found {frames}'

    def archive_page(self, app):
        return self.user.FindWindowExW(app, None, 'AudioCaptureArchiveWindow', None)

    def focus(self, window):
        thread = self.checked(self.user.GetWindowThreadProcessId(window, None))
        info = GuiThreadInfo(cbSize=c.sizeof(GuiThreadInfo))
        self.checked(self.user.GetGUIThreadInfo(thread, c.byref(info)))
        return info.focus

    def shown(self, hwnd):
        # Session 0's desktop itself is invisible. Read the window's own WS_VISIBLE.
        return bool(self.user.GetWindowLongPtrW(hwnd, -16) & 0x10000000)

    def window(self, desk, pid, title):
        matches = []
        @self.callback
        def check(hwnd, unused):
            owner = w.DWORD()
            self.user.GetWindowThreadProcessId(hwnd, c.byref(owner))
            if (pid is None or owner.value == pid) and self.shown(hwnd):
                text = c.create_unicode_buffer(256)
                self.user.GetWindowTextW(hwnd, text, len(text))
                if text.value == title:
                    matches.append(hwnd)
            return True
        self.user.EnumDesktopWindows(desk, check, 0)
        return next(iter(matches), None)

    def choose(self, window, ident, n):
        control = self.control(window, ident)
        assert self.send(control, 0x14E, n, 0) == n  # CB_SETCURSEL
        self.send(window, WM_COMMAND, ident | (1 << 16), control)

    def button(self, window, ident):
        control = self.control(window, ident)
        assert self.shown(control) and self.user.IsWindowEnabled(control), ident
        self.send(control, BM_CLICK)

    def section(self, app, ident):
        assert self.shown(self.control(app, ident)), ident
        self.send(app, WM_COMMAND, ident, 0)

    def replace_edit(self, control, value):
        # Unlike WM_SETTEXT on a multiline EDIT, EM_REPLACESEL sends the same
        # EN_CHANGE notification as typing, so the note captures its actual source.
        text = c.create_unicode_buffer(value)
        self.send(control, 0xB1, 0, -1)  # EM_SETSEL
        self.send(control, 0xC2, 1, c.addressof(text))  # EM_REPLACESEL

    def list_rows(self, control):
        count = self.send(control, 0x18B)  # LB_GETCOUNT
        assert count >= 0
        # These are bounded synthetic labels. Leave room for a replacement row if
        # the app refreshes a list between two cross-process messages.
        buf = c.create_unicode_buffer(8192)
        rows = []
        for n in range(count):
            assert self.send(control, 0x18A, n) < len(buf)  # LB_GETTEXTLEN
            if self.send(control, 0x189, n, c.addressof(buf)) < 0:  # LB_GETTEXT
                break
            rows.append(buf.value)
        return rows

    def select_row(self, window, ident, fragment):
        control = self.control(window, ident)
        assert self.shown(control) and self.user.IsWindowEnabled(control), ident
        rows = self.list_rows(control)
        if ident == NOTES:
            matches = [n for n, row in enumerate(rows) if row.removesuffix(" · Source changes") == fragment]
        else:
            matches = [n for n, row in enumerate(rows) if fragment.casefold() in row.casefold()]
        assert len(matches) == 1, (ident, fragment, rows)
        n, = matches
        assert self.send(control, 0x186, n) == n  # LB_SETCURSEL does not notify its parent.
        self.send(window, WM_COMMAND, ident | (1 << 16), control)  # LBN_SELCHANGE
        return n

    def archive_command(self, exe, desktop, env, root, *args):
        with self.process(exe.with_name('archive.exe'), desktop, env, root, args) as proc:
            assert self.kernel.WaitForSingleObject(proc.process, 30000) == 0, args
            code = w.DWORD()
            self.checked(self.kernel.GetExitCodeProcess(proc.process, c.byref(code)))
            assert code.value == 0, (args, code.value)


def check_launcher(exe, api, desktop, desk, root, env):
    # Keep inherited settings separate from the portable app. Never launch on the input desktop.
    portable = root / "Preview & QA!"
    portable.mkdir()
    for name in ("audio-capture.exe", "transcribe.exe", "archive.exe", "Start Archive Preview.cmd"):
        shutil.copyfile(exe.with_name(name), portable / name)
    private = portable / "preview-data"
    with api.process(Path(os.environ['SystemRoot']) / 'System32/cmd.exe', desktop, env, portable,
                     ('/d', '/c', 'Start Archive Preview.cmd')) as runner:
        until("preview launcher exits", lambda: api.kernel.WaitForSingleObject(runner.process, 0) == 0)
        app = until("preview app", lambda: api.window(desk, None, "Audio Capture"))
        archive = until("preview starts in Recordings", lambda: api.archive_page(app))
        assert api.shown(archive) and api.user.GetAncestor(archive, 2) == app
        assert Path(api.read_text(api.control(app, 132))) == private / 'Documents/AudioCaptures'
        assert (private / 'archive.db').is_file() and not Path(env['AUDIO_CAPTURE_ARCHIVE']).exists()
        with closing(sqlite3.connect(private / 'archive.db')) as conn:
            assert conn.execute('select count(*) from windows').fetchone() == (0,)
        api.post(app, WM_CLOSE)
        until("preview recorder closed", lambda: not api.window(desk, None, "Audio Capture"))
    assert (private / 'Local/AudioCaptureRust').is_dir()


def main(exe):
    api = ArchiveDesktop()
    with tempfile.TemporaryDirectory(prefix="ac-archive-ui-") as tmp, api.desktop() as (desktop, desk):
        root = Path(tmp) / "profile"
        _, env = create_profile(root)
        db = root / "archive.db"
        env["AUDIO_CAPTURE_ARCHIVE"] = str(db)
        env["USERPROFILE"] = str(root)
        if exe.with_name("Start Archive Preview.cmd").is_file():
            check_launcher(exe, api, desktop, desk, root, env)
        api.archive_command(exe, desktop, env, root, 'seed')
        with closing(sqlite3.connect(db)) as conn, conn:
            budget_id, budget_turn, budget_line, seed_note = conn.execute(
                "select t.window_id,t.id,t.text,n.title from note_sources ns "
                "join notes n on n.id=ns.note_id join turns t on t.id=ns.turn_id "
                "where t.start_ms=1000 and lower(t.text) like '%coverage obvious%'").fetchone()
            hiring_id, hiring_line, hiring_source = conn.execute(
                "select t.window_id,t.text,s.display_name from turns t join sources s on s.id=t.source_id "
                "where t.start_ms=1000 and lower(t.text) like '%hiring plan%'").fetchone()
            source = conn.execute("select window_id,id from turns where window_id=? and start_ms=12000 "
                                  "and person_id is null", (hiring_id,)).fetchone()
            person, = conn.execute("select id from people where state='confirmed' and display_name='Speaker C'").fetchone()
            conn.execute("insert into match_suggestions(id,window_id,turn_id,person_id,score,state,created_at) "
                         "values('proposal',?,?,?,0.85,'suggested',0)", (*source, person))
        with api.process(exe, desktop, env, root) as proc:
            app = until("the real recorder", lambda: api.window(desk, proc.pid, "Audio Capture"))
            archive = until("embedded Recordings on normal launch", lambda: api.archive_page(app), seconds=6)
            assert api.shown(archive) and api.user.GetAncestor(archive, 2) == app
            api.one_frame(desk, proc.pid, app)
            with closing(sqlite3.connect(db)) as conn:
                conn.execute("insert into windows(id,origin,title,started_at,state,revision,created_at,updated_at) values('inflight','test','Other recorder',1,'recording',1,1,1)")
                conn.commit()
            with api.process(exe, desktop, env, root) as second:
                dialog = until("occupied archive notice", lambda: api.window(desk, second.pid, "Audio Capture"), seconds=6)
                children = []
                @api.callback
                def collect(h, unused):
                    children.append(api.read_text(h))
                    return True
                api.user.EnumChildWindows.argtypes = [w.HWND, api.callback, w.LPARAM]
                api.user.EnumChildWindows(dialog, collect, 0)
                assert any("Another Audio Capture session is using this library" in line for line in children), children
                api.post(dialog, WM_CLOSE)
                until("second recorder refuses the occupied archive", lambda: api.kernel.WaitForSingleObject(second.process, 0) == 0, seconds=5)
            with closing(sqlite3.connect(db)) as conn:
                assert conn.execute("select state from windows where id='inflight'").fetchone() == ('recording',)
            def tab(ident):
                api.section(app, ident)
            def status():
                return api.read_text(api.control(archive, 9006))
            def manage_profiles():
                if not api.shown(api.control(archive, 9016)):
                    assert api.read_text(api.control(archive, 9081)) == 'Profiles and suggestions'
                    api.button(archive, 9081)
                assert api.shown(api.control(archive, 9016))
            def h(ident):
                return api.control(archive, ident)

            def note_by_title(title):
                api.set_text(h(TOPIC_FILTER), "budget review")
                until("Budget review topic", lambda: any("budget review" in r.casefold() for r in api.list_rows(h(TOPIC_LIST))))
                api.select_row(archive, TOPIC_LIST, "Budget review")
                api.select_row(archive, NOTES, title)

            query = h(9001)
            assert api.shown(query) and api.shown(h(RECORDING_LIST)), 'Library must start on Recordings.'
            api.send(archive, WM_CLOSE)
            api.send(archive, 0x100, 0x1b, 0)  # Escape without an open preview.
            assert api.archive_page(app) == archive and api.shown(query)
            tab(NAV_TRANSCRIBE)
            until("live capture choices", lambda: not api.shown(archive) and api.shown(api.control(app, 145)))
            # The recording readout is normally hidden when only a transcript is being kept.
            # Show it through the actual Keep audio checkbox; do not select a source or start.
            if not api.shown(api.control(app, 137)):
                api.button(app, 247)
            assert api.shown(api.control(app, 137))
            assert "ready" in api.read_text(api.control(app, 137)).lower()
            assert api.shown(api.control(app, 166)) and api.read_text(api.control(app, 166))
            tab(NAV_RECORDINGS)
            assert api.archive_page(app) == archive and api.shown(archive) and api.shown(query)
            assert api.read_text(api.control(archive, 9011)) == 'All dates'
            assert api.read_text(api.control(archive, 9012)) == 'All coverage'
            until("automatic recording names", lambda: any("hiring plan" in row.casefold()
                  for row in api.list_rows(h(RECORDING_LIST))))
            api.set_text(query, "Hiring plan")
            assert len(api.list_rows(h(RECORDING_LIST))) == 1
            api.button(archive, 9003)
            detail = h(9007)
            until("the filtered recording's transcript", lambda: hiring_line in api.read_text(detail)
                  and hiring_source in api.read_text(detail))
            api.button(archive, 9004)
            until("local export receipt", lambda: 'Exported' in status())
            manifests = list((db.parent / 'exports').rglob('manifest.json'))
            assert len(manifests) == 1
            exported = json.loads(manifests[0].read_text(encoding='utf-8'))['window']
            assert exported['id'] == hiring_id and 'hiring plan' in exported['title'].casefold(), exported
            api.button(archive, 9005)
            until("sample media cannot start playback", lambda: 'playable' in status().lower())
            # Validate a real local media segment and its timestamp without touching an audio endpoint.
            audio = root / 'silence.wav'
            with wave.open(str(audio), 'wb') as out:
                out.setparams((1, 2, 8000, 0, 'NONE', 'not compressed'))
                out.writeframes(bytes(8000 * 2 * 5))
            with closing(sqlite3.connect(db)) as conn:
                cur = conn.execute("update segments set path=? where window_id=?", (str(audio), hiring_id))
                assert cur.rowcount > 0
                conn.commit()
            api.button(archive, 9005)
            assert 'Player ready at 00:00:01' in status() and api.user.IsWindowEnabled(h(9021)), status()
            tab(NAV_SEARCH)
            api.set_text(query, "obvious")
            # Preview must stay in Search; opening the matching recording is explicit.
            dpi_api = api.user.GetDpiForWindow
            dpi_api.argtypes = [c.c_void_p]; dpi_api.restype = c.c_uint
            dpi = dpi_api(archive) or 96
            x, y = 40*dpi//96, 216*dpi//96  # Coordinates in the library child, not in the shell.
            gap = 270*dpi//96
            api.send(archive, 0x201, 1, (gap << 16) | x)
            assert not api.shown(api.control(archive, 9003)), 'click in gap navigated'
            action = api.user.GetDlgItem(archive, 9030)
            assert not action or not api.user.IsWindowEnabled(action), 'click in gap selected a passage'
            api.send(archive, 0x201, 1, (y << 16) | x)
            until("pointer previews without leaving Search", lambda:
                  not api.shown(api.control(archive, 9003)) and
                  api.shown(api.control(archive, 9030)) and
                  'coverage obvious' in api.read_text(api.control(archive, 9029)))
            assert not api.shown(api.control(archive, 9022)), 'preview started playback'
            api.button(archive, 9030)
            until("explicit open at the matched passage", lambda:
                  api.shown(h(9003)) and api.read_text(h(9015)).startswith('00:00:01') and budget_line in api.read_text(detail))
            api.button(archive, 9031)
            assert api.shown(query) and api.read_text(query) == "obvious"
            tab(NAV_PEOPLE)
            manage_profiles()
            api.button(archive, 9008)
            def decided():
                with closing(sqlite3.connect(db)) as conn:
                    return (conn.execute("select state from match_suggestions where id='proposal'").fetchone() == ('accepted',)
                            and conn.execute("select person_id from turns where id=?", (source[1],)).fetchone() == (person,))
            until("explicit review persisted", decided)
            tab(NAV_TOPICS)
            note_by_title(seed_note)
            api.button(archive, REVIEW_SOURCE)
            until("seed note opens its cited passage", lambda: api.shown(detail) and budget_line in api.read_text(detail)
                  and api.read_text(h(9015)).startswith("00:00:01"))
            # Open the search hit by keyboard. Entering Topics from its recording must keep that exact source.
            tab(NAV_SEARCH)
            api.set_text(query, "obvious")
            api.post(api.control(archive, 9028), 0x100, 0x0d, 0)
            until("keyboard previews the exact passage", lambda:
                  api.shown(api.control(archive, 9030)) and
                  "coverage obvious" in api.read_text(api.control(archive, 9029)))
            api.button(archive, 9030)
            until("opening prepares the cited passage", lambda: api.shown(detail) and budget_line in api.read_text(detail))
            tab(NAV_TOPICS)
            note_body = "Budget review. Keep the checked spending estimate."
            api.replace_edit(h(NOTE_BODY), note_body)
            api.button(archive, SAVE_NOTE)
            with closing(sqlite3.connect(db)) as conn:
                note_id, note_title = conn.execute("select id,title from notes where body=?", (note_body,)).fetchone()
                assert conn.execute("select window_id,turn_id,start_ms from note_sources where note_id=?",
                                    (note_id,)).fetchall() == [(budget_id, budget_turn, 1000)]
            assert note_body in api.read_text(h(NOTE_DETAIL))
            tab(NAV_PEOPLE)
            manage_profiles()
            api.choose(archive, 9016, 2)
            assert "Speaker C" in api.read_text(h(9016))
            api.set_text(api.control(archive, 9017), "Reviewed fixture speaker")
            api.button(archive, 9019)
            assert "renamed" in status(), status()
            manage_profiles()
            api.button(archive, 9020)
            until("profile mentions without a search string", lambda: api.shown(query) and not api.read_text(query))
            assert api.read_text(h(9014)) == "Reviewed fixture speaker"
            with closing(sqlite3.connect(db)) as conn:
                mention, = conn.execute("select t.text from turns t join windows w on w.id=t.window_id "
                                        "where t.person_id=? order by w.started_at desc,t.start_ms,t.id limit 1",
                                        (person,)).fetchone()
            api.post(h(9028), 0x100, 0x0d, 0)
            until("mentions preview uses the filtered passage", lambda: api.shown(h(9030)) and mention in api.read_text(h(9029)))
            tab(NAV_TOPICS)
            note_by_title(note_title)
            with closing(sqlite3.connect(db)) as conn:
                assert conn.execute("select state from notes where id=?", (note_id,)).fetchone() == ('stale',)
            api.button(archive, REVIEW_CHANGES)
            assert budget_line in api.read_text(h(NOTE_DETAIL)) and "Confirm" in api.read_text(h(REVIEW_CHANGES))
            api.button(archive, REVIEW_CHANGES)
            with closing(sqlite3.connect(db)) as conn:
                assert conn.execute("select state,revision from notes where id=?", (note_id,)).fetchone() == ('current', 2)
            tab(NAV_TRANSCRIBE)
            assert not api.shown(archive) and api.shown(api.control(app, 145))
            tab(NAV_TOPICS)
            assert api.shown(archive) and note_body in api.read_text(h(NOTE_DETAIL))
            assert not api.user.IsWindowEnabled(h(REVIEW_CHANGES))
            api.one_frame(desk, proc.pid, app)
            api.post(app, WM_CLOSE)
            until("closing the single window exits the app", lambda: api.kernel.WaitForSingleObject(proc.process, 0) == 0)
        print("Single frame: Recordings, live status, filtered transcript, export, player readiness, Search, speaker and cited-note review passed. No playback requested.")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
