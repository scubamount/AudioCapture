"""Check microphone pauses and quiet words with a packaged local worker and generated WAVs. No playback."""
import argparse
from array import array
import json
import math
from pathlib import Path
import random
import re
from tempfile import TemporaryDirectory
import wave

from test_live_revision import HALF_FRAMES, fixture_pcm, hypothesis_key, pad_half, read_through, send_pcm
from test_live_worker import Harness, PACKET_FRAMES, RATE, encode_audio, encode_control, index_for, start
from test_local_mp4 import create_profile

FRAMES = 4 * RATE
THANKS = 'thanks for watching'
THANKS_PHRASE = re.compile(r'\bthanks\W+for\W+watching\b', re.IGNORECASE)
THANK_YOU = 'thank you'
THANK_YOU_PHRASE = re.compile(r'\bthank\W+you\b', re.IGNORECASE)


def phrase(path, divisor, late=False):
    with wave.open(str(path), 'rb') as f:
        assert (f.getnchannels(), f.getsampwidth(), f.getframerate()) == (1, 2, RATE)
        assert 0 < f.getnframes() <= FRAMES
        samples = array('h')
        samples.frombytes(f.readframes(f.getnframes()))
    if divisor != 1:
        samples = array('h', (int(v / divisor) for v in samples))
    pad = array('h', [0]) * (FRAMES - len(samples))
    if late:
        pad.extend(samples)
        return pad
    samples.extend(pad)
    return samples


def room_tone():
    rng = random.Random(4921)
    red = 0.
    for i in range(FRAMES):
        t = i / RATE
        red = .97 * red + .16 * rng.uniform(-1, 1)
        gain = .75 + .25 * math.sin(math.tau * .27 * t)
        yield round(gain * (145 * red + 35 * math.sin(math.tau * 60 * t)))


def typing():
    rng = random.Random(1846)
    keys = iter(round(RATE * t) for t in (.31, .41, .54, .73, 1.62, 1.71, 1.83, 2.1, 3.04, 3.27, 3.47))
    strike = next(keys)
    level = 0.
    for i, ambient in enumerate(room_tone()):
        if i == strike:
            level = rng.uniform(625, 1550)
            strike = next(keys, FRAMES)
        yield ambient + round(level * rng.uniform(-1, 1)) if level >= 1 else ambient
        level *= .992


def regression_noise(*, ringing):
    # Each exact four-second fixture independently produced phantom speech on RC5.
    rng = random.Random(20261201)
    red = low = 0.
    for i in range(FRAMES):
        t = i / RATE
        white = rng.uniform(-1, 1)
        red = .97 * red + .16 * white
        if ringing:
            value = 120 * red + 2100 * math.exp(-(t % 1.38) / .05) * math.sin(math.tau * 640 * t)
        else:
            low = .90 * low + .15 * white
            value = 130 * red + 1150 * low * (1 + math.sin(math.tau * .7 * t)) ** 2
        yield round(value)


def windows(args):
    rng = random.Random(4921)
    thanks = phrase(args.thanks, 1) if args.thanks else None
    def hiss(level):
        return array('h', (rng.randint(-level, level) for _ in range(FRAMES)))
    def hum(level):
        return array('h', (round(level * math.sin(math.tau * 60 * i / RATE)) for i in range(FRAMES)))
    yield 'digital silence', array('h', [0]) * FRAMES, None
    yield 'DC offset', array('h', [14]) * FRAMES, None
    yield 'low hiss', hiss(12), None
    yield 'low hum', hum(35), None
    yield 'fluctuating room tone', array('h', room_tone()), None
    yield 'quiet speech', phrase(args.first, 8), args.first_word
    yield 'silent pause', array('h', [0]) * FRAMES, None
    yield 'modulated fan noise', array('h', regression_noise(ringing=False)), None
    if thanks is not None:
        yield 'first spoken thanks', thanks, THANKS
    yield 'ringing microphone pops', array('h', regression_noise(ringing=True)), None
    yield 'typing bursts', array('h', typing()), None
    if thanks is not None:
        yield 'repeated spoken thanks', thanks, THANKS
    yield 'stronger hiss', hiss(200), None
    yield 'stronger hum', hum(400), None
    yield 'faint first phrase', phrase(args.first, 64), args.first_word
    yield 'faint second phrase', phrase(args.second, 64), args.second_word
    if args.yes and args.no:
        yield 'brief early reply', phrase(args.yes, 8), 'yes'
        yield 'brief late reply', phrase(args.no, 8, late=True), 'no'


def matches_words(text, expected, source, exact):
    body = text.split(f'{source}: ', 1)[-1]
    words = re.findall(r'\w+', body.casefold())
    return words == expected.casefold().split() if exact else expected.casefold() in words


def game_effect():
    """A repeating, decaying electronic pickup chord. No voice or recorded audio."""
    tones = (330, 440, 660, 880)
    beat = RATE // 4
    phase = 0.
    for i in range(FRAMES):
        phase += math.tau * tones[(i // beat) % len(tones)] / RATE
        envelope = math.exp(-8 * (i % beat) / RATE)
        yield round(2400 * envelope * (math.sin(phase) + .34 * math.sin(2 * phase)))


def repeated_replies(harness, output, fixture):
    sources = ['Microphone', 'Generated game']
    signals = {'idle': bytes(2 * FRAMES), 'game': array('h', game_effect()).tobytes()}
    spoken = pad_half(fixture_pcm(fixture))
    tail = memoryview(signals['idle'])[:2 * HALF_FRAMES]
    # Both sources use the same clock and the exact same spoken PCM. At the middle
    # boundary two indistinguishable hypotheses must remain attached to different sources.
    pairs = [('idle', 'game'), ('speech', 'game'), ('speech', 'speech'), ('idle', 'speech'), ('game', 'idle')]
    expected = {(s, n * FRAMES) for n, pair in enumerate(pairs) for s, signal in enumerate(pair) if signal == 'speech'}
    output.mkdir()
    with harness.child('live', '--local', '--confirmed', '--output-dir', output,
                       '--source', sources[0], '--source', sources[1]) as child:
        child.state('ready')
        draft = start(child, 'generated-repeated-replies', sources)
        rows = []
        confirmed_count = 0
        for n, pair in enumerate(pairs):
            pos = n * FRAMES
            previous = draft.read_bytes()
            for s, signal in enumerate(pair):
                if signal == 'speech':
                    send_pcm(child.send, s, pos, spoken)
                    read_through(child, rows, lambda r: (h := r.get('hypothesis')) and
                                 hypothesis_key(h) == (s, pos) and h['text'])
                else:
                    send_pcm(child.send, s, pos, signals[signal])
            assert draft.read_bytes() == previous, 'An unconfirmed reply or game sound was appended'
            for s, signal in enumerate(pair):
                if signal != 'speech':
                    continue
                send_pcm(child.send, s, pos + HALF_FRAMES, tail)
                status = read_through(child, rows, lambda r: (h := r.get('resolved_hypothesis')) and
                                      hypothesis_key(h) == (s, pos))
                assert matches_words(status.get('preview', ''), THANK_YOU, sources[s], exact=True), status
                confirmed_count += 1
            assert len(THANK_YOU_PHRASE.findall(draft.read_text(encoding='utf-8'))) == confirmed_count
        cutoff = len(pairs) * FRAMES
        child.send(encode_control('End', end=cutoff))
        saved = Path(read_through(child, rows, lambda r: r.get('state') == 'complete')['path'])
        child.done()
    for row in rows:
        if (h := row.get('hypothesis')) and h['text']:
            assert hypothesis_key(h) in expected, ('Provisional words on idle or game audio', h)
    committed = [hypothesis_key(row['resolved_hypothesis']) for row in rows if row.get('preview')]
    assert sorted(committed) == sorted(expected), committed
    index, journal = index_for(saved)
    assert set(output.iterdir()) == {saved, index} and not draft.exists()
    assert journal[0]['type'] == 'begin' and journal[0]['sources'] == sources
    speech = [r for r in journal if r['type'] == 'speech' and r['text'].strip()]
    assert sorted((r['source'], r['start_frame'], r['end_frame']) for r in speech) == sorted(
        (sources[s], pos, pos + FRAMES) for s, pos in expected), speech
    assert all(matches_words(r['text'], THANK_YOU, r['source'], exact=True) for r in speech), speech
    last = journal[-1]
    assert (last['type'], last['speech_entries'], last['gaps'], last['incomplete'], last['cutoff_frame']) == (
        'end', len(expected), 0, False, cutoff)
    assert len(THANK_YOU_PHRASE.findall(saved.read_text(encoding='utf-8'))) == len(expected)
    print(json.dumps({'repeated_phrase': THANK_YOU, 'hypotheses_resolved': sorted(committed),
                      'frames_with_spoken_replies': [[r['source'], r['start_frame']] for r in speech],
                      'unvoiced_controls': ['digital silence', 'generated game pickup chord']}))


def check(args):
    with TemporaryDirectory(dir=args.scratch) as tmp:
        root = Path(tmp).resolve()
        output, env = create_profile(root / 'profile')
        harness = Harness(args.worker.resolve(strict=True), root)
        harness.env = env
        source = 'Microphone'  # Same label as the GUI; the worker reads only our piped fixture PCM.
        silent, spoken = [], []
        thanks_previews = 0
        with harness.child('live', '--local', '--confirmed', '--output-dir', output, '--source', source) as child:
            child.state('ready')
            draft = start(child, 'speech-only-local', [source])
            previous = draft.read_bytes()
            pos = 0
            previews = []
            tentative = []

            def window_finished(row):
                if (h := row.get('hypothesis')) and h['text']:
                    tentative.append(h)
                if row.get('preview'):
                    previews.append(row['preview'])
                return row.get('path') == str(draft) and 'Request ' in row['message']

            for name, samples, expected in windows(args):
                for offset in range(0, FRAMES, PACKET_FRAMES):
                    child.send(encode_audio(0, pos + offset, samples[offset:offset + PACKET_FRAMES].tobytes()))
                previews.clear()
                tentative.clear()
                child.state('active', window_finished)
                current = draft.read_bytes()
                assert current.startswith(previous)
                addition = current[len(previous):].decode('utf-8')
                preview = '\n'.join(previews)
                if expected is None:
                    assert addition == '' and not previews and not tentative, (name, addition, preview, tentative)
                    silent.append(name)
                else:
                    exact = expected == THANKS or name.startswith('brief ')
                    assert all(matches_words(text, expected, source, exact) for text in (addition, preview)), (
                        name, addition, preview)
                    if expected == THANKS:
                        stamp = f'{pos // (60 * RATE):02d}:{pos // RATE % 60:02d} {source}: '
                        assert addition.lstrip('\n').startswith(stamp) and preview.startswith(stamp), (
                            name, stamp, addition, preview)
                    thanks_previews += len(THANKS_PHRASE.findall(preview))
                    spoken.append((pos, expected, exact))
                previous = current
                pos += FRAMES
            child.send(encode_control('End', end=pos))
            saved = Path(child.state('complete')['path'])
            child.done()
        final = saved.read_bytes()
        assert not draft.exists() and final.startswith(previous)
        assert final[len(previous):].strip() == b'[Status] Complete'
        if args.thanks:
            assert thanks_previews == 2
            assert len(THANKS_PHRASE.findall(previous.decode('utf-8'))) == 2
            assert len(THANKS_PHRASE.findall(final.decode('utf-8'))) == 2
        index, rows = index_for(saved)
        assert set(output.iterdir()) == {saved, index}
        assert rows[0]['type'] == 'begin' and rows[0]['sources'] == [source]
        words = [r for r in rows if r['type'] == 'speech' and r['text'].strip()]
        end = rows[-1]
        assert len(spoken) == len(words) == end['speech_entries']
        assert (end['type'], end['gaps'], end['incomplete'], end['cutoff_frame']) == ('end', 0, False, pos)
        for (pos, expected, exact), row in zip(spoken, words):
            assert matches_words(row['text'], expected, source, exact), row['text']
            assert (row['source'], row['start_frame'], row['end_frame']) == (source, pos, pos + FRAMES)
        print(json.dumps({'no_transcript_line': silent, 'recognized': [r['text'] for r in words],
                          'speech_entries': len(words), 'spoken_thanks_windows': thanks_previews if args.thanks else None,
                          'audio_files_created': 0}))
        if thank_you := getattr(args, 'thank_you', None):
            repeated_replies(harness, root / 'two-source-replies', thank_you)
        assert not list(root.rglob('*.wav'))


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    for name in ('worker', 'first', 'second', 'scratch'):
        p.add_argument(name, type=Path, help={
            'worker': 'Packaged transcribe.exe with a bundled English base.en model',
            'first': 'First generated English WAV (48 kHz mono PCM16, at most 4 seconds)',
            'second': 'Second generated English WAV (same format as first)',
            'scratch': 'Existing scratch directory for isolated profiles',
        }[name])
    p.add_argument('--first-word', default='train'); p.add_argument('--second-word', default='boat')
    p.add_argument('--yes', type=Path, help='Generated WAV genuinely saying "yes"; supply with --no')
    p.add_argument('--no', type=Path, help='Generated WAV genuinely saying "no"; supply with --yes')
    p.add_argument('--thanks', type=Path,
                   help='Generated English WAV genuinely saying "Thanks for watching!" (same format as first)')
    p.add_argument('--thank-you', type=Path,
                   help='Generated WAV saying exactly "Thank you"; check repetition within and across sources against game audio')
    args = p.parse_args()
    if bool(args.yes) != bool(args.no):
        p.error('Supply both short-reply fixtures or neither.')
    check(args)
