"""Revise real local Whisper text using two generated WAVs. No playback, network, or mock recognizer."""
import argparse
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
import wave

from test_live_worker import Harness, PACKET_FRAMES, RATE, encode_audio, encode_control, index_for, start
from test_local_mp4 import create_profile

HALF_FRAMES = 2 * RATE
SOURCE = 'Generated program'


def fixture_pcm(path):
    with wave.open(str(path), 'rb') as wav:
        assert (wav.getnchannels(), wav.getsampwidth(), wav.getframerate()) == (1, 2, RATE), path
        frames = wav.getnframes()
        assert 0 < frames < HALF_FRAMES, (path, frames)
        pcm = wav.readframes(frames)
        assert len(pcm) == frames * 2, path
        return pcm


def pad_half(pcm):
    return pcm.ljust(HALF_FRAMES * 2, b'\0')


def send_pcm(send, source, first, pcm):
    pcm = memoryview(pcm)
    for offset in range(0, len(pcm), 2 * PACKET_FRAMES):
        send(encode_audio(source, first + offset // 2, pcm[offset:offset + 2 * PACKET_FRAMES]))
    return first + len(pcm) // 2


def words(text):
    return re.findall(r'\w+', text.casefold())


def read_through(child, rows, predicate):
    def match(line):
        row = json.loads(line)
        rows.append(row)
        return predicate(row)
    child.text(match, timeout=40)
    return rows[-1]


def hypothesis_key(hypothesis):
    return hypothesis['source'], hypothesis['first']


def first_hypothesis(rows, first_word, second_word):
    hypothesis = next((row['hypothesis'] for row in rows if (row.get('hypothesis') or {}).get('text')), None)
    assert hypothesis is not None, rows
    assert not any(row.get('preview') or row.get('resolved_hypothesis') for row in rows), rows
    recognized = words(hypothesis['text'])
    assert first_word.casefold() in recognized and second_word.casefold() not in recognized, hypothesis
    return hypothesis


def assert_pending(localappdata, interval, draft, first_word, second_word):
    assert set(draft.parent.iterdir()) == {draft}, 'Published a final file or index during the first pass'
    owner = Path(localappdata) / 'AudioCaptureRust' / 'live-v1' / f'interval-{interval}'
    journal = (owner / 'segments.jsonl').read_text(encoding='utf-8')
    entries = [json.loads(line) for line in journal.splitlines()]
    assert entries and entries[0]['type'] == 'begin' and all(row['type'] not in ('hypothesis', 'speech') for row in entries), journal
    partial = draft.read_text(encoding='utf-8')
    assert partial == (owner / 'transcript.partial.txt').read_text(encoding='utf-8')
    assert partial == f"Audio Capture | session {entries[0]['session']} | transcript {interval}\n", partial
    expected = {first_word.casefold(), second_word.casefold()}
    assert not expected.intersection(words(partial)) and not expected.intersection(words(journal)), (partial, journal)
    return partial


def confirmed_status(rows, hypothesis):
    key = hypothesis_key(hypothesis)
    resolutions = [(i, row) for i, row in enumerate(rows) if row.get('resolved_hypothesis') is not None]
    assert len(resolutions) == 1, rows
    i, confirmed = resolutions[0]
    assert hypothesis_key(confirmed['resolved_hypothesis']) == key, (hypothesis, confirmed)
    assert confirmed.get('preview') and [row for row in rows if row.get('preview')] == [confirmed], rows
    assert any(row.get('hypothesis') == hypothesis for row in rows[:i]), rows
    for j, row in enumerate(rows):
        if (update := row.get('hypothesis')) is not None:
            assert hypothesis_key(update) == key and (j < i or not update['text']), rows
    return confirmed


def assert_publication(final, events, initial_text, preview, first, end, source, first_word, second_word, *, later):
    assert [row['type'] for row in events] == ['begin', 'request', 'speech', 'end'], events
    begin, request, row, last = events
    assert begin['start_frame'] == first and begin['sources'] == [source], begin
    for event in (request, row):
        assert (event['source'], event['start_frame'], event['end_frame']) == (source, first, end), event
    assert not any('hypothesis' in event or 'resolved_hypothesis' in event for event in events), events
    recorded = words(row['text'])
    assert recorded.count(first_word.casefold()) == 1 and recorded.count(second_word.casefold()) == int(later), row
    _, label, body = preview.partition(f'{source}: ')
    assert label and len(preview.splitlines()) == 1 and words(body) == recorded, (preview, row)
    assert (last['type'], last['speech_entries'], last['gaps'], last['incomplete'], last['cutoff_frame']) == (
        'end', 1, 0, False, end)
    text = final.read_text(encoding='utf-8')
    assert text.startswith(initial_text) and text[len(initial_text):].splitlines() == [preview, '[Status] Complete'], text


def check(args):
    worker = args.worker.resolve(strict=True)
    prefix, later = pad_half(fixture_pcm(args.first)), fixture_pcm(args.second)
    for fill_window in (True, False):
        tail = pad_half(later) if fill_window else later
        with TemporaryDirectory(dir=args.scratch) as temp:
            root = Path(temp).resolve()
            output, env = create_profile(root / 'profile')
            harness = Harness(worker, root)
            harness.env = env
            interval, first = 'generated-revision', 11 * RATE
            with harness.child('live', '--local', '--confirmed', '--output-dir', output, '--source', SOURCE) as child:
                child.state('ready')
                draft = start(child, interval, [SOURCE], first=first)
                initial_text = draft.read_text(encoding='utf-8')
                split = send_pcm(child.send, 0, first, prefix)
                rows = []
                provisional = read_through(child, rows, lambda row: (row.get('hypothesis') or {}).get('text'))
                assert provisional['state'] == 'active', provisional
                hypothesis = first_hypothesis(rows, args.first_word, args.second_word)
                assert hypothesis_key(hypothesis) == (0, first), hypothesis
                assert assert_pending(env['LOCALAPPDATA'], interval, draft, args.first_word, args.second_word) == initial_text
                # The second WAV is never sent until after both the status and draft have been inspected.
                end = send_pcm(child.send, 0, split, tail)
                if fill_window:
                    read_through(child, rows, lambda row: row.get('resolved_hypothesis') is not None)
                    preview = confirmed_status(rows, hypothesis)['preview']
                    assert draft.read_text(encoding='utf-8') == initial_text + preview
                # In the second run, Stop must recognize the newly arrived words without a 4-second window.
                child.send(encode_control('End', end=end))
                completed = read_through(child, rows, lambda row: row.get('state') == 'complete')
                child.done()
                assert child.lines.get(timeout=5) is None, 'Worker emitted another status after Complete'
            confirmed = confirmed_status(rows, hypothesis)
            assert confirmed['state'] == ('active' if fill_window else 'saving'), confirmed
            final = Path(completed['path'])
            index, events = index_for(final)
            assert not draft.exists() and set(output.iterdir()) == {final, index}
            assert_publication(final, events, initial_text, confirmed['preview'], first, end, SOURCE,
                               args.first_word, args.second_word, later=True)
            assert not list(root.rglob('*.wav')), 'A text-only interval wrote audio files'
            print(json.dumps({'cutoff': 'full-window' if fill_window else 'partial-stop', 'frames': end - first,
                              'hypothesis': hypothesis, 'confirmed': confirmed['preview'], 'speech_entries': 1}))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('worker', type=Path, help='Packaged transcribe.exe with its bundled English base.en model')
    parser.add_argument('first', type=Path, help='First generated 48 kHz mono PCM16 WAV, under 2 seconds')
    parser.add_argument('second', type=Path, help='Second generated WAV with distinct speech, same format and duration limit')
    parser.add_argument('scratch', type=Path, help='Existing scratch directory for unrelated temporary profiles')
    parser.add_argument('--first-word', default='train')
    parser.add_argument('--second-word', default='boat')
    check(parser.parse_args())
