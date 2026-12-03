"""Exercise the on-device live worker with two generated phrases and no playback."""
import argparse
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import wave

from test_archive_ui import ArchiveDesktop
from test_live_ui_latency import (BM_CLICK, BM_GETCHECK, LIVE, LIVE_AUDIO, LIVE_CONSENT, LIVE_OUTPUT,
                                  LIVE_SCOPE, LIVE_STATUS, LIVE_STOP, LIVE_TEXT, SAVED_FILE_MODE,
                                  TRANSCRIPT_OPTIONS, WM_CLOSE, WM_COMMAND, approve_live,
                                  private_package, select_sources, until)
from test_live_worker import Harness, PACKET_FRAMES, RATE, encode_audio, encode_control, index_for, start
from test_local_mp4 import create_profile, pick_model


def feed(child, path, first):
    with wave.open(str(path), 'rb') as audio:
        assert (audio.getnchannels(), audio.getsampwidth(), audio.getframerate()) == (1, 2, RATE)
        assert 0 < audio.getnframes() <= 4 * RATE
        pcm = audio.readframes(audio.getnframes()).ljust(4 * RATE * 2, b'\0')
    for offset in range(0, len(pcm), 2 * PACKET_FRAMES):
        child.send(encode_audio(0, first + offset // 2, pcm[offset:offset + 2 * PACKET_FRAMES]))
    return first + len(pcm) // 2


def check(args):
    worker = args.worker.resolve(strict=True)
    with TemporaryDirectory(dir=args.scratch) as temp:
        root = Path(temp).resolve()
        output, env = create_profile(root / 'profile')
        harness = Harness(worker, root)
        harness.env = env
        source = 'Generated program'
        options = ['live', '--local', '--output-dir', output, '--source', source]
        denied = harness.run(*options, expected=1)
        assert 'confirmed sources' in json.loads(denied)['message'] and not any(output.iterdir())
        with harness.child(*options, '--confirmed') as child:
            child.state('ready')
            assert not any(output.iterdir())
            draft = start(child, 'local-speech-test', [source])
            assert draft.is_file() and draft.parent.samefile(output)
            first_end = feed(child, args.first, 0)
            child.state('active', lambda row: args.first_word.casefold() in row.get('preview', '').casefold())
            first = draft.read_text(encoding='utf-8')
            assert args.first_word.casefold() in first.casefold() and args.second_word.casefold() not in first.casefold()
            end = feed(child, args.second, first_end)
            child.state('active', lambda row: args.second_word.casefold() in row.get('preview', '').casefold())
            second = draft.read_text(encoding='utf-8')
            assert second.startswith(first) and args.second_word.casefold() in second[len(first):].casefold()
            assert child.proc.poll() is None and list(output.iterdir()) == [draft]
            child.send(encode_control('End', end=end))
            saved = Path(child.state('complete')['path'])
            child.done()
        assert saved.is_file() and saved.parent.samefile(output) and not draft.exists()
        assert saved.read_text(encoding='utf-8').startswith(second)
        _, events = index_for(saved)
        assert {row['source'] for row in events if row['type'] == 'speech'} == {source}
        assert not any(row['type'] in ('recording', 'gap') for row in events)
        assert not any(p.suffix.lower() in {'.wav', '.mp3', '.flac', '.ogg', '.opus', '.part'} for p in root.rglob('*'))
        print(json.dumps({'source': source, 'before_stop_bytes': [len(t.encode()) for t in (first, second)],
                          'recognized_before_stop': [args.first_word, args.second_word],
                          'final': saved.name, 'audio_files_created': 0}))


def install_on_live(api, desk, pid, app, root, setup_zip):
    control = lambda i: api.control(app, i)
    model, start, use_zip = (control(i) for i in (203, LIVE, 201))
    until('missing model on Live', lambda: api.read_text(model).startswith('Not installed.'))
    assert not api.user.IsWindowEnabled(start) and api.shown(use_zip)
    bad = root / 'not-a-model.zip'
    bad.write_bytes(b'not a model pack')
    pick_model(api, desk, pid, app, 201, 'Import the English model ZIP', bad)
    until('failed import reported on Live', lambda: api.read_text(model).startswith('Setup did not finish.'))
    error = api.read_text(model)
    assert api.shown(use_zip) and api.user.IsWindowEnabled(use_zip) and not api.user.IsWindowEnabled(start)
    pick_model(api, desk, pid, app, 201, 'Import the English model ZIP', setup_zip)
    until('model installed on Live', lambda: api.read_text(model).startswith('Ready.'), seconds=120)
    assert not api.user.IsWindowEnabled(start), 'Installing a model granted capture.'
    assert api.read_text(use_zip) in error, 'The setup error must name a visible retry action.'


def check_window_interval(api, desk, proc, app, program, silent, output, reader, decline_first):
    control = lambda i: api.control(app, i)
    caption = lambda i: api.read_text(control(i))
    scope = select_sources(api, app, [silent.pid], program)
    question = caption(LIVE_SCOPE)
    assert api.shown(control(LIVE_SCOPE)) and scope in question and str(output) in question, question
    assert 'No audio is uploaded for transcription.' in question, question
    assert 'The audio is not saved.' in question and not any(output.glob('*')), question
    assert api.shown(control(LIVE_AUDIO)) and not api.send(control(LIVE_AUDIO), BM_GETCHECK)
    if decline_first:
        # A disabled Start and even a stale queued Start command must do nothing.
        assert not api.user.IsWindowEnabled(control(LIVE)) and not api.send(control(LIVE_CONSENT), BM_GETCHECK)
        api.send(control(LIVE), BM_CLICK)
        api.send(app, WM_COMMAND, LIVE, control(LIVE))
        assert not any(output.glob('*')) and caption(LIVE) == 'Start transcription'
        assert not api.shown(control(LIVE_STOP))
        api.one_frame(desk, proc.pid, app)
    approve_live(api, app)
    api.button(app, LIVE)
    draft, = until(f'text interval active in {output}', lambda: (
        caption(LIVE_STOP) == 'Stop transcription' and list(output.glob('*.partial.txt'))))
    until('draft shown in status', lambda: draft.name in caption(LIVE_STATUS))
    api.button(app, SAVED_FILE_MODE)  # Inspect Saved file without stopping the live interval.
    assert api.shown(control(192)) and draft.is_file()
    api.navigate(app, 'Recordings')
    api.navigate(app, 'Transcribe')
    assert api.shown(control(LIVE_STOP)) and caption(LIVE_STOP) == 'Stop transcription' and draft.is_file()
    assert api.focus(app) == control(LIVE_STOP), 'Returning to live transcription must focus its visible Stop action'
    assert not api.shown(control(LIVE)) and api.user.IsWindowEnabled(control(155))
    assert api.shown(control(LIVE_AUDIO)) and not api.send(control(LIVE_AUDIO), BM_GETCHECK)
    if reader is not None:
        reader.before_stop(api, app, draft)
    api.button(app, LIVE_STOP)
    saved, = until(f'final text published in {output}', lambda: (
        not draft.exists() and list(output.glob('Transcript-*.txt'))))
    until('final path shown in status', lambda: str(saved) in caption(LIVE_STATUS))
    for ident, label in ((155, 'Open transcript'), (156, 'Open folder')):
        # Verify the actions without opening an external editor or Explorer.
        assert api.shown(control(ident)) and api.user.IsWindowEnabled(control(ident)) and caption(ident) == label
    index, events = index_for(saved)
    assert set(output.iterdir()) == {saved, index}
    assert events[0]['type'] == 'begin' and events[0]['sources'] == [program.name]
    assert events[-1]['type'] == 'end' and not any(e['type'] == 'recording' for e in events)
    text = saved.read_text(encoding='utf-8')
    assert text.startswith('Audio Capture | session ') and '\n[Status] ' in text
    if reader is None:
        assert events[-1]['speech_entries'] == 0, 'The selected process never produced audio'
        status = 'Incomplete coverage' if events[-1]['incomplete'] else 'No speech recognized'
        assert text.rstrip().endswith(f'[Status] {status}')
    else:
        reader.after_stop(caption(148), saved, events)
    assert api.shown(control(LIVE)) and caption(LIVE) == 'Start transcription'
    assert not api.shown(control(LIVE_STOP)) and not api.send(control(LIVE_AUDIO), BM_GETCHECK)
    assert not api.send(control(LIVE_CONSENT), BM_GETCHECK) and not api.user.IsWindowEnabled(control(LIVE))
    return saved, index


def window_check(args, setup_zip=None, reader=None):
    """Use the native app on a private desktop with only a test-owned silent process."""
    api = ArchiveDesktop()
    exe = args.worker.resolve(strict=True).with_name('audio-capture.exe')
    with TemporaryDirectory(dir=args.scratch) as temp, api.desktop() as (desktop, desk):
        scratch = Path(temp).resolve()
        if reader is None:  # A reader already stages a private GUI and protocol companion.
            exe = private_package(scratch / 'private package', exe, whisper=setup_zip is None)
        root = scratch / 'profile'
        _, env = create_profile(root)
        (root / 'Desktop').mkdir()
        (root / 'Documents').mkdir()
        if reader is not None:
            exe = reader.prepare(exe, scratch, env)
        default = Path(env['LOCALAPPDATA']) / 'AudioCaptureRust' / 'Transcripts'
        custom = root / 'Custom transcripts & café'
        custom.mkdir()
        program = Path(sys.executable)
        outputs = {}
        with api.process(program, desktop, env, root, ('-I', '-B', '-c', 'import threading; threading.Event().wait()')) as silent:
            for location, output in (('default', default), ('custom', custom)):
                with api.process(exe, desktop, env, root) as proc:
                    app = until('main window', lambda: api.window(desk, proc.pid, 'Audio Capture'))
                    control = lambda i: api.control(app, i)
                    caption = lambda i: api.read_text(control(i))
                    api.navigate(app, 'Transcribe')
                    assert api.shown(control(171)) and api.shown(control(148))
                    assert caption(171) == 'Choose apps…' and not api.shown(control(192))
                    if location == 'default' and setup_zip is not None:
                        install_on_live(api, desk, proc.pid, app, root, setup_zip.resolve(strict=True))
                    until('local model ready', lambda: caption(203).startswith('Ready.'))
                    assert not api.user.IsWindowEnabled(control(LIVE))
                    assert api.shown(control(LIVE)) and not api.shown(control(LIVE_STOP))
                    assert api.send(control(LIVE_TEXT), BM_GETCHECK) == 1
                    assert not api.send(control(LIVE_AUDIO), BM_GETCHECK)
                    assert not api.shown(control(LIVE_OUTPUT)) and not api.shown(control(149))
                    api.one_frame(desk, proc.pid, app)
                    if location == 'custom':
                        # A remembered folder can be a cue rather than an explicit edit value.
                        api.button(app, TRANSCRIPT_OPTIONS)
                        assert api.shown(control(LIVE_OUTPUT)) and not api.send(control(245), BM_GETCHECK)
                        value = caption(LIVE_OUTPUT)
                        assert not value or Path(value) == custom, ('Unexpected folder on restart', value)
                        api.button(app, TRANSCRIPT_OPTIONS)
                    files = check_window_interval(api, desk, proc, app, program, silent, output, reader,
                                                  decline_first=location == 'default')
                    outputs[location] = files
                    if location == 'default':
                        original = tuple(p.read_bytes() for p in files)
                        api.button(app, TRANSCRIPT_OPTIONS)
                        assert api.shown(control(LIVE_OUTPUT)) and api.user.IsWindowEnabled(control(LIVE_OUTPUT))
                        api.set_text(control(LIVE_OUTPUT), custom)
                        assert Path(caption(LIVE_OUTPUT)) == custom
                    api.button(app, SAVED_FILE_MODE)
                    assert api.shown(control(192)) and not api.shown(control(LIVE))
                    api.one_frame(desk, proc.pid, app)
                    api.post(app, WM_CLOSE)
                    until('app closed', lambda: api.kernel.WaitForSingleObject(proc.process, 0) == 0)
        assert set(default.iterdir()) == set(outputs['default'])
        assert tuple(p.read_bytes() for p in outputs['default']) == original
        audio_extensions = ('.wav', '.mp3', '.flac', '.ogg', '.opus', '.m4a')
        assert not any(p.name.lower().removesuffix('.part').endswith(audio_extensions)
                       for p in root.rglob('*'))
        print(json.dumps({'window': 'private', 'source': 'test-owned silent process', 'cancel_created_files': False,
                          'model': 'imported on Live' if setup_zip is not None else 'bundled',
                          'draft_before_stop': True, 'final_after_stop': True, 'recording_started': False,
                          'output_paths': {key: {'text': str(text), 'index': str(index)}
                                           for key, (text, index) in outputs.items()}}))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('worker', 'first', 'second', 'scratch'):
        parser.add_argument(name, type=Path, help={
            'worker': 'Packaged transcribe.exe with a bundled English base.en model',
            'first': 'First generated English WAV (48 kHz mono PCM16, at most 4 seconds)',
            'second': 'Second generated English WAV (same format as first)',
            'scratch': 'Existing scratch directory for isolated profiles',
        }[name])
    parser.add_argument('--first-word', required=True)
    parser.add_argument('--second-word', required=True)
    parser.add_argument('--window', action='store_true',
                        help='Also check native Stop in the default and restarted custom transcript libraries')
    parser.add_argument('--setup-zip', type=Path, help='Also exercise failed and successful model import on the Live page')
    args = parser.parse_args()
    check(args)
    if args.window:
        window_check(args)
    if args.setup_zip:
        window_check(args, args.setup_zip)
