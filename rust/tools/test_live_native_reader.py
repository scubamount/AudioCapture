"""Exercise the packaged GUI and recognizer together. Substitute generated PCM only, never play audio."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from hashlib import file_digest
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
from threading import Thread


sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_live_local import feed, window_check
from test_live_quiet import THANKS, THANKS_PHRASE, matches_words
from test_live_revision import (HALF_FRAMES, assert_pending, assert_publication, confirmed_status,
                                first_hypothesis, fixture_pcm, hypothesis_key, pad_half, send_pcm, words)
from test_live_ui_latency import until
from test_live_worker import RATE, encode_control


def frame(stream):
    header = stream.read(9)
    magic, kind, length = struct.unpack('<4sBI', header)
    assert magic == b'ACL1' and kind in (0, 1) and length <= 65536
    data = stream.read(length)
    assert len(data) == length
    return header + data, json.loads(data) if kind == 0 else {}


def mirror_status(stream, path):
    # Record the real worker's protocol on a separate pipe; forward its bytes to the GUI unmodified.
    with stream, open(path, 'wb') as log:
        for line in stream:
            log.write(line); log.flush()
            sys.stdout.buffer.write(line); sys.stdout.buffer.flush()


def feed_worker(args):
    assert args[0] == 'live' and '--local' in args and '--confirmed' in args
    assert args.count('--source') == 1
    status_log = os.environ.get('READER_STATUS')
    child = subprocess.Popen([os.environ['READER_TEST_WORKER'], *args], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE if status_log else None, creationflags=subprocess.CREATE_NO_WINDOW)
    if status_log:
        # Ready must reach the GUI before waiting for its Start frame.
        relay = Thread(target=mirror_status, args=(child.stdout, status_log), daemon=True)
        relay.start()
    try:
        upstream = sys.stdin.buffer
        packet, event = frame(upstream)
        start = event['Start']
        assert start['sources'] == [args[args.index('--source') + 1]] == [Path(sys.executable).name]
        child.stdin.write(packet); child.stdin.flush()
        # The real Start/Stop come from the GUI. Only the source samples and their end offset differ.
        def drain():
            while True:
                _, event = frame(upstream)
                if 'End' in event:
                    return
        with ThreadPoolExecutor(max_workers=1) as executor:
            stopped = executor.submit(drain)
            class Sink:
                send = child.stdin.write
            first, second = Path(os.environ['READER_FIRST']), Path(os.environ['READER_SECOND'])
            release = Path(os.environ['READER_NEXT'])
            if status_log:
                end = send_pcm(child.stdin.write, 0, start['first'], pad_half(fixture_pcm(first)))
                child.stdin.flush()
                until('first hypothesis observed or GUI stopped', lambda: release.exists() or stopped.done(), seconds=50)
                if release.exists():
                    end = send_pcm(child.stdin.write, 0, end, pad_half(fixture_pcm(second)))
                    child.stdin.flush()
                stopped.result(timeout=50)
            else:
                end = feed(Sink(), first, start['first'])
                child.stdin.flush()
                until('first phrase observed', release.exists, seconds=45)
                remaining = [second]
                if thanks := os.environ.get('READER_THANKS'):
                    remaining.extend([Path(thanks)] * 2)
                for fixture in remaining:
                    end = feed(Sink(), fixture, end)
                child.stdin.flush()
                stopped.result(timeout=45 * len(remaining))
        child.stdin.write(encode_control('End', end=end)); child.stdin.close()
        code = child.wait(timeout=30)
        if status_log:
            relay.join(timeout=5)
            assert not relay.is_alive(), 'Worker status pipe did not close'
        return code
    finally:
        if child.poll() is None:
            child.kill(); child.wait(timeout=10)


def sha(path):
    with path.open('rb') as f:
        return file_digest(f, 'sha256').hexdigest()


class Reader:
    def __init__(self, args):
        self.args = args

    def prepare(self, exe, root, env):
        self.next = root / 'first-visible'
        folder = root / 'test-companion'; folder.mkdir()
        target = folder / exe.name
        shutil.copyfile(exe, target)
        assert sha(exe) == sha(target)
        shutil.copyfile(self.args.feeder, folder / 'transcribe.exe')
        env.update(READER_TEST_WORKER=str(self.args.worker.resolve(strict=True)),
                   READER_TEST_PYTHON=sys.executable, READER_TEST_SCRIPT=str(Path(__file__).resolve()),
                   READER_FIRST=str(self.args.first.resolve(strict=True)), READER_SECOND=str(self.args.second.resolve(strict=True)),
                   READER_NEXT=str(self.next))
        if thanks := getattr(self.args, 'thanks', None):
            env['READER_THANKS'] = str(thanks.resolve(strict=True))
        return target

    def before_stop(self, api, top, draft):
        preview = lambda: api.read_text(api.control(top, 148))
        first, second = self.args.first_word.casefold(), self.args.second_word.casefold()
        def committed(test):
            current = preview()
            if test(current):
                text = draft.read_text(encoding='utf-8')
                if all(line in text for line in current.splitlines()):
                    return current, text
        initial, _ = until('first committed word in the native edit and draft',
                           lambda: committed(lambda s: first in s.casefold()), seconds=35)
        assert second not in initial.casefold()
        self.next.touch(exist_ok=False)
        def all_speech(s):
            return second in s.casefold() and (not self.args.thanks or len(THANKS_PHRASE.findall(s)) == 2)
        current, self.draft = until('remaining committed words in the native edit and draft',
                                    lambda: committed(all_speech), seconds=105 if self.args.thanks else 35)
        assert first in self.draft.casefold() and second in self.draft.casefold(), 'Both phrases must be in the growing file'
        if self.args.thanks:
            assert all(len(THANKS_PHRASE.findall(text)) == 2 for text in (self.draft, current))
        assert current.startswith(initial + '\r\n') and second in current[len(initial):].casefold(), (
            'Native edit dropped the first recognized line; both words are in the draft', initial, current)
        self.current = current

    def after_stop(self, preview, final, events):
        assert preview == self.current, 'Stop replaced or lost the live reader text'
        complete = final.read_text(encoding='utf-8')
        assert complete.startswith(self.draft) and complete[len(self.draft):].strip() == '[Status] Complete'
        speech = [e for e in events if e['type'] == 'speech' and e['text'].strip()]
        first = events[0]['start_frame']
        count = 4 if self.args.thanks else 2
        source, = events[0]['sources']
        assert [(e['source'], e['start_frame'], e['end_frame']) for e in speech] == [
            (source, first + i * 4 * RATE, first + (i + 1) * 4 * RATE) for i in range(count)
        ]
        end = events[-1]
        assert (end['speech_entries'], end['gaps'], end['incomplete'], end['cutoff_frame']) == (
            count, 0, False, first + count * 4 * RATE)
        if self.args.thanks:
            assert all(matches_words(e['text'], THANKS, source, exact=True) for e in speech[2:])
            assert len(THANKS_PHRASE.findall(complete)) == 2
        lines = preview.splitlines()
        assert len(lines) == len(speech) and all(' '.join(e['text'].split()) in line for e, line in zip(speech, lines))
        self.next.unlink()  # The next app process must wait for its own first visible phrase.
        print(json.dumps({'native_lines_before_stop': lines, 'two_phrases_in_draft': True,
                          'same_preview_after_stop': True, 'full_text_saved': True,
                          'final': str(final), 'audio_played': False}), flush=True)


class RevisionReader(Reader):
    def prepare(self, exe, root, env):
        target = super().prepare(exe, root, env)
        self.log = root / 'fixture-worker-status.log'
        self.localappdata = env['LOCALAPPDATA']
        env['READER_STATUS'] = str(self.log)
        self.full_window = True  # The second private app instance stops with just the first half.
        return target

    def statuses(self):
        return [json.loads(line) for line in self.log.read_bytes().split(b'\n')[:-1]]

    def before_stop(self, api, top, draft):
        source = Path(sys.executable).name
        def displayed(word):
            text = api.read_text(api.control(top, 148))
            return text if word.casefold() in words(text) else None
        visible = until('native first-pass hypothesis before releasing later audio',
                        lambda: displayed(self.args.first_word), seconds=40)
        self.hypothesis = first_hypothesis(self.statuses(), self.args.first_word, self.args.second_word)
        prefix, label, body = visible.partition(f'{source}: ')
        assert label and any(not ch.isspace() and ch not in '0123456789:' for ch in prefix), visible
        assert len(visible.splitlines()) == 1 and words(body) == words(self.hypothesis['text']), visible
        interval = draft.read_text(encoding='utf-8').splitlines()[0].split(' | transcript ', 1)[1]
        self.initial = assert_pending(self.localappdata, interval, draft, self.args.first_word, self.args.second_word)
        if self.full_window:
            self.next.touch(exist_ok=False)
            def displayed_commit():
                text = displayed(self.args.second_word)
                if text and any(r.get('resolved_hypothesis') and r.get('preview') == text for r in self.statuses()):
                    return text
            self.current = until('later words replaced the first-pass row in the native edit', displayed_commit, seconds=40)
            confirmed = confirmed_status(self.statuses(), self.hypothesis)
            assert self.current == confirmed['preview'] and draft.read_text(encoding='utf-8') == self.initial + self.current
        # Otherwise do not release B: window_check presses the real Stop while A is still provisional.

    def after_stop(self, preview, final, events):
        first = events[0]['start_frame']
        assert hypothesis_key(self.hypothesis) == (0, first), self.hypothesis
        confirmed = confirmed_status(self.statuses(), self.hypothesis)
        assert preview == confirmed['preview'] and (not self.full_window or preview == self.current), preview
        end = first + HALF_FRAMES * (2 if self.full_window else 1)
        assert_publication(final, events, self.initial, preview, first, end, Path(sys.executable).name,
                           self.args.first_word, self.args.second_word, later=self.full_window)
        print(json.dumps({'native_cutoff': 'full-window' if self.full_window else 'partial-stop',
                          'hypothesis': self.hypothesis, 'committed': preview, 'speech_entries': 1}), flush=True)
        self.next.unlink(missing_ok=True)
        self.full_window = False


if __name__ == '__main__':
    if sys.argv[1:2] == ['--feed']:
        sys.exit(feed_worker(sys.argv[2:]))
    p = argparse.ArgumentParser(description=__doc__)
    for name in ('worker', 'first', 'second', 'scratch', 'feeder'):
        p.add_argument(name, type=Path, help={
            'worker': 'Packaged transcribe.exe beside audio-capture.exe and the bundled English base.en model',
            'first': 'First generated English WAV (48 kHz mono PCM16, at most 4 seconds)',
            'second': 'Second generated English WAV (same format as first)',
            'scratch': 'Existing scratch directory for isolated profiles',
            'feeder': 'Test companion exe built from tools/fixtures/reader_pcm.rs',
        }[name])
    p.add_argument('--first-word', default='train'); p.add_argument('--second-word', default='boat')
    mode = p.add_mutually_exclusive_group()
    mode.add_argument('--thanks', type=Path,
                      help='Feed the generated English "Thanks for watching!" WAV in two more 4-second chunks per Stop')
    mode.add_argument('--revision', action='store_true',
                      help='Use two sub-2-second generated WAVs: revise A with B, then repeat and Stop on A alone')
    args = p.parse_args()
    window_check(args, reader=RevisionReader(args) if args.revision else Reader(args))
