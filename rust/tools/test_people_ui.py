"""Prove native capture consent, local setup and People review using generated fixtures only.

Windows; requires a staged transcribe.exe, audio-capture.exe, archive.exe, pinned model assets
and the reader_pcm.rs test companion. No microphone, audible playback or active-desktop input.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes as c
from ctypes import wintypes as w
from contextlib import contextmanager, closing, nullcontext
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event
from uuid import UUID
import wave

# The native reader companion invokes this script with python -I -B --feed.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_live_local import feed
from test_live_native_reader import frame
from test_live_ui_latency import (BM_CLICK, BM_GETCHECK, BS_AUTOCHECKBOX, LIBRARY_SETUP, LIVE,
                                  LIVE_CONSENT, LIVE_DETAILS, LIVE_OUTPUT, LIVE_PEOPLE, LIVE_SCOPE,
                                  LIVE_AUDIO, LIVE_SERVER, LIVE_STATUS, LIVE_STOP, LIVE_TEXT,
                                  TRANSCRIPT_OPTIONS, WM_CLOSE, WM_COMMAND, WS_TABSTOP,
                                  approve_live, private_package, select_sources, set_checkbox, until)
from test_live_worker import MockASR, encode_control, index_for
from test_local_mp4 import create_profile, pick_model
from test_setup_window import EmbeddedSettings
from test_transcribe_workspace import Workspace

RECORDING_LIST = 9060
PROFILE, EXAMPLES, PASSAGE, RAW, ISOLATED, TARGET, ASSIGN, UNASSIGN, FORGET, HISTORY, STOP = range(9070, 9081)
SERVER_MODEL = 'people-ui-loopback'
SERVER_TEXT = 'The generated loopback passage is saved.'
RENAME_TO = 'Reviewed fixture speaker'


class FixtureServer(MockASR):
    def __init__(self):
        super().__init__(response=lambda _: {'text': SERVER_TEXT})
        self.connections = 0
        original = self.httpd.verify_request
        def count(sock, addr):
            self.connections += 1  # Includes GET/probe/invalid uploads, not just well-formed ASR POSTs.
            return original(sock, addr)
        self.httpd.verify_request = count


def under(path, root):
    path = Path(path).resolve()
    assert path.is_relative_to(root.resolve()), ('Expected only private fixture paths', path, root)
    return path


def worker_feed(args):
    """Forward real worker args, Ready, Start, Stop and stdout; substitute only synthetic PCM."""
    env = os.environ
    root = Path(env['PEOPLE_UI_ROOT'])
    audit = under(env['PEOPLE_UI_AUDIT'], root)
    with audit.open('a', encoding='utf-8') as out:
        out.write(json.dumps(args) + '\n')  # Also records a premature launch, before failing closed.
    mode = (root / 'armed-route').read_text(encoding='ascii')
    assert args[:1] == ['live'] and '--confirmed' in args and mode in ('local', 'server', 'people')
    def arg(flag):
        assert args.count(flag) == 1, args
        return args[args.index(flag) + 1]
    source = arg('--source')
    assert source == Path(sys.executable).name and Path(arg('--archive-to')) == Path(env['PEOPLE_UI_DB'])
    assert arg('--archive-id') == env['PEOPLE_UI_ARCHIVE_ID'], 'Native worker received a different library identity than the approved archive'
    assert under(arg('--output-dir'), root).is_dir()
    assert ('--remember-people' in args) == (mode == 'people')
    if mode == 'server':
        assert '--local' not in args and arg('--base-url') == env['PEOPLE_UI_ENDPOINT'] and arg('--model') == SERVER_MODEL
    else:
        assert '--local' in args and not {'--base-url', '--model', '--api-key-env'}.intersection(args)
    child = subprocess.Popen([env['READER_TEST_WORKER'], *args], stdin=subprocess.PIPE,
                             creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        packet, event = frame(sys.stdin.buffer)
        start = event['Start']
        assert start['sources'] == [source]
        child.stdin.write(packet)
        child.stdin.flush()  # Let the real worker publish its draft before any generated words.
        stopped = Event()
        def send_fixture():
            if mode == 'people':
                release = root / 'release-people-pcm'
                until('Settings open before releasing generated PCM', lambda: release.exists() or stopped.is_set(), seconds=90)
                assert release.exists(), 'Recorder stopped before Settings could receive the generated passage'
            class Sink:
                send = child.stdin.write
            last = feed(Sink(), under(env['PEOPLE_UI_WAV'], root), start['first'])
            child.stdin.flush()
            return last
        with ThreadPoolExecutor(max_workers=1) as pool:
            sent = pool.submit(send_fixture)
            try:
                # Drain the silent selected source even while the fixture is held:
                # the harness itself must not stall the recorder's real capture pipe.
                while 'End' not in frame(sys.stdin.buffer)[1]:
                    pass
            finally:
                stopped.set()
            end = sent.result()
        child.stdin.write(encode_control('End', end=end))
        child.stdin.close()
        return child.wait(timeout=45)
    finally:
        if child.poll() is None:
            child.kill(); child.wait(timeout=5)


class Desktop(Workspace):
    def press(self, parent, ident):
        h = self.control(parent, ident)
        assert self.shown(h) and self.user.IsWindowEnabled(h), ident
        self.send(h, BM_CLICK)

    def tab_to(self, top, control):
        # Deliver only to a HWND of the fixture. Let the app's IsDialogMessage loop move focus.
        seen = set()
        focus = self.focus(top) or top
        while focus != control:
            assert focus not in seen, 'Tab wrapped without reaching the visible control'
            seen.add(focus)
            self.post(focus, 0x100, 9, 0x000F0001)
            self.post(focus, 0x101, 9, 0xC00F0001)
            def advanced():
                current = self.focus(top)
                return current if current and current != focus else None
            focus = until('real Tab advances focus', advanced, seconds=2)

    def key_toggle(self, top, control, value):
        self.tab_to(top, control)
        assert self.send(control, BM_GETCHECK) == int(not value)
        self.post(control, 0x100, 32, 0x00390001)
        self.post(control, 0x101, 32, 0xC0390001)
        until('Space toggles the focused checkbox', lambda: self.send(control, BM_GETCHECK) == int(value))

    def consent_layout(self, app):
        consent, start = self.control(app, LIVE_CONSENT), self.control(app, LIVE)
        old = w.RECT(); self.checked(self.user.GetWindowRect(app, c.byref(old)))
        widths = []
        try:
            for width in (1120, 610):
                self.checked(self.user.SetWindowPos(app, None, 0, 0, width, 820, 0x0416))
                self.tab_to(app, consent)
                self.post(consent, 0x100, 9, 0x000F0001)
                self.post(consent, 0x101, 9, 0xC00F0001)
                until('Start immediately follows the approval checkbox in tab order',
                      lambda: self.focus(app) == start, seconds=2)
                client = w.RECT(); self.checked(self.user.GetClientRect(app, c.byref(client)))
                widths.append(client.right)
                a, b = self.bounds(app, consent), self.bounds(app, start)
                for x, y, width, height in (a, b):
                    assert 0 <= x < x + width <= client.right and 0 <= y < y + height <= client.bottom, (client.bottom, a, b)
                beside = abs(a[1]-b[1]) < min(a[3], b[3]) and 0 <= b[0]-(a[0]+a[2]) <= max(a[3], b[3])
                wrapped = 0 <= b[1]-(a[1]+a[3]) <= max(a[3], b[3])
                assert beside or wrapped, ('Approval and Start must be adjacent without overlap', a, b)
            assert widths[0] > widths[1], widths
        finally:
            self.checked(self.user.SetWindowPos(app, None, 0, 0, old.right-old.left, old.bottom-old.top, 0x0416))

    def leave_settings(self, settings):
        self.navigate(settings.app, 'Transcribe')
        assert not self.shown(settings.pane) and self.shown(self.control(settings.app, LIVE_CONSENT))
        self.one_frame(settings.desk, settings.pid, settings.app)

    def people(self, app, *, shortcut=False):
        if shortcut:
            self.post(app, 0x100, 0x73)  # F4 goes through the fixture's actual keyboard loop.
        else:
            self.navigate(app, 'People')
        def selected():
            archive = self.archive_page(app)
            return archive if archive and self.shown(archive) and self.shown(self.control(archive, EXAMPLES)) else None
        archive = until('voice examples on the embedded People page', selected)
        assert self.user.GetAncestor(archive, 2) == app
        return archive

    def example(self, archive, ident):
        listing = self.control(archive, EXAMPLES)
        history = self.control(archive, HISTORY)
        for i in range(self.send(listing, 0x18B)):  # LB_GETCOUNT
            assert self.send(listing, 0x186, i) == i  # LB_SETCURSEL
            self.send(archive, WM_COMMAND, EXAMPLES | (1 << 16), listing)
            text = self.read_text(history)
            if f'Example: {ident}' in text.splitlines():
                return text
        raise AssertionError(f'No visible voice example for {ident}')

    def choose_profile(self, archive, control, name):
        hwnd = self.control(archive, control)
        matches = []
        for i in range(1, self.send(hwnd, 0x146)):  # CB_GETCOUNT; first item is not a profile.
            size = self.send(hwnd, 0x149, i)  # CB_GETLBTEXTLEN
            assert 0 <= size < 8192
            text = c.create_unicode_buffer(size + 1)
            self.send(hwnd, 0x148, i, c.addressof(text))
            if text.value == name or re.search(rf'(?<!\w){re.escape(name)}(?!\w)', text.value):
                matches.append(i)
        assert len(matches) == 1, ('Expected one named fixture profile', name, matches)
        self.choose(archive, control, matches[0])


@contextmanager
def recorder(api, exe, desktop, desk, env, root):
    with api.process(exe, desktop, env, root) as proc:
        app = until('private recorder frame', lambda: api.window(desk, proc.pid, 'Audio Capture'))
        api.one_frame(desk, proc.pid, app)
        yield proc.pid, app
        api.post(app, WM_CLOSE)
        until('fixture recorder exited', lambda: api.kernel.WaitForSingleObject(proc.process, 0) == 0)


def screenshot(api, desk, pid, hwnd, destination):
    """Print only the fixture's main window on its private desktop, including the selected page."""
    title = 'Audio Capture'
    assert api.window(desk, pid, title) == hwnd
    gdi = c.WinDLL('gdi32', use_last_error=True)
    handle = w.HANDLE
    api.bind(api.user, 'PrintWindow', w.BOOL, w.HWND, handle, w.UINT)
    api.bind(gdi, 'CreateCompatibleDC', handle, handle)
    api.bind(gdi, 'CreateDIBSection', handle, handle, c.c_void_p, w.UINT, c.POINTER(c.c_void_p), handle, w.DWORD)
    api.bind(gdi, 'SelectObject', handle, handle, handle)
    api.bind(gdi, 'DeleteObject', w.BOOL, handle)
    api.bind(gdi, 'DeleteDC', w.BOOL, handle)
    rect = w.RECT(); api.checked(api.user.GetClientRect(hwnd, c.byref(rect)))
    width, height = rect.right, rect.bottom
    assert 0 < width <= 8192 and 0 < height <= 8192
    length = width * height * 4
    header = struct.pack('<IiiHHIIiiII', 40, width, -height, 1, 32, 0, length, 0, 0, 0, 0)
    info = c.create_string_buffer(header); bits = c.c_void_p()
    dc = api.checked(gdi.CreateCompatibleDC(None))  # Memory DC, not a desktop/window capture.
    bmp = old = None
    try:
        bmp = api.checked(gdi.CreateDIBSection(dc, info, 0, c.byref(bits), None, 0))
        old = api.checked(gdi.SelectObject(dc, bmp))
        if not api.user.PrintWindow(hwnd, dc, 3):  # PW_CLIENTONLY | PW_RENDERFULLCONTENT
            return {'unavailable': 'PrintWindow declined the private HWND'}
        gdi.GdiFlush()
        pixels = c.string_at(bits, length)
        colors = {pixels[i:i+3] for i in range(0, length, max(1, width * height // 8192) * 4)}
        if len(colors) < 4:
            return {'unavailable': 'Private-window print returned an empty/uniform surface'}
        with destination.open('wb') as out:
            out.write(struct.pack('<2sIHHI', b'BM', 54 + length, 0, 0, 54)); out.write(header); out.write(pixels)
        return {'private_window': title, 'file': str(destination), 'pixels': [width, height]}
    finally:
        if old: gdi.SelectObject(dc, old)
        if bmp: gdi.DeleteObject(bmp)
        gdi.DeleteDC(dc)


def no_work(env, endpoint, folders, audit):
    assert not audit.exists() and endpoint.connections == 0 and not endpoint.requests and not endpoint.errors
    state = Path(env['AUDIO_CAPTURE_STATE_DIR'])
    for sub in ('jobs', 'grants'):
        assert not list((state / sub).glob('*')), f'Unexpected {sub} before Start'
    for folder in folders:
        assert not list(folder.glob('*')), ('Unexpected capture output', folder)


def db_counts(path):
    if not path.exists():
        return (0, 0, 0)
    with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as conn:
        return tuple(conn.execute('select count(*) from ' + table).fetchone()[0] for table in ('windows', 'turns', 'people'))


def models_installed(rows):
    return all(row.endswith(' · Installed') for row in rows)


def configure(api, desk, pid, app, f, env, root, output, recordings, endpoint, snap):
    settings = EmbeddedSettings(api, desk, pid, app).open()
    value = settings.read
    assert not api.shown(api.control(app, LIVE)), 'Settings shares the frame, not the Live audio controls'
    default_db = Path(env['LOCALAPPDATA']) / 'AudioCaptureRust/archive/archive.db'
    assert str(default_db) in value(301) and not api.send(settings.control(311), BM_GETCHECK)
    assert api.send(settings.control(312), BM_GETCHECK) == 1
    settings.wait_models(lambda rows: all(row.endswith(' · Not installed') for row in rows[1:]), seconds=60)
    snap('setup-first-run', app)
    assert settings.can_press(303)
    pick_model(api, desk, pid, settings.form, 303, 'Choose an existing library', f.db)
    api.set_text(settings.control(306), recordings)
    api.set_text(settings.control(308), output)
    settings.press(311)
    assert api.send(settings.control(311), BM_GETCHECK) == 1
    settings.press(314)
    config = root / 'fixture server.json'
    config.write_text(json.dumps({'version': 1, 'endpoint': endpoint.url, 'model': SERVER_MODEL}), encoding='utf-8')
    assert settings.can_press(318)
    pick_model(api, desk, pid, settings.form, 318, 'Import server settings', config)
    # Settings parses the file after its modal picker returns: wait for the fields, not a fixed delay.
    try:
        until('imported server connection shown',
              lambda: value(315) == endpoint.url and value(316) == SERVER_MODEL, seconds=10)
    except TimeoutError:
        raise AssertionError(('Imported server connection not shown', value(315), value(316), value(332)))
    assert api.send(settings.control(312), BM_GETCHECK), 'Import silently selected a server'
    assert settings.can_press(327)
    pick_model(api, desk, pid, settings.form, 327, 'Import local model folder', under(f.offline_assets, root))
    settings.wait_models(models_installed)
    settings.press(1)
    until('active and next-launch archives distinguished', lambda: str(default_db) in value(301) and str(f.db) in value(302)
          and re.search(r'next (launch|start)|restart', value(305), re.I) and 'saved' in value(332).casefold())
    assert str(recordings) in value(306) and str(output) in value(308)
    assert str(Path(env['LOCALAPPDATA'])) in value(324)
    snap('setup-configured', app)
    api.leave_settings(settings)
    return default_db


def scope_check(api, app, source, output, db, mode, people):
    h = api.control(app, LIVE_SCOPE)
    assert api.shown(h) and api.user.GetWindowLongPtrW(h, -16) & WS_TABSTOP
    summary = api.read_text(h)
    # Expanded detail includes the process creation identity inside the PID parentheses.
    assert re.search(re.escape(source.removesuffix(')')) + r'[,)]', summary), summary
    assert all(str(s).casefold() in summary.casefold() for s in (output, db)), summary
    assert 'The audio is not saved.' in summary, summary
    assert api.read_text(api.control(app, LIVE_CONSENT)) == 'I approve this scope'
    if mode == 'local':
        assert re.search(r'\b(no|not|never|nothing|without)\b[^.;\n]{0,50}upload|\bno uploads?\b', summary, re.I), summary
    else:
        assert mode in summary and 'Pending requests can finish after Stop.' in summary, summary
    if people:
        assert re.search(r'clip|sample|excerpt|example', summary, re.I) and re.search(r'fingerprint|voice ?print', summary, re.I), summary
        assert re.search(r'indefinite|until.{0,60}(forg[eo]t|delete|remove|erase)', summary, re.I), summary
    else:
        assert re.search(r'(people off|no voice samples)', summary, re.I), summary
    return summary


@contextmanager
def settings_during_capture(api, desk, pid, app, draft, root, env, preferred):
    """Apply the next route in Settings, then return to Live audio to Stop the unchanged interval."""
    stop = api.control(app, LIVE_STOP)
    until('active interval has a usable Stop', lambda: api.shown(stop) and
          api.read_text(stop) == 'Stop transcription' and api.user.IsWindowEnabled(stop))
    active_scope = api.read_text(api.control(app, LIVE_SCOPE))
    size_before = draft.stat().st_size
    expected = set(re.findall(r'[a-z]{4,}', env['PEOPLE_UI_WORDS'].casefold()))
    preview = api.control(app, 148)
    caption_before = api.read_text(preview)
    settings = EmbeddedSettings(api, desk, pid, app).open()
    pane = settings.pane
    def settings_selected():
        api.one_frame(desk, pid, app)
        assert api.shown(pane) and api.user.IsWindowEnabled(app), 'Settings disabled the recorder'
        assert not api.shown(stop), 'Stop belongs to Live audio, not the Settings page'
    settings_selected()
    assert api.user.IsWindowEnabled(stop), 'Settings disabled the active interval Stop'
    if not api.shown(settings.control(315)):
        settings.press(314)
    api.set_text(settings.control(315), preferred.url)
    settings.press(313)  # Explicitly persist Server; merely entering a URL is not enough.
    assert api.send(settings.control(313), BM_GETCHECK) == 1
    settings.press(1)
    until('applied preferences notice on the embedded page', lambda: settings.read(332) == 'Preferences saved.')
    prefs = Path(env['LOCALAPPDATA']) / 'AudioCaptureRust'
    assert json.loads((prefs / 'library.json').read_bytes())['settings']['prefer_server'] is True
    assert json.loads((prefs / 'transcription.json').read_bytes())['endpoint'] == preferred.url
    assert api.read_text(api.control(app, LIVE_SCOPE)) == active_scope and preferred.url not in active_scope
    assert preferred.connections == 0 and not preferred.requests
    release = root / 'release-people-pcm'
    release.touch(exist_ok=False)
    try:
        def progressing():
            rendered = api.read_text(preview)
            if rendered == caption_before or draft.stat().st_size <= size_before:
                return False
            return all(len(expected.intersection(re.findall(r'[a-z]+', s.casefold()))) >= 2
                       for s in (rendered, draft.read_text(encoding='utf-8')))
        until('new local words reach both the native reader and draft while Settings stays open', progressing, seconds=90)
        settings_selected()
        assert api.read_text(stop) == 'Stop transcription' and api.user.IsWindowEnabled(stop)
        api.leave_settings(settings)
        assert api.user.GetAncestor(pane, 2) == app, 'Leaving Settings must not close it or the recorder'
        assert api.shown(stop) and api.focus(app) == stop, 'Returning to Live audio must reveal and focus Stop'
        assert api.read_text(api.control(app, LIVE_SCOPE)) == active_scope and not api.send(api.control(app, LIVE_SERVER), BM_GETCHECK)
        yield  # The caller clicks the visible Stop and waits for final TXT/status.
        assert not draft.exists() and not api.shown(stop) and api.read_text(api.control(app, LIVE)) == 'Start transcription'
        assert not api.send(api.control(app, LIVE_CONSENT), BM_GETCHECK) and preferred.connections == 0
        assert settings.open().pane == pane, 'Settings must remain embedded and available through Stop'
        settings_selected()
        assert api.send(settings.control(313), BM_GETCHECK) and settings.read(315) == preferred.url
        api.leave_settings(settings)
    finally:
        release.unlink(missing_ok=True)


def approved_interval(api, app, root, env, mode, endpoint, output, *, while_active=None):
    count = len(endpoint.requests)
    connections = endpoint.connections
    files = set(output.glob('Transcript-*.txt'))
    audit = Path(env['PEOPLE_UI_AUDIT'])
    prior = audit.read_text(encoding='utf-8').splitlines() if audit.exists() else []
    approve_live(api, app)
    assert (audit.read_text(encoding='utf-8').splitlines() if audit.exists() else []) == prior
    assert len(endpoint.requests) == count
    armed = root / 'armed-route'
    with armed.open('x', encoding='ascii') as allow:
        allow.write(mode)
    try:
        api.press(app, LIVE)
        draft, = until('real GUI Start created one draft', lambda: list(output.glob('*.partial.txt')), seconds=45)
        with (while_active(draft) if while_active is not None else nullcontext()):
            until('generated speech in the draft before Stop', lambda: f'{Path(sys.executable).name}: ' in draft.read_text(encoding='utf-8'), seconds=90)
            assert api.read_text(api.control(app, LIVE_STOP)) == 'Stop transcription'
            assert not api.shown(api.control(app, LIVE)) and not api.user.IsWindowEnabled(api.control(app, LIVE_CONSENT))
            api.press(app, LIVE_STOP)
            def published():
                return (not draft.exists()) and {p for p in output.glob('Transcript-*.txt') if not p.name.endswith('.partial.txt')} - files
            saved, = until('Stop published final text', published, seconds=60)
            until('final file acknowledged by the recorder', lambda: str(saved) in api.read_text(api.control(app, LIVE_STATUS)))
    finally:
        armed.unlink()
    index, events = index_for(saved)
    with index.open('rb') as stream:
        checksum = hashlib.file_digest(stream, 'sha256').hexdigest()
    with closing(sqlite3.connect(Path(env['PEOPLE_UI_DB']).as_uri() + '?mode=ro', uri=True)) as conn:
        assert conn.execute("select count(*) from windows where origin='live-index' and source_hash=?", (checksum,)).fetchone() == (1,)
    speech = [row for row in events if row['type'] == 'speech']
    assert speech and events[-1]['type'] == 'end' and not any(row['type'] == 'recording' for row in events)
    assert all(row['source'] == Path(sys.executable).name for row in speech)
    assert api.shown(api.control(app, LIVE)) and not api.shown(api.control(app, LIVE_STOP))
    assert api.send(api.control(app, LIVE_CONSENT), BM_GETCHECK) == 0 and not api.user.IsWindowEnabled(api.control(app, LIVE))
    rows = audit.read_text(encoding='utf-8').splitlines()
    assert rows[:-1] == prior and len(rows) == len(prior) + 1
    args = json.loads(rows[-1])
    assert ('--remember-people' in args) == (mode == 'people')
    if mode == 'server':
        assert [r.model for r in endpoint.requests[count:]] == [SERVER_MODEL]
        assert SERVER_TEXT in saved.read_text(encoding='utf-8')
    else:
        assert endpoint.connections == connections and len(endpoint.requests) == count and SERVER_TEXT not in saved.read_text(encoding='utf-8')
        expected = set(re.findall(r'[a-z]{4,}', env['PEOPLE_UI_WORDS'].casefold()))
        assert len(expected & set(re.findall(r'[a-z]+', ' '.join(row['text'] for row in speech).casefold()))) >= 2
    return saved


def exercise_routes(api, desktop, desk, pid, app, root, f, env, output, recordings, endpoint, preferred, snap):
    from test_people_library import read_examples
    api.navigate(app, 'Transcribe')
    h = lambda ident: api.control(app, ident)
    api.one_frame(desk, pid, app)
    assert api.send(h(LIVE_PEOPLE), BM_GETCHECK) == 1 and not api.send(h(LIVE_SERVER), BM_GETCHECK)
    assert not api.send(h(LIVE_CONSENT), BM_GETCHECK) and not api.user.IsWindowEnabled(h(LIVE))
    settings = EmbeddedSettings(api, desk, pid, app).open()
    value = settings.read
    assert all(str(f.db) in value(i) for i in (301, 302)) and str(recordings) in value(306) and str(output) in value(308)
    assert api.send(settings.control(311), BM_GETCHECK) and api.send(settings.control(312), BM_GETCHECK)
    settings.wait_models(models_installed, seconds=90)
    settings.press(314)
    assert value(315) == endpoint.url and value(316) == SERVER_MODEL
    settings.press(329)  # Show settings locations, without opening files or the shell.
    prefs = Path(env['LOCALAPPDATA']) / 'AudioCaptureRust'
    assert all(str(prefs / name) in value(330) for name in ('library.json', 'settings.json', 'transcription.json'))
    snap('setup-restored', app)
    api.leave_settings(settings)
    program = Path(sys.executable)
    silent = ('-I', '-B', '-c', 'import threading; threading.Event().wait()')
    audit = Path(env['PEOPLE_UI_AUDIT'])
    def unchanged():
        no_work(env, endpoint, [output, recordings], audit)
    def revoked():
        assert not api.send(h(LIVE_CONSENT), BM_GETCHECK) and not api.user.IsWindowEnabled(h(LIVE))
        api.send(h(LIVE), BM_CLICK)
        api.send(app, WM_COMMAND, LIVE, h(LIVE))  # Also guard a stale queued command.
        assert api.read_text(h(LIVE)) == 'Start transcription' and not api.shown(h(LIVE_STOP))
        unchanged()
    with api.process(program, desktop, env, root, silent) as a, api.process(program, desktop, env, root, silent) as b:
        until('restored local Whisper ready', lambda: api.read_text(h(203)).startswith('Ready.'))
        scope = select_sources(api, app, [a.pid])
        until('People models and selected fixture source ready', lambda: api.user.IsWindowEnabled(h(LIVE_CONSENT)))
        collapsed = scope_check(api, app, scope, output, f.db, 'local', True)
        api.press(app, LIVE_DETAILS)
        expanded = scope_check(api, app, scope, output, f.db, 'local', True)
        assert expanded != collapsed and len(expanded) > len(collapsed), (collapsed, expanded)
        assert f'Library ID: {f.archive_id}' in expanded.splitlines()
        api.press(app, LIVE_DETAILS)
        assert api.read_text(h(LIVE_SCOPE)) == collapsed
        revoked()
        assert not api.shown(h(LIVE_SERVER)) and not api.shown(h(LIVE_OUTPUT))
        api.press(app, TRANSCRIPT_OPTIONS)
        assert api.shown(h(LIVE_SERVER)) and api.shown(h(LIVE_OUTPUT))
        for ident in (LIVE_SCOPE, LIVE_PEOPLE, LIVE_DETAILS, LIBRARY_SETUP, LIVE_SERVER, LIVE_CONSENT):
            api.tab_to(app, h(ident))
        assert api.user.GetWindowLongPtrW(h(LIVE_CONSENT), -16) & 0xF == BS_AUTOCHECKBOX
        api.key_toggle(app, h(LIVE_CONSENT), True)
        until('Space authorizes only Start', lambda: api.user.IsWindowEnabled(h(LIVE)))
        api.consent_layout(app)
        unchanged()
        scope = select_sources(api, app, [b.pid])  # Same executable name; a different process instance.
        revoked()
        approve_live(api, app)
        alternate = root / 'Other transcripts'; alternate.mkdir()
        api.set_text(h(LIVE_OUTPUT), alternate)
        scope_check(api, app, scope, alternate, f.db, 'local', True)
        revoked()
        assert not list(alternate.iterdir())
        api.set_text(h(LIVE_OUTPUT), output)
        approve_live(api, app)
        set_checkbox(api, h(LIVE_PEOPLE), False)
        revoked()
        approve_live(api, app)
        set_checkbox(api, h(LIVE_SERVER), True)
        scope_check(api, app, scope, output, f.db, endpoint.url, False)
        revoked()
        approve_live(api, app)
        set_checkbox(api, h(LIVE_SERVER), False)
        scope_check(api, app, scope, output, f.db, 'local', False)
        revoked()
        api.tab_to(app, h(LIVE_SCOPE))
        snap('local-capture', app)
        before = read_examples(f.db)
        local = approved_interval(api, app, root, env, 'local', endpoint, output)
        local_text = local.read_bytes()
        assert read_examples(f.db) == before and not endpoint.requests
        set_checkbox(api, h(LIVE_SERVER), True)
        assert not endpoint.requests and not api.user.IsWindowEnabled(h(LIVE))
        approved_interval(api, app, root, env, 'server', endpoint, output)
        assert local.read_bytes() == local_text and read_examples(f.db) == before
        set_checkbox(api, h(LIVE_SERVER), False)
        set_checkbox(api, h(LIVE_PEOPLE), True)
        scope_check(api, app, scope, output, f.db, 'local', True)
        saved = approved_interval(api, app, root, env, 'people', endpoint, output, while_active=lambda draft:
            settings_during_capture(api, desk, pid, app, draft, root, env, preferred))
        _, events = index_for(saved)
        header = events[0]
        matches = [e for e in read_examples(f.db).values() if e.interval == header['interval'] and e.session == header['session']]
        assert matches and all(e.source == program.name and e.end > e.first and e.pcm_size and e.embedding_size for e in matches), matches
    from test_people_library import MEDIA
    assert not list(recordings.glob('*')) and not any(p.suffix.casefold() in MEDIA for folder in
        (Path(env['USERPROFILE']), output, alternate) for p in folder.rglob('*') if p.is_file())


def decide(api, desk, pid, app, f, snap=None):
    from test_people_library import history, read_examples
    assigned = [e for e in f.examples.values() if e.person_id]
    linked = [e for e in assigned if e.turn_id and e.text]
    assert len(linked) >= 2, 'Need two originally linked fixture passages to verify navigation and transcript preservation.'
    move, forget = linked[:2]
    target = next(e for e in assigned if e.person_id != move.person_id and e.id != forget.id)
    clear = next(e for e in assigned if e.id not in (move.id, forget.id, target.id))
    page = api.people(app)
    api.choose_profile(page, PROFILE, move.person_name)
    detail = api.example(page, move.id)
    assert move.source in detail, detail
    listing = api.control(page, EXAMPLES)
    i = api.send(listing, 0x188)  # LB_GETCURSEL
    size = api.send(listing, 0x18A, i)  # LB_GETTEXTLEN
    assert 0 < size < 8192
    row = c.create_unicode_buffer(size + 1)
    api.send(listing, 0x189, i, c.addressof(row))
    assert move.source in row.value and len(re.findall(r'\d+:\d{2}:\d{2}\.\d{3}', row.value)) >= 2, row.value
    for button in (RAW, ISOLATED, PASSAGE):
        assert api.shown(api.control(page, button)) and api.user.IsWindowEnabled(api.control(page, button))
    assert not api.user.IsWindowEnabled(api.control(page, STOP)), 'Selecting an example started playback'
    if snap is not None:
        snap('people-evidence', app)
    api.press(page, PASSAGE)
    until('linked transcript passage on Recordings', lambda: api.shown(api.control(page, RECORDING_LIST))
          and move.text in api.read_text(api.control(page, 9007)))
    assert not (api.shown(api.control(page, 9022)) and api.user.IsWindowEnabled(api.control(page, 9022))), 'Opening the passage started playback'
    page = api.people(app)
    api.choose_profile(page, PROFILE, move.person_name)
    api.set_text(api.control(page, 9017), RENAME_TO)
    api.press(page, 9019)
    until('display name persisted', lambda: read_examples(f.db)[move.id].person_name == RENAME_TO)
    def choose(example):
        api.choose(page, PROFILE, 0)
        return api.example(page, example.id)
    choose(move)
    api.choose_profile(page, TARGET, target.person_name)
    api.press(page, ASSIGN)
    until('assignment belongs to the selected profile', lambda: read_examples(f.db)[move.id].person_id == target.person_id)
    assert any(old == move.person_id and new == target.person_id for _, old, new, _ in history(f.db, move.id))
    choose(clear)
    api.press(page, UNASSIGN)
    until('human-cleared example stays in review', lambda: read_examples(f.db)[clear.id].person_id is None)
    assert any(old == clear.person_id and new is None for _, old, new, _ in history(f.db, clear.id))
    assert 'unassigned by review' in api.example(page, clear.id).casefold()
    choose(forget)
    initial_history = history(f.db, forget.id)
    # The visible total is library-wide, not the number on this list page or the DB file size.
    count = len(read_examples(f.db))
    usage = lambda n: f'All People: {n} clips' in api.read_text(api.control(page, 9087))
    assert usage(count) and 'raw PCM' in api.read_text(api.control(page, 9087))
    for accept in (False, True):
        api.post(api.control(page, FORGET), BM_CLICK)
        modal = until('explicit forget confirmation', lambda: api.window(desk, pid, 'Forget voice example?'))
        assert api.send(modal, 0x0400) & 0xFFFF == 7, 'Forget must not be the default answer'  # DM_GETDEFID
        api.post(api.control(modal, 6 if accept else 7), BM_CLICK)
        until('forget confirmation closed', lambda: not api.window(desk, pid, 'Forget voice example?'))
        api.one_frame(desk, pid, app)
        if not accept:
            assert forget.id in read_examples(f.db) and history(f.db, forget.id) == initial_history
            assert usage(count), 'Cancelling Forget altered the retained clip total'
    until('forgotten clip disappears', lambda: forget.id not in read_examples(f.db))
    assert len(history(f.db, forget.id)) > len(initial_history)
    until('People reports the remaining retained clips', lambda: usage(count - 1))
    return move, target, clear, forget


def persisted(api, app, f, decisions):
    from test_people_library import history, read_examples
    move, target, clear, forget = decisions
    remaining = read_examples(f.db)
    assert remaining[move.id].person_id == target.person_id and remaining[clear.id].person_id is None
    assert remaining[move.id].state == 'manual' and remaining[clear.id].state == 'unassigned'
    assert forget.id not in remaining and target.id in remaining
    assert any(old == move.person_id and new == target.person_id for _, old, new, _ in history(f.db, move.id))
    assert any(old == clear.person_id and new is None for _, old, new, _ in history(f.db, clear.id))
    assert any(re.search('forget|forgot', action, re.I) for action, _, _, _ in history(f.db, forget.id))
    page = api.people(app)
    assert f'All People: {len(remaining)} clips' in api.read_text(api.control(page, 9087))
    api.choose_profile(page, PROFILE, RENAME_TO)  # Name survived restart/retry, independent of display order.
    api.choose_profile(page, PROFILE, target.person_name)
    assert 'corrected by review' in api.example(page, move.id).casefold()
    api.choose(page, PROFILE, 0)
    assert 'unassigned by review' in api.example(page, clear.id).casefold()
    listing = api.control(page, EXAMPLES)
    for i in range(api.send(listing, 0x18B)):
        api.send(listing, 0x186, i); api.send(page, WM_COMMAND, EXAMPLES | (1 << 16), listing)
        assert forget.id not in api.read_text(api.control(page, HISTORY))
    with closing(sqlite3.connect(f.db.as_uri() + '?mode=ro', uri=True)) as conn:
        assert conn.execute('select text from turns where id=?', (forget.turn_id,)).fetchone() == (forget.text,)
        assert conn.execute('select state, pcm is null, embedding is null from people_voice_evidence where id=?',
                            (forget.id,)).fetchone() == ('forgotten', 1, 1)


def restored_server_without_consent(api, desktop, desk, pid, app, env, root, output, db, preferred):
    """Show an otherwise startable, explicitly saved server route on an ordinary fresh launch."""
    api.navigate(app, 'Transcribe')
    h = lambda i: api.control(app, i)
    api.press(app, TRANSCRIPT_OPTIONS)
    assert api.shown(h(LIVE_SERVER))
    assert api.send(h(LIVE_SERVER), BM_GETCHECK) == 1 and not api.send(h(LIVE_CONSENT), BM_GETCHECK)
    assert not api.user.IsWindowEnabled(h(LIVE)) and preferred.connections == 0
    # A valid selected source distinguishes missing consent from no source/missing models.
    program = Path(sys.executable)
    with api.process(program, desktop, env, root, ('-I', '-B', '-c', 'import threading; threading.Event().wait()')) as silent:
        source = select_sources(api, app, [silent.pid])
        until('restored server scope ready to review', lambda: api.user.IsWindowEnabled(h(LIVE_CONSENT)))
        scope_check(api, app, source, output, db, preferred.url, True)
        api.press(app, LIVE_DETAILS)
        assert f"Library ID: {env['PEOPLE_UI_ARCHIVE_ID']}" in api.read_text(h(LIVE_SCOPE)).splitlines()
        api.press(app, LIVE_DETAILS)
        assert not api.send(h(LIVE_CONSENT), BM_GETCHECK) and not api.user.IsWindowEnabled(h(LIVE))
        api.send(h(LIVE), BM_CLICK)
        api.send(app, WM_COMMAND, LIVE, h(LIVE))
        assert api.read_text(h(LIVE)) == 'Start transcription' and not list(output.glob('*.partial.txt'))
        assert not api.shown(h(LIVE_STOP))
        api.one_frame(desk, pid, app)
        assert preferred.connections == 0 and not preferred.requests


def exercise_decisions(fixture, exe):
    """Reusable independent UI proof against a DB created by seed_library, never an operator DB."""
    root = fixture.root.resolve(); under(fixture.db, root)
    env = dict(fixture.env, AUDIO_CAPTURE_ARCHIVE=str(fixture.db))
    for name in ('USERPROFILE', 'LOCALAPPDATA', 'AUDIO_CAPTURE_STATE_DIR'):
        under(env[name], root)
    api = Desktop()
    with TemporaryDirectory(dir=root) as tmp, api.desktop() as (desktop, desk):
        gui = private_package(Path(tmp) / 'review', exe, fixture.worker)
        with recorder(api, gui, desktop, desk, env, root) as (pid, app):
            decisions = decide(api, desk, pid, app, fixture)
        fixture.retry()
        with recorder(api, gui, desktop, desk, env, root) as (_, app):
            persisted(api, app, fixture, decisions)


def seeded_upgrade(api, desktop, desk, exe, f, env, root, endpoint):
    from test_people_library import read_examples
    assert 'AUDIO_CAPTURE_ARCHIVE' not in f.env and not (f.app / 'library.json').exists()
    original = db_counts(f.db)
    assert all(original), 'Fixture must already contain archived sessions, turns, and people'
    # Simulate an established installation that predates library.json, not a named
    # preview override. Merely finding existing models/people must not start capture.
    upgrade = dict(f.env, **{k: v for k, v in env.items() if k.startswith(('READER_', 'PEOPLE_UI_'))})
    with recorder(api, exe, desktop, desk, upgrade, root) as (_, app):
        archive = until('seeded upgrade opens the embedded Recordings pane', lambda: api.archive_page(app))
        assert api.shown(archive) and api.shown(api.control(archive, RECORDING_LIST))
        assert not api.shown(api.control(app, LIVE))
        assert api.people(app, shortcut=True) == archive
        api.navigate(app, 'Transcribe')
        assert not api.send(api.control(app, LIVE_CONSENT), BM_GETCHECK) and not api.user.IsWindowEnabled(api.control(app, LIVE))
        assert not api.send(api.control(app, LIVE_PEOPLE), BM_GETCHECK) and not api.send(api.control(app, LIVE_SERVER), BM_GETCHECK)
    assert db_counts(f.db) == original and read_examples(f.db) == f.examples
    assert not Path(env['PEOPLE_UI_AUDIT']).exists() and endpoint.connections == 0


def check(args):
    from test_people_library import RATE, at_48k, library_id, seed_library
    worker = args.exe.resolve(strict=True); exe = worker.with_name('audio-capture.exe')
    assets = args.assets.resolve(strict=True); feeder = args.feeder.resolve(strict=True)
    args.evidence.mkdir(parents=True, exist_ok=True)
    report = {'screenshots': {}}
    with TemporaryDirectory(dir=args.scratch) as tmp:
        root = Path(tmp).resolve()
        f = seed_library(worker, assets, root / 'generated library', whisper_dir=args.whisper_dir)
        under(f.db, root); under(f.worker, root)
        assert str(UUID(f.archive_id)) == f.archive_id, 'The selected fixture library must have a canonical UUID'
        # This generated holdout sentence was not part of the three bootstrap
        # examples. Only the third native Start authorizes retaining it.
        phrase = f.clips[0, 3]
        wave_path = root / 'generated-ui-holdout.wav'
        with wave.open(str(wave_path), 'wb') as wav:
            wav.setparams((1, 2, RATE, 0, 'NONE', 'not compressed'))
            wav.writeframes(at_48k(phrase.pcm))
        home = root / 'fresh profile'
        _, env = create_profile(home); del env['AUDIO_CAPTURE_ARCHIVE']  # Exercise actual saved binding, not an override.
        for name in ('Desktop', 'Documents'):
            (home / name).mkdir()
        output, recordings = root / 'Chosen transcripts & café', root / 'Chosen recordings'
        output.mkdir(); recordings.mkdir()
        audit = root / 'native-live-args.jsonl'
        api = Desktop()
        with FixtureServer() as endpoint, FixtureServer() as preferred, api.desktop() as (desktop, desk):
            env.update(READER_TEST_WORKER=str(f.worker), READER_TEST_PYTHON=sys.executable,
                       READER_TEST_SCRIPT=str(Path(__file__).resolve()), PEOPLE_UI_DB=str(f.db), PEOPLE_UI_ROOT=str(root),
                       PEOPLE_UI_ARCHIVE_ID=f.archive_id,
                       PEOPLE_UI_AUDIT=str(audit), PEOPLE_UI_ENDPOINT=endpoint.url, PEOPLE_UI_WAV=str(wave_path),
                       PEOPLE_UI_WORDS=phrase.words)
            def snap(name, app):
                report['screenshots'][name] = screenshot(api, desk, pid, app, args.evidence / (name + '.bmp'))
            first = private_package(root / 'first app', exe, feeder)
            seeded_upgrade(api, desktop, desk, first, f, env, root, endpoint)
            with recorder(api, first, desktop, desk, env, root) as (pid, app):
                assert api.shown(api.control(app, LIBRARY_SETUP)) and api.shown(api.control(app, LIVE_CONSENT))
                invitation = api.read_text(api.control(app, 230))
                assert 'Open Settings' in invitation and 'Setup never starts capture.' in invitation, invitation
                assert api.shown(api.control(app, LIVE_TEXT)) and api.send(api.control(app, LIVE_TEXT), BM_GETCHECK)
                assert api.shown(api.control(app, LIVE_AUDIO)) and not api.send(api.control(app, LIVE_AUDIO), BM_GETCHECK)
                assert not api.send(api.control(app, LIVE_PEOPLE), BM_GETCHECK) and not api.send(api.control(app, LIVE_SERVER), BM_GETCHECK)
                assert not api.send(api.control(app, LIVE_CONSENT), BM_GETCHECK) and not api.user.IsWindowEnabled(api.control(app, LIVE))
                assert not api.shown(api.control(app, LIVE_STOP))
                no_work(env, endpoint, [output, recordings], audit)
                page = api.people(app)
                assert api.send(api.control(page, EXAMPLES), 0x18B) == 0
                until('People identifies uninstalled models on a fresh profile',
                      lambda: 'not installed' in api.read_text(api.control(page, 9082)).casefold())
                assert 'no retained voice examples' in api.read_text(api.control(page, HISTORY)).casefold()
                assert all(not api.user.IsWindowEnabled(api.control(page, i)) for i in (RAW, ISOLATED, ASSIGN, FORGET))
                snap('people-empty', app)
                api.navigate(app, 'Transcribe')
                # A valid source does not override a missing People model or grant capture.
                with api.process(Path(sys.executable), desktop, env, root,
                                 ('-I', '-B', '-c', 'import threading; threading.Event().wait()')) as silent:
                    select_sources(api, app, [silent.pid])
                    set_checkbox(api, api.control(app, LIVE_PEOPLE), True)
                    until('missing People models block the reviewed scope', lambda:
                          'People models: missing.' in api.read_text(api.control(app, LIVE_SCOPE)))
                    assert not api.user.IsWindowEnabled(api.control(app, LIVE_CONSENT))
                    assert not api.user.IsWindowEnabled(api.control(app, LIVE))
                    api.send(app, WM_COMMAND, LIVE, api.control(app, LIVE))
                    assert not api.shown(api.control(app, LIVE_STOP))
                    no_work(env, endpoint, [output, recordings], audit)
                    set_checkbox(api, api.control(app, LIVE_PEOPLE), False)
                default_db = configure(api, desk, pid, app, f, env, root, output, recordings, endpoint, snap)
                assert not api.send(api.control(app, LIVE_CONSENT), BM_GETCHECK)
                no_work(env, endpoint, [output, recordings, home / 'Documents/AudioCaptures',
                        Path(env['LOCALAPPDATA']) / 'AudioCaptureRust/Transcripts'], audit)
                assert db_counts(default_db) == (0, 0, 0)
                assert library_id(default_db) != f.archive_id, 'Fresh default and configured fixture archives must be distinct'
            moved = private_package(root / 'moved app', exe, feeder)
            with recorder(api, moved, desktop, desk, env, root) as (pid, app):
                exercise_routes(api, desktop, desk, pid, app, root, f, env, output, recordings, endpoint, preferred, snap)
                decisions = decide(api, desk, pid, app, f, snap)
            f.retry()  # Same original evidence after human decisions, then another real application launch.
            startup_audit = audit.read_bytes()
            published = {p.name: p.stat().st_size for p in output.iterdir()}
            with recorder(api, moved, desktop, desk, env, root) as (pid, app):
                restored_server_without_consent(api, desktop, desk, pid, app, env, root, output, f.db, preferred)
                persisted(api, app, f, decisions)
                snap('people-reviewed', app)
            assert not preferred.requests and preferred.connections == 0, 'Stored preference contacted its server'
            assert audit.read_bytes() == startup_audit and {p.name: p.stat().st_size for p in output.iterdir()} == published
            assert db_counts(default_db) == (0, 0, 0)
            assert endpoint.connections == len(endpoint.requests) == 1
            report.update(loopback_posts=len(endpoint.requests), approved_native_starts=len(audit.read_text(encoding='utf-8').splitlines()),
                          source_folder_route_retention_revoke=True, local_without_upload=True, saved_library_after_move=True,
                          seeded_upgrade_stays_in_archive=True, seeded_upgrade_selects_recordings=True, checked_model_status=True,
                          disclosed_library_id_matches_worker=True,
                          settings_open_during_local_progress_and_stop=True, stop_after_returning_to_live_audio=True,
                          persisted_server_without_connections=True,
                          decisions_survived_replay=True, audio_played=False)
    (args.evidence / 'people-ui.json').write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(report))


if __name__ == '__main__':
    if sys.argv[1:2] == ['--feed']:
        sys.exit(worker_feed(sys.argv[2:]))
    parser = argparse.ArgumentParser(description=__doc__)
    for option, hint in [('exe', 'Packaged transcribe.exe beside audio-capture.exe, archive.exe and portable English Whisper'),
                         ('assets', 'Local directory of pinned Alkove models; no network download'),
                         ('feeder', 'Compiled tools/fixtures/reader_pcm.rs test companion'),
                         ('scratch', 'Existing writable fixture directory'), ('evidence', 'Directory for private-window screenshots/receipt')]:
        parser.add_argument('--' + option, type=Path, required=True, help=hint)
    parser.add_argument('--whisper-dir', type=Path, help='Verified English Whisper assets if not beside the worker')
    check(parser.parse_args())
