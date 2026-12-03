"""Qualify the installed Windows models with the real consumer; never enroll from real audio.

Offline: py -3 -B tools/test_people_models.py --exe STAGE/transcribe.exe --assets ALK_DIR
Online:  py -3 -B tools/test_people_models.py --exe STAGE/transcribe.exe --online

The offline gate also installs from verified sibling copies with --downloads none.
Only --online allows the pinned public downloads, in a separate empty profile without
sources. Neither gate reads the user's model cache or settings.
"""
import argparse
from contextlib import contextmanager
import ctypes
from ctypes import wintypes
import hashlib
import json
import os
from pathlib import Path
import shutil
import tempfile

from test_model_setup import PACK_SIZE, stage_readonly_asset
from test_people_library import (ALK_FILES, WHISPER, WHISPER_FILES, WHISPER_ZIP, PrivateRun,
                                 arguments, demand, probe_ready, stage_exes)


def pins():
    manifest = Path(__file__).resolve().parents[1] / 'vendor' / 'alkove' / 'crates' / 'core' / 'models.json'
    models = json.loads(manifest.read_text(encoding='utf-8'))['models']
    return {row['file']: (row['bytes'], row['sha256']) for row in (models[k] for k in ('cue', 'timbre', 'focus'))}


def signature(path):
    with path.open('rb') as inp:
        h = hashlib.file_digest(inp, 'sha256')
    return path.stat().st_size, h.hexdigest()


def check_plan(status, expected, whisper, people, copies=None):
    """Compare the wire plan with independently pinned sizes and known fixture sources."""
    members = dict.fromkeys(ALK_FILES, people) if isinstance(people, str) else people
    states = {'whisper': whisper, **members}
    demand(status['whisper'] == whisper and status['people_models'] == members,
           ('Incorrect active model readiness', status))
    rows = status['models']
    demand(rows.keys() == states.keys(), ('Incorrect set of planned models', list(rows)))
    copies = copies or {}
    total = 0
    for key, state in states.items():
        source = copies.get(key)
        file = WHISPER_ZIP if key == 'whisper' else key
        needs_file = state in ('missing', 'invalid') and source is None
        size = (PACK_SIZE if key == 'whisper' else expected[key][0]) if needs_file else 0
        row = rows[key]
        local = row['local_copy']
        actual = (row['state'], Path(local).resolve() if local is not None else None,
                  row['download_file'], row['download_bytes'])
        required = state, source, file if needs_file else None, size
        demand(actual == required, (key, 'reported', actual, 'expected', required))
        total += size
    demand(status['download_bytes'] == total, ('Incorrect download total', status['download_bytes'], total))


def ready_on_disk(f, status, expected):
    demand(status['people'] == status['whisper'] == 'ready', ('Model action is not live-ready', status))
    check_plan(status, expected, 'ready', 'ready')
    demand(status['whisper_origin'] == 'installed' and Path(status['whisper_dir']).resolve() == f.app / WHISPER,
           ('Release relocation would lose the installed English model', status))
    actual = {name: signature(f.pack / name) for name in ALK_FILES}
    demand(actual == expected, f'Installed SDK assets do not match the independent vendored release manifest: {actual}')
    demand(all((f.app / WHISPER / name).is_file() for name in WHISPER_FILES), 'Incomplete per-user Whisper pack')


def identity(path):
    stat = path.stat()
    return stat.st_ino, stat.st_size, stat.st_mtime_ns


@contextmanager
def pin_directory(path):
    """A normal reader of v1 can deny directory deletion; member repair must still work."""
    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.CreateFileW.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
                                   wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    kernel.CreateFileW.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    kernel.CloseHandle.restype = wintypes.BOOL
    # GENERIC_READ, SHARE_READ | SHARE_WRITE (not DELETE), OPEN_EXISTING, BACKUP_SEMANTICS.
    handle = kernel.CreateFileW(str(path), 0x80000000, 3, None, 3, 0x02000000, None)
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        yield
    finally:
        kernel.CloseHandle(handle)



def active_files(f):
    # Retrying setup must not publish a replacement directory of identical bytes
    # or reactivate Whisper under a different revision. File identity catches both.
    files = [*(f.pack / name for name in ALK_FILES), *(f.app / WHISPER / name for name in WHISPER_FILES)]
    return {path: identity(path) for path in files}


def no_enrollment(f):
    demand(not f.db.exists() and not any(f.output.iterdir()) and not f.media_paths(),
           'Model inspection or setup created a library, transcript, or audio file')
    state = Path(f.env['AUDIO_CAPTURE_STATE_DIR'])
    demand(not any((state / 'grants').glob('grant_*')) and not any((state / 'jobs').glob('batch_*')),
           'Model setup created a capture approval or started a transcription job')


def deny_import(f, folder, *, confirmed):
    args = ['local-setup', 'import', folder]
    if confirmed:
        args.append('--confirmed')
    result = f.command(*args, ok=False, timeout=120)
    demand(bool(result.stderr.strip() or result.stdout.strip()), 'Failed import gave no actionable diagnostic')


def offline(f, assets, expected):
    selected = f.copy_assets(assets, f.inputs / 'selected model folder')
    original = {name: signature(selected / name) for name in ALK_FILES}
    demand(original == expected, 'Provide the three unmodified pinned SDK models for the positive control')
    before = f.setup('status')
    shipped = (f.worker.parent / WHISPER).is_dir()
    demand(before['people'] == 'missing', ('Expected a virgin People profile', before))
    check_plan(before, expected, 'ready' if shipped else 'missing', 'missing')
    if shipped:
        demand(before['whisper_origin'] == 'shipped' and Path(before['whisper_dir']).resolve() == f.worker.parent / WHISPER,
               ('Status did not identify verified portable assets', before))
    no_enrollment(f)
    deny_import(f, selected, confirmed=False)
    demand(f.setup('status') == before and not f.pack.exists(), 'Unconfirmed offline import modified model readiness')

    # With all earlier members valid, reject a truncated final member in a virgin
    # profile. A failed install must not publish Cue/Timbre as a partial active set.
    bad = f.inputs / 'corrupt model folder'
    bad.mkdir()
    for name in ALK_FILES:
        shutil.copyfile(selected / name, bad / name)
    focus = bad / 'alkove-focus-1.alk'
    with focus.open('r+b') as out:
        out.truncate(expected[focus.name][0] - 19)
    # Supply the approved Whisper source too so failure isn't caused solely by a missing ZIP.
    if (selected / WHISPER_ZIP).is_file():
        shutil.copyfile(selected / WHISPER_ZIP, bad / WHISPER_ZIP)
    deny_import(f, bad, confirmed=True)
    demand(f.setup('status')['people'] != 'ready' and not any((f.pack / n).exists() for n in ALK_FILES),
           'A rejected input exposed a partly installed active People pack')
    no_enrollment(f)

    ready_on_disk(f, f.setup('import', selected, '--confirmed'), expected)
    installed = active_files(f)
    ready_on_disk(f, f.setup('import', selected, '--confirmed'), expected)
    demand(active_files(f) == installed, 'Repeating a valid import replaced installed files')
    # A readable-looking file with a conflicting writer is unavailable, not
    # corrupt or in need of a download. Open only the disposable installed copy.
    cue = ALK_FILES[0]
    with (f.pack / cue).open('r+b'):
        blocked = f.setup('status')
        demand(blocked['people'] == 'unavailable', blocked)
        check_plan(blocked, expected, 'ready', dict.fromkeys(ALK_FILES, 'ready') | {cue: 'unavailable'})
    demand(active_files(f) == installed, 'Checking an unavailable member changed an installed model')

    # Equal length, wrong SHA: a superficial size check or an unconditional
    # already-installed shortcut must not report this *selected import* as valid.
    shutil.copyfile(selected / focus.name, focus)
    with focus.open('r+b') as out:
        out.seek(97)
        byte = out.read(1)
        out.seek(97)
        out.write(bytes([byte[0] ^ 0x40]))
    deny_import(f, bad, confirmed=True)
    ready_on_disk(f, f.setup('status'), expected)
    demand(active_files(f) == installed, 'Rejected same-size corruption touched the working installation')
    # A different failure: same-size corruption *on disk*. Status must isolate the
    # damaged member without repairing it on browse. Only a confirmed import repairs it.
    member = f.pack / focus.name
    keep = f.pack / 'unrelated-sibling.data'
    keep.write_bytes(b'Unrelated operator file in an otherwise valid pack.\n')
    keep_id, keep_bytes = identity(keep), keep.read_bytes()
    directory_id = f.pack.stat().st_ino
    focus.replace(member)  # Both paths contain private fixture copies.
    damaged = active_files(f)
    status = f.setup('status')
    states = dict.fromkeys(ALK_FILES, 'ready')
    states[focus.name] = 'invalid'
    demand(status['people'] == 'invalid', ('Status hid the damaged installation', status))
    check_plan(status, expected, 'ready', states)
    demand(active_files(f) == damaged and signature(f.pack / focus.name) != expected[focus.name],
           'Merely viewing status repaired or replaced the damaged set')
    # Offer a good replacement for Focus but a bad *different* member. Repair must
    # validate the complete candidate before changing even the recognized bad path.
    shutil.copyfile(selected / focus.name, focus)
    (bad / 'alkove-timbre-1.alk').write_bytes(b'Not the pinned Timbre model')
    deny_import(f, bad, confirmed=True)
    demand(active_files(f) == damaged and signature(member) != expected[focus.name],
           'Partially validated import repaired one member before rejecting the other')
    with pin_directory(f.pack):
        ready_on_disk(f, f.setup('import', selected, '--confirmed'), expected)
        after = active_files(f)
        demand(all(after[p] == stamp for p, stamp in installed.items() if p != member),
               'Repair replaced a healthy sibling instead of only the damaged member')
        # An unsafe entry with a recognized filename is not an invitation to
        # follow or delete it. Both ends of this NTFS junction are generated here.
        from _winapi import CreateJunction
        protected = f.root / 'isolated junction target'
        protected.mkdir()
        witness = protected / 'do-not-replace.data'
        witness.write_bytes(b'untouched disposable target')
        witness_id = identity(witness)
        member.unlink()
        CreateJunction(str(protected), str(member))
        junction_target = os.readlink(member)
        deny_import(f, selected, confirmed=True)
        demand(os.readlink(member) == junction_target and set(protected.iterdir()) == {witness}
               and witness.read_bytes() == b'untouched disposable target' and identity(witness) == witness_id,
               'Import followed, deleted, or replaced the unsafe named target')
        member.rmdir()  # Remove only the test-owned junction, not its target.
        ready_on_disk(f, f.setup('import', selected, '--confirmed'), expected)
        final = active_files(f)
        demand(all(final[p] == stamp for p, stamp in installed.items() if p != member),
               'Filling a missing member changed a healthy installed file')
    demand(f.pack.stat().st_ino == directory_id and identity(keep) == keep_id and keep.read_bytes() == keep_bytes,
           'Repair replaced the active directory or touched an unrelated regular file')
    demand(all(signature(selected / name) == original[name] for name in ALK_FILES), 'Source assets changed on import')
    no_enrollment(f)


def sibling_install(f, donor, expected):
    # Another release is adjacent to this candidate but is not itself active or imported.
    # Both it and the candidate's new profile live entirely inside disposable scratch.
    before = f.setup('status')
    demand(before['people'] == 'missing', before)
    check_plan(before, expected, 'missing', 'missing')
    sibling = f.root / 'earlier portable'
    speech = sibling / WHISPER
    speech.mkdir(parents=True)
    for name in WHISPER_FILES:
        stage_readonly_asset(donor.app / WHISPER / name, speech / name)
    voices = sibling / 'models' / 'alkove-1' / 'v1'
    voices.mkdir(parents=True)
    copies = {'whisper': speech}
    cue, timbre, focus = ALK_FILES
    for name in (cue, timbre):
        stage_readonly_asset(donor.pack / name, voices / name)
        copies[name] = voices / name
    wrong = voices / focus
    with wrong.open('xb') as out:
        out.truncate(expected[focus][0])  # Right filename and size, wrong SHA.
    partial = f.setup('status')
    check_plan(partial, expected, 'missing', 'missing', copies)
    demand(partial['whisper_origin'] is None and partial['whisper_dir'] is None and partial['people'] == 'missing',
           ('A discovered source was presented as an active installation', partial))
    # A stale approval for other filenames must not authorize the outstanding Focus download.
    for permitted in ('none', f'{cue},{timbre}'):
        denied = f.command('local-setup', 'install', '--downloads', permitted, '--confirmed', ok=False)
        message = (denied.stderr + denied.stdout).lower()
        demand(b'download' in message and b'approv' in message, ('Expected an approval failure, not a failed fetch', message))
    demand(f.setup('status') == partial and not (f.app / WHISPER).exists() and not f.pack.exists(),
           'A rejected download scope activated part of the pack')
    wrong.unlink()
    stage_readonly_asset(donor.pack / focus, wrong)
    copies[focus] = wrong
    reusable = f.setup('status')
    check_plan(reusable, expected, 'missing', 'missing', copies)
    denied = f.command('local-setup', 'install', '--downloads', 'none', ok=False)
    demand(b'confirm' in (denied.stderr + denied.stdout).lower() and f.setup('status') == reusable,
           'Even a zero-byte install needs explicit confirmation')
    demand(not f.pack.exists() and not (f.app / WHISPER).exists(), 'Discovery copied models before confirmation')
    ready_on_disk(f, f.setup('install', '--downloads', 'none', '--confirmed'), expected)
    first = active_files(f)
    # Retiring the neighboring release must not break the installed copies.
    sibling.rename(f.inputs / 'retired portable')
    ready_on_disk(f, f.setup('install', '--downloads', 'none', '--confirmed'), expected)
    demand(active_files(f) == first, 'Repeated local-only installation replaced verified files')
    no_enrollment(f)


def online(f, expected):
    status = f.setup('status')
    demand(status['people'] == status['whisper'] == 'missing' and not (f.worker.parent / WHISPER).exists(),
           ('Online proof must not reuse supplied, shipped, or user-installed model files', status))
    check_plan(status, expected, 'missing', 'missing')
    no_enrollment(f)
    result = f.command('local-setup', 'install', ok=False)
    demand((result.stderr or result.stdout) and f.setup('status') == status,
           'Public model download did not require explicit confirmation')
    # The product allows the 170 MB pack at least 64 KiB/s; measured links here ran 0.24–0.49 MB/s.
    ready_on_disk(f, f.setup('install', '--confirmed', timeout=3600), expected)
    first = active_files(f)
    ready_on_disk(f, f.setup('install', '--confirmed', timeout=120), expected)
    demand(active_files(f) == first, 'Repeated public install replaced usable installed revision')
    no_enrollment(f)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    arguments(parser, assets_required=False)
    parser.add_argument('--online', action='store_true', help='Separate empty-profile public download gate (requires network)')
    args = parser.parse_args()
    if args.online and (args.assets or args.whisper_dir):
        parser.error('--online takes no --assets or --whisper-dir; it verifies a genuine empty-profile download')
    if not args.online and not args.assets:
        parser.error('offline is the default; supply --assets DIR or explicitly choose --online')
    with tempfile.TemporaryDirectory(dir=args.scratch, prefix='ac-people-models-') as tmp:
        exe = args.exe.resolve(strict=True)
        f = PrivateRun(exe, Path(tmp) / 'private', args.whisper_dir, portable=not args.online)
        expected = pins()
        if args.online:
            online(f, expected)
        else:
            offline(f, args.assets.resolve(strict=True), expected)
            sibling_install(PrivateRun(exe, Path(tmp) / 'copy-only', portable=False), f, expected)
        # A model in package A cannot satisfy a worker in unrelated package B:
        # exercise actual Whisper recognition, Cue/Timbre retention, and Focus review
        # there after status, idempotence and preservation checks, with no playback.
        f.worker = stage_exes(exe, f.root / 'package B without any portable models', portable=False)
        f.harness.worker = f.worker
        ready_on_disk(f, f.setup('status'), expected)
        probe_ready(f)
        print(json.dumps({'setup': 'public pinned download' if args.online else 'confirmed offline import',
                          'voice_assets': sorted(expected), 'installed_set_reused': True,
                          'sibling_install_without_downloads': not args.online,
                          'private_consumer': 'Whisper + Cue/Timbre + WAV stdout Focus',
                          'real_voice_or_playback': False}))


if __name__ == '__main__':
    main()
