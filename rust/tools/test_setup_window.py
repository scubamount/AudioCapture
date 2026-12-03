"""Exercise embedded Settings and local file transcription on a disposable private desktop."""
import argparse
from ctypes import wintypes

from pathlib import Path
import json
import os
import shutil
import tempfile

from test_archive_ui import ArchiveDesktop
from test_live_ui_latency import BM_CLICK, BM_GETCHECK, WM_CLOSE, private_package, set_checkbox, until
from test_local_mp4 import pick_model, result_files, signature
from test_model_setup import PACK_SHA
from test_people_library import ALK_FILES, WHISPER_ZIP

TRANSCRIBE, RECORDINGS, SEARCH, PEOPLE, TOPICS = range(260, 265)
SETTINGS, RECORDINGS_SHORTCUT, LIVE_AUDIO, SAVED_FILE = 244, 9062, 226, 231
FORM, RECORDING_FOLDER, INSTALL, IMPORT_MODELS, RECHECK = 299, 306, 326, 327, 328
MODEL_LABEL, MODEL, DOWNLOAD, IMPORT_ZIP = 202, 203, 217, 201
INPUT, CHOOSE, OUTPUT, PREVIEW, START, STATUS, REVIEW = 191, 192, 194, 196, 197, 199, 200
OUTPUT_BROWSE, OUTPUT_SUMMARY, OUTPUT_EDIT = 195, 228, 229
WM_COMMAND, EN_KILLFOCUS, WS_TABSTOP = 0x0111, 0x0200, 0x00010000
SETUP_CLASS, FORM_CLASS = 'AudioCaptureLibrarySetup', 'AudioCaptureLibraryForm'


class EmbeddedSettings:
    """Controls in the selected Settings child of a private ArchiveDesktop fixture."""

    def __init__(self, api, desk, pid, app):
        self.api, self.desk, self.pid, self.app = api, desk, pid, app

    def open(self):
        api = self.api
        api.button(self.app, SETTINGS)

        def selected():
            api.one_frame(self.desk, self.pid, self.app)  # Also rejects hidden top-level settings windows.
            pane = api.user.FindWindowExW(self.app, None, SETUP_CLASS, None)
            return pane if pane and api.shown(pane) else None

        self.pane = until('Settings inside the original window', selected)
        self.form = api.control(self.pane, FORM)
        assert api.user.FindWindowExW(self.pane, None, FORM_CLASS, None) == self.form and api.shown(self.form)
        assert api.user.GetAncestor(self.form, 2) == self.app
        return self

    def _parent(self, ident):
        return self.pane if ident in (1, 2, FORM, 332) else self.form

    def control(self, ident):
        return self.api.control(self._parent(ident), ident)

    def read(self, ident):
        return self.api.read_text(self.control(ident))

    def can_press(self, ident):
        button = self.control(ident)
        return self.api.shown(self.pane) and self.api.shown(button) and bool(self.api.user.IsWindowEnabled(button))

    def press(self, ident):
        """Press a non-modal action. For a picker, use pick_model(api, desk, pid, s.form,
        ident, title, path): it posts the command before driving the modal dialog. A
        synchronous command here would block inside that dialog.
        """
        assert self.can_press(ident), f'Settings action {ident} is not available'
        if ident in (311, 312, 313):
            # The button must change its native check state before notifying the form.
            self.api.send(self.control(ident), BM_CLICK)
        else:
            self.api.button(self._parent(ident), ident)

    def wait_models(self, predicate=None, *, seconds=180):
        """Wait for an idle worker and, optionally, an expected tuple of four model rows."""
        def completed():
            if self.can_press(RECHECK):
                rows = tuple(self.read(i) for i in range(320, 324))
                if all(value and 'checking…' not in value.casefold() for value in rows):
                    if predicate is None or predicate(rows):
                        return rows

        try:
            return until('model setup worker and visible result', completed, seconds=seconds)
        except TimeoutError as error:
            raise AssertionError(f'Model status: {self.read(325)}; rows: {[self.read(i) for i in range(320, 324)]}') from error


def check(args):
    exe = args.recorder.resolve(strict=True)
    pack = args.pack.resolve(strict=True)
    assets = args.assets.resolve(strict=True)
    assert signature(pack) == PACK_SHA
    api = ArchiveDesktop()
    api.bind(api.user, 'GetNextDlgTabItem', wintypes.HWND, wintypes.HWND, wintypes.HWND, wintypes.BOOL)
    with tempfile.TemporaryDirectory(dir=args.scratch) as tmp, api.desktop() as (desktop, desk):
        root = Path(tmp)
        (root / 'Desktop').mkdir()  # The Windows file picker opens this known folder.
        local = root / 'Local'
        local.mkdir()
        output = root / 'generated media'
        output.mkdir()
        source = args.video.resolve(strict=True)
        video = output / ('First recording' + source.suffix)
        shutil.copyfile(source, video)
        env = {k: v for k, v in os.environ.items() if k.upper() in
               {'SYSTEMROOT', 'WINDIR', 'SYSTEMDRIVE', 'NUMBER_OF_PROCESSORS', 'PROCESSOR_ARCHITECTURE', 'COMSPEC'}}
        env.update(USERPROFILE=str(root), LOCALAPPDATA=str(local), APPDATA=str(local), TEMP=str(root), TMP=str(root),
                   AUDIO_CAPTURE_STATE_DIR=str(root / 'state'), PATH='')
        if not args.bundled:
            # Also cover the explicit archive startup route, without reading any real preferences.
            env['AUDIO_CAPTURE_ARCHIVE'] = str(root / 'archive.db')
        candidate = private_package(root / 'private package', exe, whisper=args.bundled)
        with api.process(candidate, desktop, env, root) as proc:
            app = until('recorder', lambda: api.window(desk, proc.pid, 'Audio Capture'))
            shown = lambda ident: api.shown(api.control(app, ident))
            enabled = lambda ident: bool(api.user.IsWindowEnabled(api.control(app, ident)))
            grants = lambda: set((root / 'state' / 'grants').glob('grant_*'))

            settings = EmbeddedSettings(api, desk, proc.pid, app)

            if args.bundled:
                until('first-run live page invites Settings and focuses its navigation button', lambda:
                      shown(171) and 'Settings' in api.read_text(api.control(app, 230)) and
                      api.focus(app) == api.control(app, SETTINGS))
            assert api.user.GetWindowLongPtrW(api.control(app, SETTINGS), -16) & WS_TABSTOP
            settings.open()
            assert not shown(CHOOSE) and not shown(171)
            pending = {name: (assets / name).stat().st_size for name in ALK_FILES}
            if not args.bundled:
                pending[WHISPER_ZIP] = pack.stat().st_size
            rows = settings.wait_models(lambda rows: all('not installed' in row.casefold() for row in rows[1:]))
            assert 'installed' in rows[0].casefold() and ('not installed' in rows[0].casefold()) == (not args.bundled)
            assert all(api.shown(settings.control(i)) for i in range(320, 324))
            details = settings.read(324)
            assert all(f'{name} ({size} bytes)' in details for name, size in pending.items()), details
            assert f'{sum(pending.values())} bytes total' in details, details
            assert settings.can_press(INSTALL)
            prefs = local / 'AudioCaptureRust' / 'settings.json'
            def saved_folder():
                return Path(json.loads(prefs.read_bytes())['settings']['folder']) if prefs.exists() else None
            original = saved_folder()
            approved = root / 'Approved recordings'
            discarded = root / 'Discarded recordings'
            approved.mkdir()
            discarded.mkdir()
            api.set_text(settings.control(RECORDING_FOLDER), approved)
            for page in (RECORDINGS, SEARCH, PEOPLE, TOPICS):
                api.button(app, page)
                archive = until('selected library page', lambda: api.archive_page(app))
                assert api.shown(archive) and not api.shown(settings.pane)
                api.one_frame(desk, proc.pid, app)
            settings.open()
            assert settings.read(RECORDING_FOLDER) == str(approved), 'Navigation discarded the edit.'
            assert saved_folder() == original, 'Navigation applied an unapproved preference.'
            settings.press(1)
            until('Apply persists the edited recording folder', lambda: saved_folder() == approved)
            api.set_text(settings.control(RECORDING_FOLDER), discarded)
            checked = lambda ident: bool(api.send(settings.control(ident), BM_GETCHECK))
            assert checked(312) and not checked(311) and not checked(313)
            settings.press(311)
            settings.press(313)
            assert checked(311) and checked(313) and not checked(312)
            settings.press(2)
            until('Discard returns to Transcribe', lambda: not api.shown(settings.pane) and (shown(171) or shown(CHOOSE)))
            settings.open()
            assert settings.read(RECORDING_FOLDER) == str(approved) and saved_folder() == approved
            assert checked(312) and not checked(311) and not checked(313), 'Discard saved a People or server preference.'
            assert not list(approved.iterdir()) and not list(discarded.iterdir()) and not grants()
            api.button(app, RECORDINGS)
            assert api.user.GetAncestor(archive, 2) == app and api.shown(archive) and not api.shown(settings.pane)
            shortcut = api.control(archive, RECORDINGS_SHORTCUT)
            assert api.shown(shortcut) and api.read_text(shortcut) == 'Go to Transcribe'
            api.button(archive, RECORDINGS_SHORTCUT)
            until('Recordings opens Live audio', lambda: shown(171) and not api.shown(archive))
            assert not shown(CHOOSE) and api.read_text(api.control(app, SAVED_FILE)) == 'Saved file'
            # Audio-only is a choice on Live, not another recorder or a capture grant.
            text, audio = (api.control(app, i) for i in (246, 247))
            original_text, original_audio = (bool(api.send(h, BM_GETCHECK)) for h in (text, audio))
            set_checkbox(api, audio, True)
            set_checkbox(api, text, False)
            assert not api.send(api.control(app, 240), BM_GETCHECK) and not enabled(145)
            assert not (root / 'state').exists(), 'Browsing or choosing audio-only created an approval or job.'
            set_checkbox(api, text, original_text)
            set_checkbox(api, audio, original_audio)
            api.button(app, SAVED_FILE)
            model = api.control(app, MODEL)
            status = api.control(app, STATUS)
            until('initial model check', lambda: api.read_text(model).startswith('Ready.' if args.bundled else 'Not installed.'))
            assert not api.shown(archive) and not shown(171) and api.user.GetAncestor(model, 2) == app
            api.one_frame(desk, proc.pid, app)
            assert shown(CHOOSE) and enabled(CHOOSE) and not shown(208), 'Choose a local file first, not a server.'
            style = api.user.GetWindowLongPtrW(api.control(app, CHOOSE), -16)
            assert style & 0xF == 0xB, 'Choose file must use the custom native button (BS_OWNERDRAW).'
            assert not shown(DOWNLOAD) and not shown(START) and not shown(REVIEW)
            assert not (root / 'state').exists(), 'Model discovery created an approval or job.'
            api.button(app, 219)
            assert shown(208) and shown(209), 'Server controls must remain available under More options.'
            api.button(app, 219)
            pick_model(api, desk, proc.pid, app, CHOOSE, 'Choose a file to transcribe on this computer', video)
            until('selected file and default save folder appear', lambda:
                  api.read_text(api.control(app, INPUT)) == str(video) and
                  api.read_text(api.control(app, OUTPUT)) == str(output))
            if args.capture:
                args.capture('model-setup', app)
            api.button(app, RECORDINGS)
            api.button(archive, RECORDINGS_SHORTCUT)
            until('re-entry restores Saved file', lambda: shown(CHOOSE) and api.read_text(api.control(app, INPUT)) == str(video))
            if not args.bundled:
                # The restored file fields and the model worker's readiness update are
                # independent messages. Wait for the actual offered actions, not just the file.
                def import_offered():
                    assert not (shown(START) and enabled(START)), 'An unverified model enabled approval.'
                    return (shown(DOWNLOAD) and enabled(DOWNLOAD) and shown(IMPORT_ZIP) and
                            enabled(IMPORT_ZIP) and not shown(START))
                try:
                    until('missing-model download and offline import available after re-entry',
                          import_offered, seconds=45, poll=0.1)
                except TimeoutError as error:
                    focus = api.focus(app)
                    focus_id = api.user.GetDlgCtrlID(wintypes.HWND(focus)) if focus else None
                    states = {ident: (shown(ident), enabled(ident), api.read_text(api.control(app, ident)))
                              for ident in (CHOOSE, INPUT, OUTPUT, MODEL, DOWNLOAD, IMPORT_ZIP, START, STATUS)}
                    raise AssertionError(f'Offline import unavailable: focus={focus_id}; (shown, enabled, caption)={states}') from error
                assert not list((root / 'state' / 'jobs').glob('*'))
                pick_model(api, desk, proc.pid, app, IMPORT_ZIP, 'Import the English model ZIP', pack)
            until('verified file ready for approval', lambda: shown(START) and enabled(START), seconds=180)
            assert not shown(DOWNLOAD) and api.read_text(model).startswith('Ready.')
            assert not list((root / 'state' / 'jobs').iterdir()), 'Preview must not start recognition.'
            if args.capture:
                args.capture('model-ready', app)
            assert 'Ready to transcribe locally' in api.read_text(status)
            # The explicit folder import and the install action use different paths. Exercise
            # both, but never click an action offering even one download in this offline test.
            settings.open()
            settings.wait_models(lambda rows: all('not installed' in row.casefold() for row in rows[1:]))
            assert settings.can_press(INSTALL)
            if args.bundled:
                sibling = root / 'previous package' / 'models' / 'alkove-1' / 'v1'
                sibling.mkdir(parents=True)
                for name in ALK_FILES:
                    shutil.copyfile(assets / name, sibling / name)
                settings.press(RECHECK)
                settings.wait_models(lambda rows: 'no download' in settings.read(325).casefold() and
                                     settings.read(INSTALL).casefold().startswith('install'))
                settings.press(INSTALL)
            else:
                assert settings.can_press(IMPORT_MODELS)
                pick_model(api, desk, proc.pid, settings.form, IMPORT_MODELS, 'Import local model folder', assets)
            settings.wait_models(lambda rows: all(row.endswith(' · Installed') for row in rows))
            assert not api.shown(settings.control(INSTALL)), 'All four models are installed; setup must be hidden.'
            assert not list((root / 'state' / 'jobs').iterdir()), 'Model installation started recognition.'
            api.one_frame(desk, proc.pid, app)
            api.button(app, TRANSCRIBE)
            until('return to the selected file', lambda: shown(CHOOSE) and api.read_text(api.control(app, INPUT)) == str(video))
            api.button(app, 219)  # Leave More options expanded while switching modes.
            assert shown(208)
            api.button(app, LIVE_AUDIO)
            until('verified live models need neither a row nor setup buttons', lambda:
                  shown(171) and not shown(CHOOSE) and api.read_text(model).startswith('Ready.') and
                  not any(shown(i) for i in (MODEL_LABEL, MODEL, DOWNLOAD, IMPORT_ZIP)))
            api.button(app, SAVED_FILE)
            if shown(208):
                api.button(app, 219)
            until('selected file still ready for approval', lambda: shown(CHOOSE) and
                  api.read_text(api.control(app, INPUT)) == str(video) and shown(START) and enabled(START))
            probe = root / 'Preview only'
            probe.mkdir()
            if not shown(OUTPUT):
                api.button(app, OUTPUT_EDIT)
            api.set_text(api.control(app, OUTPUT), probe)
            assert not (shown(START) and enabled(START)), 'Destination edit left old approval enabled.'
            until('typed destination re-prepares without Check file', lambda:
                  shown(START) and enabled(START) and str(probe) in api.read_text(status))
            assert not shown(PREVIEW) and not list(probe.iterdir()) and not list((root / 'state' / 'jobs').iterdir())
            until('old preview grant is revoked', lambda: len(grants()) == 1)
            edit = api.control(app, OUTPUT_EDIT)
            assert api.user.GetWindowLongPtrW(edit, -16) & WS_TABSTOP
            assert api.user.GetNextDlgTabItem(app, edit, False) == api.control(app, OUTPUT)
            assert shown(OUTPUT_SUMMARY) and str(probe) in api.read_text(api.control(app, OUTPUT_SUMMARY))
            missing = root / 'Not created yet'
            api.set_text(api.control(app, OUTPUT), missing)
            until('unusable destination offers retry', lambda: shown(PREVIEW) and enabled(PREVIEW))
            assert not shown(START) and shown(STATUS) and api.read_text(status)
            until('failed preview retains no grant', lambda: not grants())
            missing.mkdir()
            api.button(app, PREVIEW)
            until('retry revalidates the same destination', lambda:
                  shown(START) and enabled(START) and str(missing) in api.read_text(status))
            pick_model(api, desk, proc.pid, app, OUTPUT_BROWSE, 'Select an existing transcript folder', probe)
            until('browsed destination automatically re-prepares', lambda:
                  shown(START) and enabled(START) and str(probe) in api.read_text(status))
            api.set_text(api.control(app, OUTPUT), '')
            api.button(app, OUTPUT_EDIT)
            until('clearing the destination re-prepares beside the file', lambda:
                  shown(START) and enabled(START) and str(output) in api.read_text(status))
            assert api.read_text(api.control(app, OUTPUT_SUMMARY)) == 'Save beside the recording'
            assert shown(OUTPUT_EDIT) and not shown(OUTPUT) and not shown(OUTPUT_BROWSE)
            assert list(output.iterdir()) == [video]
            api.button(app, START)
            api.button(app, RECORDINGS)
            api.one_frame(desk, proc.pid, app)
            until('approved job saves text while browsing Archive', lambda: list(output.rglob('transcript.txt')), seconds=150)
            until('job status stays current while browsing Archive', lambda: api.read_text(status).startswith('Completed.'), seconds=8)
            api.button(app, TRANSCRIBE)
            assert api.shown(status) and api.read_text(status).startswith('Completed.')
            txt, = output.rglob('transcript.txt')
            data, = output.rglob('transcript.json')
            result = result_files(txt, data)
            assert result['input_sha256'] == signature(video) and result['segments'] > 0
            first = json.loads(data.read_bytes())['segments'][0]['text'].strip()
            assert first in api.read_text(api.control(app, REVIEW))
            api.button(app, RECORDINGS)
            api.button(app, TRANSCRIBE)
            assert shown(REVIEW) and first in api.read_text(api.control(app, REVIEW))
            api.one_frame(desk, proc.pid, app)
            if args.expect:
                normalized = ' '.join(txt.read_text(encoding='utf-8').lower().split())
                assert all(word in normalized for word in args.expect), 'Expected generated speech not found.'
            assert signature(video) == signature(source)
            destination = root / 'Chosen transcripts'
            destination.mkdir()
            api.button(app, OUTPUT_EDIT)
            assert shown(OUTPUT) and enabled(OUTPUT)
            api.set_text(api.control(app, OUTPUT), destination)
            assert api.read_text(api.control(app, OUTPUT)) == str(destination)
            second = root / 'Other recordings' / ('Second recording' + source.suffix)
            second.parent.mkdir()
            shutil.copyfile(source, second)
            pick_model(api, desk, proc.pid, app, CHOOSE, 'Choose a file to transcribe on this computer', second)
            until('second file ready without setup', lambda:
                  api.read_text(api.control(app, INPUT)) == str(second) and shown(START) and enabled(START))
            assert api.read_text(api.control(app, OUTPUT)) == str(destination), 'Selecting another file replaced the typed save folder.'
            assert not shown(DOWNLOAD) and not shown(REVIEW) and not shown(208)
            assert not list(destination.iterdir())
            api.button(app, START)
            until('second transcript', lambda: api.read_text(status).startswith('Completed.') and shown(REVIEW), seconds=150)
            second_txt, = destination.rglob('transcript.txt')
            second_data, = destination.rglob('transcript.json')
            assert result_files(second_txt, second_data)['input_sha256'] == signature(second)
            assert not list(second.parent.rglob('transcript.*'))
            assert len(list(output.rglob('transcript.txt'))) == 1 and first in api.read_text(api.control(app, REVIEW))
            approved_grants = grants()
            assert len(approved_grants) == 2
            api.set_text(api.control(app, OUTPUT), '')
            api.set_text(api.control(app, INPUT), video)
            assert api.read_text(api.control(app, OUTPUT)) == str(output), 'Clearing the folder must restore the default for the next input.'
            input_edit = api.control(app, INPUT)
            api.send(app, WM_COMMAND, INPUT | (EN_KILLFOCUS << 16), input_edit)
            until('typed file with default destination re-prepares', lambda:
                  shown(START) and enabled(START) and str(video) in api.read_text(status) and
                  str(output) in api.read_text(status))
            assert not shown(PREVIEW) and len(grants() - approved_grants) == 1
            api.set_text(input_edit, second)
            api.send(app, WM_COMMAND, INPUT | (EN_KILLFOCUS << 16), input_edit)
            assert api.read_text(status).startswith('Checking the selected file')
            api.set_text(input_edit, video)

            def latest_preview():
                if not (shown(START) and enabled(START)):
                    return False
                assert str(video) in api.read_text(status), 'An older typed file enabled approval.'
                return True

            until('latest typed file wins over the in-flight preview', latest_preview)
            until('only the latest unapproved grant survives', lambda: len(grants() - approved_grants) == 1)
            assert len(list((root / 'state' / 'jobs').glob('batch_*'))) == 2, 'Editing started a local job.'
            api.set_text(input_edit, second)
            api.send(app, WM_COMMAND, INPUT | (EN_KILLFOCUS << 16), input_edit)
            api.post(app, WM_CLOSE)
            until('test app closes', lambda: api.kernel.WaitForSingleObject(proc.process, 0) == 0)
            assert grants() == approved_grants, 'Closing leaked an unapproved grant.'
        print(json.dumps({'single_window': True, 'bundled': args.bundled, 'archive_and_recorder': True, 'record_only': True,
                          'embedded_settings': True, 'navigation_preserved_edits': True, 'apply_and_discard': True,
                          'all_models_installed': True, 'ready_live_model_row_hidden': True,
                          'zip_import': not args.bundled, 'repeat_file': True, 'typed_destination': True,
                          'automatic_preview_after_edit': True, 'preview_then_approval': True, 'segments': result['segments'],
                          'words': result['words'], 'matched_fixture_words': args.expect, 'playback': False}))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ('recorder', 'pack', 'video', 'scratch'):
        parser.add_argument(arg, type=Path)
    parser.add_argument('--assets', required=True, type=Path, help='Folder containing the three pinned Alkove .alk files')
    parser.add_argument('--expect', nargs='+', default=[])
    parser.add_argument('--bundled', action='store_true')
    parser.set_defaults(capture=None)
    check(parser.parse_args())
