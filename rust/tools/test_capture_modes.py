"""Exercise the real Keep, approval, Start and Stop controls with one silent program."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import sys
from tempfile import TemporaryDirectory
import wave

from test_archive_ui import ArchiveDesktop
from test_catchup import EPOCH_MS, orphan_index
from test_live_ui_latency import (
    BM_GETCHECK, LIVE, LIVE_AUDIO, LIVE_CONSENT, LIVE_PEOPLE, LIVE_SCOPE, LIVE_STOP, LIVE_TEXT,
    RECORDING_STATUS, WM_CLOSE, WM_COMMAND, approve_live, private_package, select_sources,
    set_checkbox, until,
)
from test_live_worker import index_for
from test_local_mp4 import create_profile
from test_setup_window import EmbeddedSettings


def check(exe, scratch):
    api = ArchiveDesktop()
    with TemporaryDirectory(dir=scratch) as tmp, api.desktop() as (desktop, desk):
        root = Path(tmp).resolve()
        candidate = private_package(root / 'package', exe, whisper=True)
        home = root / 'profile'
        _, env = create_profile(home)
        local = Path(env['LOCALAPPDATA']) / 'AudioCaptureRust'
        recordings = home / 'Recordings'
        transcripts = local / 'Transcripts'
        recordings.mkdir()
        local.mkdir()
        (local / 'settings.json').write_text(json.dumps({'version': 1, 'settings': {
            'folder': str(recordings), 'format': 'wav', 'channels': 1, 'separate': True,
            'mixed': False, 'active_only': False, 'skip_silence': False, 'system': False, 'mic': None,
        }}), encoding='utf-8')
        program = Path(sys.executable)
        with api.process(program, desktop, env, home, ('-I', '-B', '-c', 'import threading; threading.Event().wait()')) as silent, \
             api.process(candidate, desktop, env, home) as proc:
            app = until('private main window', lambda: api.window(desk, proc.pid, 'Audio Capture'))
            api.navigate(app, 'Transcribe')
            control = lambda ident: api.control(app, ident)
            caption = lambda ident: api.read_text(control(ident))
            checked = lambda ident: api.send(control(ident), BM_GETCHECK)
            shown = lambda ident: api.shown(control(ident))
            enabled = lambda ident: api.user.IsWindowEnabled(control(ident))
            keep = lambda ident, value: set_checkbox(api, control(ident), value)
            assert checked(LIVE_TEXT) and not checked(LIVE_AUDIO) and not checked(LIVE_PEOPLE)
            until('bundled English model ready', lambda: caption(203).startswith('Ready.'))
            selected = select_sources(api, app, [silent.pid], program)
            assert selected in caption(LIVE_SCOPE) and not shown(LIVE_STOP)
            api.one_frame(desk, proc.pid, app)

            def start(label):
                assert shown(LIVE) and caption(LIVE) == label, (label, caption(LIVE), caption(LIVE_SCOPE))
                approve_live(api, app)
                api.button(app, LIVE)

            def running(label):
                until(label, lambda: shown(LIVE_STOP) and enabled(LIVE_STOP) and caption(LIVE_STOP) == label)
                assert not shown(LIVE) and not checked(LIVE_CONSENT) and not enabled(LIVE_CONSENT)
                api.one_frame(desk, proc.pid, app)

            # Removing or adding a Keep choice invalidates the reviewed scope, even if Start was queued.
            approve_live(api, app)
            keep(LIVE_AUDIO, True)
            assert not checked(LIVE_CONSENT) and not enabled(LIVE) and caption(LIVE) == 'Start both'
            api.send(app, WM_COMMAND, LIVE, control(LIVE))
            assert not shown(LIVE_STOP) and not any(recordings.iterdir()) and not list(transcripts.glob('*'))
            keep(LIVE_AUDIO, False)
            keep(LIVE_TEXT, False)
            assert 'Choose what to keep: a live transcript, the audio, or both.' in caption(LIVE_SCOPE)
            assert not enabled(LIVE_CONSENT) and not checked(LIVE_CONSENT) and not enabled(LIVE)
            assert not enabled(LIVE_PEOPLE) and not shown(LIVE_STOP)
            keep(LIVE_AUDIO, True)
            scope = caption(LIVE_SCOPE)
            assert selected in scope and 'No transcript is written.' in scope, scope
            assert f'The audio is saved to: {recordings}' in scope and not enabled(LIVE_PEOPLE), scope
            start('Start recording')
            running('Stop recording')
            first_part, = until('first recording file', lambda: list(recordings.glob('*.wav.part')))
            first = first_part.with_suffix('')  # Only a finalized segment has the public .wav name.
            library = Path(env['AUDIO_CAPTURE_ARCHIVE']).as_uri() + '?mode=ro'
            with closing(sqlite3.connect(library, uri=True)) as db:
                def active_id():
                    rows = db.execute("SELECT id, folder, title FROM windows WHERE origin='capture' AND state='recording'").fetchall()
                    if rows:
                        (ident, folder, title), = rows
                        assert Path(folder) == recordings and selected in title, rows
                        return ident

                def archived(window_id, track):
                    rows = db.execute('SELECT path,bytes FROM segments WHERE window_id=?', (window_id,)).fetchall()
                    return track.is_file() and [(Path(p), size) for p, size in rows] == [(track, track.stat().st_size)]

                first_id = until('audio-only recording in library', active_id)
                assert shown(RECORDING_STATUS) and str(recordings) in caption(RECORDING_STATUS)
                assert db.execute('SELECT count(*) FROM transcripts').fetchone() == (0,)
                # Hold the original file open. Growth on this handle, not merely its pathname,
                # proves both adding and stopping transcription leave the same recording running.
                with first_part.open('rb') as track:
                    until('audio-only PCM', lambda: track.seek(0, 2) > 44)
                    assert not list(transcripts.glob('*')) and not list(home.rglob('Transcript-*.txt'))
                    keep(LIVE_TEXT, True)
                    scope = caption(LIVE_SCOPE)
                    assert selected in scope and f'The audio is being saved to: {recordings}' in scope, scope
                    assert 'No audio is uploaded for transcription.' in scope and str(transcripts) in scope, scope
                    start('Start transcription')
                    running('Stop both')
                    draft, = until('transcription added to running audio', lambda: list(transcripts.glob('*.partial.txt')))
                    before = track.seek(0, 2)
                    until('original audio grows with transcript', lambda: track.seek(0, 2) > before)
                    assert active_id() == first_id and list(recordings.glob('*.wav*')) == [first_part]
                    keep(LIVE_TEXT, False)
                    running('Stop transcription')
                    api.button(app, LIVE_STOP)
                    running('Stop recording')
                    until('transcript finalized while audio continues', lambda: not draft.exists() and list(transcripts.glob('*.txt')))
                    before = track.seek(0, 2)
                    until('original audio grows after transcript stops', lambda: track.seek(0, 2) > before)
                    assert active_id() == first_id and list(recordings.glob('*.wav*')) == [first_part]
                api.button(app, LIVE_STOP)
                until('first audio finalized in library', lambda: archived(first_id, first) and not active_id())
                assert not shown(LIVE_STOP) and shown(LIVE) and not enabled(LIVE)
                first_files = set(transcripts.iterdir())
                final, = transcripts.glob('*.txt')
                index, events = index_for(final)
                assert first_files == {final, index} and events[-1]['type'] == 'end'

                # One grant from idle starts two outputs; one Stop finalizes both.
                keep(LIVE_TEXT, True)
                scope = caption(LIVE_SCOPE)
                assert selected in scope and str(transcripts) in scope and f'The audio is saved to: {recordings}' in scope
                start('Start both')
                running('Stop both')
                second_part, = until('new audio for Start both', lambda: list(recordings.glob('*.wav.part')))
                second = second_part.with_suffix('')
                second_draft, = until('new transcript for Start both', lambda: list(transcripts.glob('*.partial.txt')))
                second_id = until('second active library recording', active_id)
                assert second_id != first_id
                with second_part.open('rb') as track:
                    until('both-mode PCM', lambda: track.seek(0, 2) > 44)
                # Schedule a real scan while both outputs are live. Its synthetic
                # transcript must appear only after the capture's own publications.
                marker = 'Deferred until native capture has finished.'
                orphan_index(recordings, 'capture-busy', EPOCH_MS, ('Program', 100, 500, marker))
                settings = EmbeddedSettings(api, desk, proc.pid, app).open()
                settings.press(1)
                until('Settings applied during capture', lambda: settings.read(332) == 'Preferences saved.')
                api.navigate(app, 'Transcribe')
                running('Stop both')
                def imported():
                    return db.execute('SELECT 1 FROM turns WHERE text=?', (marker,)).fetchone()
                assert not imported(), 'Catch-up ran during capture'
                api.button(app, LIVE_STOP)
                until('Stop both finalized the recording', lambda: archived(second_id, second) and not active_id())
                until('Stop both finalized the transcript', lambda: not second_draft.exists() and len(list(transcripts.glob('*.txt'))) == 2)
                second_final, = set(transcripts.glob('*.txt')) - {final}
                second_index, events = index_for(second_final)
                assert events[-1]['type'] == 'end' and set(transcripts.iterdir()) == first_files | {second_final, second_index}
                assert not shown(LIVE_STOP) and shown(LIVE) and not enabled(LIVE) and not checked(LIVE_CONSENT)
                until('catch-up resumed after Stop both', imported)
                for path, native_window in [(first, first_id), (second, second_id)]:
                    owners = db.execute('SELECT DISTINCT window_id FROM segments WHERE path=? COLLATE NOCASE',
                                        (str(path),)).fetchall()
                    assert owners == [(native_window,)], (path, native_window, owners)
                assert set(recordings.glob('*.wav*')) == {first, second}
                for path in (first, second):
                    with wave.open(str(path), 'rb') as pcm:
                        assert pcm.getnframes() > 0 and pcm.getnchannels() == 1, path
            api.one_frame(desk, proc.pid, app)
            api.post(app, WM_CLOSE)
            until('capture window exited', lambda: api.kernel.WaitForSingleObject(proc.process, 0) == 0)
        print('Capture modes passed: no Keep, revoked approval, audio-only library entry, uninterrupted audio while adding/stopping text, Start both / Stop both.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=Path)
    parser.add_argument('scratch', type=Path)
    args = parser.parse_args()
    check(args.exe.resolve(strict=True), args.scratch)
