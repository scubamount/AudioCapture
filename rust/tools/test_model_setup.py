"""Check the packaged worker's model setup in a fresh, disposable Windows profile."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import shutil
import tempfile

from test_people_library import WHISPER_ZIP, run, stage_exes


PACK_SHA = '6b97aa2a9c1c91837fe54a9780dad70503414d814fb3a1c7dc76886700bec6d2'
PACK_SIZE = 170376544


def stage_readonly_asset(source, destination):
    """Stage a pinned input we never edit, without duplicating large same-volume files."""
    try:
        destination.hardlink_to(source)
    except OSError:
        shutil.copyfile(source, destination)


def check(worker, pack, parent, online=False):
    with tempfile.TemporaryDirectory(dir=parent) as work:
        root = Path(work)
        local = root / 'appdata'
        local.mkdir()
        # Keep the control fixture virgin even when the release ships Whisper.
        worker = stage_exes(worker, root / 'candidate', archive=False, portable=False)
        env = {k: v for k, v in os.environ.items() if k.upper() in
               {'SYSTEMROOT', 'WINDIR', 'SYSTEMDRIVE', 'NUMBER_OF_PROCESSORS', 'PROCESSOR_ARCHITECTURE'}}
        env.update(USERPROFILE=str(root), APPDATA=str(local), LOCALAPPDATA=str(local), TEMP=str(root), TMP=str(root),
                   PATH='', AUDIO_CAPTURE_STATE_DIR=str(root / 'state'), AUDIO_CAPTURE_ARCHIVE=str(root / 'unused.db'))

        def call(group, action, data=None, grant=None, exit_code=0):
            result = subprocess.run([str(worker), 'control', group, action, '--json', '--input', '-'],
                                    cwd=root, env=env | ({'AUDIO_CAPTURE_GRANT_REF': grant} if grant else {}),
                                    input=json.dumps({'schema_version': 1} | (data or {})), text=True,
                                    capture_output=True, timeout=640, creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
            answer = json.loads(result.stdout)
            assert result.returncode == exit_code and answer['ok'] == (exit_code == 0), (group, action, answer.get('error'))
            return answer

        def model():
            entry, = call('profile', 'model_list')['models']
            return entry

        def setup_status(state, local_copy=None):
            result = run(worker, env, root, 'local-setup', 'status', timeout=120)
            status = json.loads(result.stdout)
            whisper = status['models']['whisper']
            assert status['whisper'] == whisper['state'] == state, whisper
            source = whisper['local_copy']
            assert (Path(source).resolve() if source is not None else None) == local_copy, whisper
            needs_download = state in ('missing', 'invalid') and local_copy is None
            assert (whisper['download_file'], whisper['download_bytes']) == (
                (WHISPER_ZIP, PACK_SIZE) if needs_download else (None, 0)), whisper
            return status

        def allow(operations, inputs):
            return call('grants', 'provision', {'policy': {'profiles': ['local-whisper'], 'operations': operations,
                        'input_roots': list(map(str, inputs)), 'output_roots': [], 'allow_headless_approval': True}})['grant_ref']

        def commit(plan, grant, approved=True, code=0):
            return call('profile', 'commit', {'plan_id': plan['plan_id'], 'approved': approved,
                        'idempotency_key': plan['plan_id']}, grant, code)

        initial = model()
        assert initial.get('readiness') == 'missing', f"Expected 'missing' model readiness, got {initial.get('readiness')!r}"
        initial_setup = setup_status('missing')
        assert initial['installed'] is False and not list(local.iterdir()) and not (root / 'state').exists()
        assert initial['download_sha256'] == PACK_SHA and initial['download_bytes'] == PACK_SIZE
        bad = root / 'incomplete.zip'
        bad.write_bytes(b'not a model')
        offline = allow(['model.import'], [pack, bad])
        download = {'operation': 'download_model'}
        remote = allow(['model.download'], [])
        call('profile', 'preview', download, offline, 3)
        call('profile', 'preview', {'operation': 'import_model', 'source_file': str(pack)}, remote, 3)
        plan = call('profile', 'preview', download, remote)
        assert plan['scope']['download_sha256'] == PACK_SHA
        commit(plan, remote, False, 2)
        assert not list(local.iterdir()) and not list((root / 'state' / 'jobs').iterdir())
        if online:
            commit(plan, remote)
            assert model()['readiness'] == 'ready'
        plan = call('profile', 'preview', {'operation': 'import_model', 'source_file': str(pack)}, offline)
        assert 'source_file' in plan['scope'] and not list((root / 'state' / 'jobs').iterdir())
        result = commit(plan, offline)
        assert result['state'] == 'installed' and model()['readiness'] == 'ready'
        assert commit(plan, offline) == result
        bad_plan = call('profile', 'preview', {'operation': 'import_model', 'source_file': str(bad)}, offline)
        error = commit(bad_plan, offline, code=1)['error']['message']
        assert 'ZIP' in error and model()['readiness'] == 'ready'
        # Change one byte of the *generated profile's installed copy*, without changing its size.
        config, = local.glob('AudioCaptureRust/models/whisper-base.en/*/config.json')
        with config.open('r+b') as f:
            first = f.read(1)[0]
            f.seek(0)
            f.write(bytes([first ^ 1]))
        damaged = model()
        assert damaged['readiness'] == 'invalid' and not damaged['installed']
        setup_status('invalid')
        sibling = root / 'previous package' / 'models' / WHISPER_ZIP
        sibling.parent.mkdir(parents=True)
        stage_readonly_asset(pack, sibling)
        sibling = sibling.resolve()
        reusable = setup_status('invalid', sibling)
        assert reusable['download_bytes'] == initial_setup['download_bytes'] - PACK_SIZE, reusable
        assert model()['readiness'] == 'invalid', 'Discovery must not repair a model before approval.'
        repair_grant = allow(['model.import'], [sibling])
        repair = call('profile', 'preview', {'operation': 'import_model', 'source_file': str(sibling)}, repair_grant)
        commit(repair, repair_grant)
        repaired = setup_status('ready')
        assert repaired['whisper_origin'] == 'installed' and Path(repaired['whisper_dir']).resolve() == config.parent.resolve()
        assert model()['readiness'] == 'ready' and not list((root / 'state' / 'jobs').iterdir())
        assert not (root / 'unused.db').exists()
        print('PASS model setup: discovery, scoped preview, consent, ZIP import, replay, damage, sibling-copy plan, repair; no recording or jobs.')
        if online:
            print('PASS explicit HTTPS model download and verification.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('worker', type=Path)
    parser.add_argument('pack', type=Path)
    parser.add_argument('fixture_parent', type=Path)
    parser.add_argument('--online', action='store_true', help='Explicitly test the pinned public download')
    args = parser.parse_args()
    with args.pack.open('rb') as source:
        assert hashlib.file_digest(source, 'sha256').hexdigest() == PACK_SHA
    check(args.worker.resolve(strict=True), args.pack.resolve(strict=True), args.fixture_parent.resolve(strict=True), args.online)
