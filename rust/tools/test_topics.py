"""Exercise Topics, automatic recording names and cited notes on a private desktop."""
from contextlib import closing, contextmanager
from datetime import datetime
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import wave

from test_archive_ui import (
    ALL_NOTES, ArchiveDesktop, NAV_RECORDINGS, NAV_TOPICS, NOTE_BODY, NOTE_DETAIL, NOTE_SOURCES,
    NOTES, OPEN_PASSAGE, PASSAGES, PASSAGE_TEXT, RECORDING_LIST, REVIEW_CHANGES, REVIEW_SOURCE,
    SAVE_NOTE, TOPIC_FILTER, TOPIC_LIST,
)
from test_catchup import batch_pair
from test_live_ui_latency import WM_CLOSE, until
from test_local_mp4 import create_profile

RENAME, NAME_EDIT, SAVE_NAME, TOPIC_SUMMARY = range(9113, 9117)
PICK, READER = 9015, 9007
WM_KEYDOWN, LB_GETCURSEL = 0x100, 0x188
ORIGINAL = [
    (1000, 8000, 'Copper routing. Amber sleeves fit.'),
    (12000, 18000, 'Copper routing. Violet pins align.'),
    (19000, 22000, 'Copper routing. Gray leads connect.'),
    (24000, 29000, 'Budget review. The estimate changed.'),
    (34000, 38000, 'Budget review. The quote arrived.'),
]
UPDATED = [
    (1000, 8000, 'Dock schedule. Small boxes ship.'),
    (12500, 17500, 'Dock schedule. Violet containers depart.'),
    (19000, 22000, 'Dock schedule. Empty crates return.'),
]
BODY = 'Copper routing. Check the violet pins before the next inspection.'
USER_TITLE = 'Bench handoff log'


class Library:
    def __init__(self, api, app):
        self.api, self.app = api, app
        self.page = until('embedded library', lambda: api.archive_page(app))

    def control(self, ident):
        return self.api.control(self.page, ident)

    def text(self, ident):
        return self.api.read_text(self.control(ident))

    def rows(self, ident):
        return self.api.list_rows(self.control(ident))

    def button(self, ident):
        self.api.button(self.page, ident)

    def available(self, ident):
        h = self.control(ident)
        return self.api.shown(h) and self.api.user.IsWindowEnabled(h)

    def focus_edit(self, ident):
        edit = self.control(ident)
        self.api.post(edit, 0x201, 1, 0x20002)
        self.api.post(edit, 0x202, 0, 0x20002)
        until(f'edit {ident} has focus', lambda: self.api.focus(self.page) == edit)
        return edit

    def section(self, nav):
        self.api.section(self.app, nav)

    def topic(self, phrase, recordings):
        self.api.set_text(self.control(TOPIC_FILTER), phrase.swapcase())
        label = f'{recordings} recording' + ('s' if recordings != 1 else '')
        until(f'{phrase} in {label}', lambda: any(phrase.casefold() in row.casefold() and label in row.casefold()
                                                  for row in self.rows(TOPIC_LIST)))
        self.api.select_row(self.page, TOPIC_LIST, phrase)
        assert len(self.rows(TOPIC_LIST)) == 1, self.rows(TOPIC_LIST)

    def all_note(self, title):
        if not any(row.removesuffix(" · Source changes") == title for row in self.rows(NOTES)):
            self.button(ALL_NOTES)
        self.api.select_row(self.page, NOTES, title)

    def reader(self, title, cue):
        start, _, text = cue
        until('focus on the exact recording passage', lambda: self.api.focus(self.page) == self.control(READER)
              and self.api.shown(self.control(READER)) and title in self.text(READER) and text in self.text(READER))
        assert self.text(PICK).startswith(f'00:00:{start // 1000:02d}') and text in self.text(PICK), self.text(PICK)
        assert f'00:00:{start // 1000:02d}.{start % 1000:03d}' in self.text(READER), self.text(READER)


@contextmanager
def session(api, exe, desktop, desk, env, root):
    with api.process(exe, desktop, env, root) as proc:
        app = until('private recorder', lambda: api.window(desk, proc.pid, 'Audio Capture'))
        yield Library(api, app)
        api.post(app, WM_CLOSE)
        until('recorder closed', lambda: api.kernel.WaitForSingleObject(proc.process, 0) == 0)


def run(exe):
    api = ArchiveDesktop()
    with tempfile.TemporaryDirectory(prefix='ac-topics-') as temporary, api.desktop() as (desktop, desk):
        root = Path(temporary) / 'profile'
        captures, env = create_profile(root)
        settings = Path(env['LOCALAPPDATA']) / 'AudioCaptureRust' / 'settings.json'
        settings.parent.mkdir(exist_ok=True)
        settings.write_text(json.dumps(dict(version=1,settings=dict(folder=str(captures),
            transcript_output_folder=str(captures)))), encoding='utf-8')
        def cli(*args):
            api.archive_command(exe, desktop, env, root, *args)

        def transcript(recording, cues):
            path = root / 'passages.json'
            path.write_text(json.dumps({'segments': [dict(start_ms=a, end_ms=b, text=t) for a, b, t in cues]}),
                            encoding='utf-8')
            cli('import-transcript', recording, str(path))

        def catchup():
            subprocess.run([exe.with_name('transcribe.exe'), 'library-catchup'], cwd=root, env=env,
                           check=True, timeout=30, capture_output=True, creationflags=subprocess.CREATE_NO_WINDOW)

        cli('list')  # Create only the isolated schema, with no recordings or saved notes.
        with closing(sqlite3.connect(env['AUDIO_CAPTURE_ARCHIVE'], isolation_level=None)) as db:
            def rows(sql, *args):
                return db.execute(sql, args).fetchall()

            def citations(note):
                return rows('select window_id,turn_id,start_ms,end_ms from note_sources where note_id=?', note)

            def saved(note):
                return rows('select body,state,revision from notes where id=?', note)

            with session(api, exe, desktop, desk, env, root) as ui:
                ui.section(NAV_TOPICS)
                assert ui.available(TOPIC_FILTER) and ui.available(TOPIC_LIST) and ui.available(ALL_NOTES)
                assert ui.rows(TOPIC_LIST) == ui.rows(PASSAGES) == ui.rows(NOTES) == []
                assert not ui.available(OPEN_PASSAGE) and not ui.available(SAVE_NOTE) and not ui.available(REVIEW_SOURCE)

                # A valid older note with no citation must remain readable, even without a single topic.
                db.execute("insert into notes values('unlinked','Loose checklist','Pack the test clips.','current',1,1,1)")
                db.execute("insert into note_revisions(note_id,revision,body,state,created_at) "
                           "values('unlinked',1,'Pack the test clips.','current',1)")
                ui.section(NAV_RECORDINGS)
                ui.section(NAV_TOPICS)
                ui.all_note('Loose checklist')
                assert 'Pack the test clips.' in ui.text(NOTE_DETAIL) and not ui.available(REVIEW_SOURCE)

                cli('seed')
                ui.section(NAV_RECORDINGS)
                titles = ui.rows(RECORDING_LIST)
                for phrase in ('Budget review', 'Hiring plan', 'Design review'):
                    assert any(phrase.casefold() in row.casefold() for row in titles), (phrase, titles)
                path = root / 'sample-04.wav'
                with wave.open(str(path), 'wb') as audio:
                    audio.setparams((1, 1, 8000, 0, 'NONE', 'not compressed'))
                    audio.writeframes(bytes([128]) * (40 * 8000))
                cli('import', str(path), '40000')
                (recording, started_at), = rows("select id,started_at from windows where origin='import'")
                transcript(recording, ORIGINAL)
                until('visible Recordings indexes and names the new recording', lambda:
                      any('copper routing' in row.casefold() for row in ui.rows(RECORDING_LIST)))
                (automatic, ownership), = rows('select w.title,s.title_source from windows w join recording_topic_state s '
                                               'on s.window_id=w.id where w.id=?', recording)
                assert ownership == 'automatic' and 'copper routing' in automatic.casefold() and automatic != path.stem
                api.select_row(ui.page, RECORDING_LIST, automatic)
                summary = ui.text(TOPIC_SUMMARY).casefold()
                assert ui.api.shown(ui.control(TOPIC_SUMMARY)) and summary.startswith('topics:')
                assert 'copper routing' in summary and 'budget review' in summary, summary
                (old_turn, old_transcript), = rows('select id,transcript_id from turns where window_id=? and start_ms=12000', recording)

                ui.section(NAV_TOPICS)
                ui.topic('Budget review', 2)
                passages = ui.rows(PASSAGES)
                assert len(passages) == 4 and sum(automatic in row for row in passages) == 2, passages
                ui.topic('Copper routing', 1)
                passages = ui.rows(PASSAGES)
                day = datetime.fromtimestamp(started_at / 1000).date().isoformat()
                assert len(passages) == 3, passages
                for row, second in zip(passages, (19, 12, 1)):
                    assert automatic in row and day in row and f'00:00:{second:02d}' in row, row

                # Exercise real Tab/arrow/Enter routing. The middle passage is neither the newest
                # topic result nor the first turn in the recording; selecting either default is wrong.
                ui.focus_edit(TOPIC_FILTER)
                for before, after in [(TOPIC_FILTER, TOPIC_LIST), (TOPIC_LIST, PASSAGES)]:
                    api.post(ui.control(before), WM_KEYDOWN, 0x09)
                    until(f'Tab to {after}', lambda: api.focus(ui.page) == ui.control(after))
                listing = ui.control(PASSAGES)
                for key, index, cue in [(0x24, 0, ORIGINAL[2]), (0x28, 1, ORIGINAL[1]),
                                        (0x26, 0, ORIGINAL[2]), (0x28, 1, ORIGINAL[1])]:
                    api.post(listing, WM_KEYDOWN, key)
                    until(f'passage {cue[0]} selected', lambda: api.send(listing, LB_GETCURSEL) == index
                          and cue[2] in ui.text(PASSAGE_TEXT))
                api.post(listing, WM_KEYDOWN, 0x0d)
                ui.reader(automatic, ORIGINAL[1])
                ui.section(NAV_TOPICS)
                draft = ui.focus_edit(NOTE_BODY)
                api.replace_edit(draft, BODY)
                api.send(draft, 0xB1, 7, 14)  # EM_SETSEL
                selection = api.send(draft, 0xB0)  # EM_GETSEL
                assert selection == ((14 << 16) | 7)
                (other,), = rows("select window_id from turns where start_ms=1000 and lower(text) like '%hiring plan%'")
                transcript(other, [(1000, 8000, 'Supply audit. Count the boxes.'),
                                   (12000, 18000, 'Supply audit. The count is final.')])
                until('unrelated transcript indexed while editing', lambda: rows(
                    'select indexed_revision from recording_topic_state where window_id=?', other) == [(2,)])
                assert api.focus(ui.page) == draft and ui.text(NOTE_BODY) == BODY and api.send(draft, 0xB0) == selection
                assert ORIGINAL[1][2] in ui.text(PASSAGE_TEXT), 'Refresh redirected the draft to a different passage'
                ui.button(SAVE_NOTE)
                (note, title), = rows('select id,title from notes where body=?', BODY)
                assert 'copper routing' in title.casefold() and title != BODY, title
                assert citations(note) == [(recording, old_turn, 12000, 18000)]
                assert saved(note) == [(BODY, 'current', 1)] and BODY in ui.text(NOTE_DETAIL)
                ui.topic('Budget review', 2)
                assert all(title not in row for row in ui.rows(NOTES)), 'A different passage in this recording leaked the note'
                ui.topic('Copper routing', 1)
                api.select_row(ui.page, NOTES, title)
                assert '00:00:12' in ui.text(NOTE_SOURCES), ui.text(NOTE_SOURCES)
                ui.button(REVIEW_SOURCE)
                ui.reader(automatic, ORIGINAL[1])

                ui.button(RENAME)
                assert ui.text(NAME_EDIT) == automatic, ui.text(NAME_EDIT)
                api.set_text(ui.control(NAME_EDIT), USER_TITLE)
                ui.button(SAVE_NAME)
                until('new name appears in Recordings', lambda: any(USER_TITLE in row for row in ui.rows(RECORDING_LIST)))
                ui.section(NAV_TOPICS)
                ui.topic('Copper routing', 1)
                assert all(USER_TITLE in row for row in ui.rows(PASSAGES)), ui.rows(PASSAGES)
                transcript(recording, UPDATED)
                # Stay on this page. Its idle refresh, not re-entering Topics, must remove the old results.
                until('disappeared topic and passages are removed', lambda: not ui.rows(TOPIC_LIST) and not ui.rows(PASSAGES))
                assert rows('select w.title,s.title_source,s.indexed_revision,s.transcript_revision from windows w '
                            'join recording_topic_state s on s.window_id=w.id where w.id=?', recording) == [(USER_TITLE, 'user', 2, 2)]
                assert not rows("select 1 from recording_topics where lower(phrase)='copper routing'")
                assert not rows('select 1 from recording_topic_passages p join turns t on t.id=p.turn_id '
                                'where p.window_id=? and t.transcript_id=?', recording, old_transcript)
                (new_turn,), = rows('select t.id from turns t join transcripts tr on tr.id=t.transcript_id '
                                    'where t.window_id=? and tr.revision=2 and t.start_ms=12500', recording)
                assert new_turn != old_turn and saved(note) == [(BODY, 'stale', 1)]
                ui.all_note(title)
                ui.button(REVIEW_SOURCE)
                ui.reader(USER_TITLE, UPDATED[1])
                assert citations(note) == [(recording, old_turn, 12000, 18000)], 'Opening a source must not confirm it'

            with session(api, exe, desktop, desk, env, root) as ui:
                assert any(USER_TITLE in row for row in ui.rows(RECORDING_LIST))
                ui.section(NAV_TOPICS)
                ui.topic('Budget review', 1)
                assert len(ui.rows(PASSAGES)) == 2 and all(USER_TITLE not in row for row in ui.rows(PASSAGES))
                ui.all_note(title)
                assert BODY in ui.text(NOTE_DETAIL) and ui.available(REVIEW_CHANGES)
                ui.button(REVIEW_CHANGES)
                review = ui.text(NOTE_DETAIL)
                assert (USER_TITLE in review and '00:00:12.500' in review and UPDATED[1][2] in review
                        and UPDATED[0][2] not in review), review
                assert ui.text(REVIEW_CHANGES) == 'Confirm sources'
                assert saved(note) == [(BODY, 'stale', 1)] and citations(note) == [(recording, old_turn, 12000, 18000)]
                ui.button(REVIEW_CHANGES)
                assert saved(note) == [(BODY, 'current', 2)] and citations(note) == [(recording, new_turn, 12500, 17500)]
                assert rows('select revision,turn_id,start_ms,end_ms from note_citation_history where note_id=?', note) == [
                    (1, old_turn, 12000, 18000)]
                assert not ui.available(REVIEW_CHANGES)
                ui.topic('Dock schedule', 1)
                api.select_row(ui.page, NOTES, title)
                ui.button(REVIEW_SOURCE)
                ui.reader(USER_TITLE, UPDATED[1])

                # Catch up two text-only shells. Let the real Topics timer name both;
                # save the original (case-changed) caption of one through Recordings.
                paths = [captures / 'Unpacked.wav', captures / 'Preserved.wav']
                pairs = []
                for n, (media, phrase) in enumerate(zip(paths, ('Valve packing', 'Cable tension'))):
                    with wave.open(str(media), 'wb') as audio:
                        audio.setparams((1, 2, 16000, 0, 'NONE', 'not compressed'))
                        audio.writeframes(bytes([1 + n, 0]) * (16000 * 4))
                    pairs.append(batch_pair(media, 'initial', [(0, 500, phrase)]))
                    media.rename(root / (media.name + '.held'))
                catchup()
                ui.section(NAV_RECORDINGS)
                until('both standalone transcript shells have automatic names', lambda:
                      rows("SELECT COUNT(*) FROM windows WHERE origin='catchup-batch' AND title IN ('Valve packing','Cable tension')") == [(2,)])
                shells = dict(rows("SELECT title,id FROM windows WHERE origin='catchup-batch'"))
                api.select_row(ui.page, RECORDING_LIST, 'Cable tension')
                ui.button(RENAME)
                kept = pairs[1].stem.upper()
                api.set_text(ui.control(NAME_EDIT), kept)
                ui.button(SAVE_NAME)
                until('saved case-only original caption', lambda:
                      rows('SELECT title_source FROM recording_topic_state WHERE window_id=?', shells['Cable tension']) == [('user',)])
                for media in paths:
                    (root / (media.name + '.held')).rename(media)
                catchup()
                assert not rows('SELECT id FROM windows WHERE id=?', shells['Valve packing'])
                assert rows('SELECT title FROM windows WHERE id=?', shells['Cable tension']) == [(kept,)]
                assert not rows('SELECT t.id FROM turns t JOIN transcripts tr ON tr.id=t.transcript_id '
                                'WHERE tr.window_id=? AND tr.revision=(SELECT MAX(revision) FROM transcripts WHERE window_id=?)',
                                shells['Cable tension'], shells['Cable tension'])
                (target, primary_transcript), = rows("SELECT t.window_id,t.transcript_id FROM turns t "
                    "JOIN segments s ON s.window_id=t.window_id WHERE t.text='Valve packing'")
                until('first attached batch has been named', lambda:
                      rows('SELECT title FROM windows WHERE id=?', target) == [('Valve packing',)])
                batch_pair(paths[0], 'second', [(700, 1200, 'Harbor dredging.'),
                    (1500, 2000, 'Harbor dredging.'), (2500, 3000, 'Harbor dredging.')])
                catchup()
                ui.section(NAV_TOPICS)
                ui.topic('Harbor dredging', 1)
                assert len(ui.rows(PASSAGES)) == 3, ui.rows(PASSAGES)
                assert rows('SELECT id FROM transcripts WHERE window_id=?', target) == [(primary_transcript,)]
                (new_title,), = rows('SELECT title FROM windows WHERE id=?', target)
                assert 'harbor dredging' in new_title.casefold() and new_title != 'Valve packing', new_title
    print('Private desktop: generated names, topic counts, selected passage, saved notes, persistent rename and reviewed sources passed. No audio devices used.')


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve())
