"""Check both public Transcribe entries in a package on a private Windows desktop.

Usage: python test_transcribe_workspace.py audio-capture.exe scratch evidence
The portable executable must have the local English model beside it.
"""
import argparse
from contextlib import contextmanager
import ctypes as c
from ctypes import wintypes as w
import json
from pathlib import Path
import shutil
import time

from tempfile import mkdtemp

from test_archive_ui import ArchiveDesktop
from test_live_ui_latency import (BM_GETCHECK, LIVE_AUDIO_MODE, LIVE_CONSENT, LIVE_OUTPUT, LIVE_SCOPE,
                                  LIVE_STOP, TRANSCRIPT_OPTIONS, WM_CLOSE, private_package, until)
from test_local_mp4 import create_profile


class Workspace(ArchiveDesktop):
    def __init__(self):
        super().__init__()

        for name, result, args in [
            ('GetMenu', w.HMENU, [w.HWND]),
            ('GetWindow', w.HWND, [w.HWND, w.UINT]),
            ('GetClientRect', w.BOOL, [w.HWND, c.POINTER(w.RECT)]),
            ('GetWindowRect', w.BOOL, [w.HWND, c.POINTER(w.RECT)]),
            ('ScreenToClient', w.BOOL, [w.HWND, c.POINTER(w.POINT)]),
            ('SetWindowPos', w.BOOL, [w.HWND, w.HWND, c.c_int, c.c_int, c.c_int, c.c_int, w.UINT]),

        ]:
            self.bind(self.user, name, result, *args)


    def children(self, parent):
        handle = self.user.GetWindow(parent, 5)  # GW_CHILD
        while handle:
            if self.shown(handle):
                yield handle
            handle = self.user.GetWindow(handle, 2)  # GW_HWNDNEXT

    def named(self, parent, caption):
        handles = [h for h in self.children(parent) if self.read_text(h) == caption]
        assert len(handles) == 1, ('Expected one visible control', caption, len(handles))
        return handles[0]

    def click(self, parent, caption):
        handle = self.named(parent, caption)
        assert self.user.IsWindowEnabled(handle), caption
        self.send(handle, 0x00F5)  # BM_CLICK on the real button

    def bounds(self, parent, h):
        r = w.RECT(); self.checked(self.user.GetWindowRect(h,c.byref(r)))
        point = w.POINT(r.left, r.top); self.checked(self.user.ScreenToClient(parent,c.byref(point)))
        return point.x, point.y, r.right-r.left, r.bottom-r.top

    def reader_growth(self, top, preview):
        sizes = []
        for height in (770, 1010):
            self.checked(self.user.SetWindowPos(top, None, 0, 0, 1180, height, 0x0416))
            client = w.RECT(); self.checked(self.user.GetClientRect(top, c.byref(client)))
            box = self.bounds(top, preview)
            for control in (147, 155, 156):  # status and file actions
                hwnd = self.control(top, control)
                if self.shown(hwnd):
                    x, y, width, h = self.bounds(top, hwnd)
                    assert y >= box[1] + box[3] and y+h <= client.bottom
            sizes.append((client.bottom, box[3]))
        assert sizes[1][0] - sizes[0][0] >= 200 and sizes[1][1] - sizes[0][1] >= 190, ('fixed-height transcript preview', sizes)
        return sizes


@contextmanager
def private_root(scratch):
    """Remove the disposable package after the app exits. A just-terminated worker's verified
    model handle can outlive its process by milliseconds; anything longer than 5 s fails."""
    root = Path(mkdtemp(dir=scratch))
    try:
        yield root
    finally:
        for attempt in range(100):
            try:
                shutil.rmtree(root)
                break
            except PermissionError:
                if attempt == 99:
                    raise
                time.sleep(0.05)



def check(exe, scratch, evidence):
    api = Workspace(); result={}
    for launch in ('navigation', 'recordings'):
        with private_root(scratch) as root, api.desktop() as (desktop, desk):
            home=root/'profile'; output,env=create_profile(home)
            for n in ('Desktop','Documents'): (home/n).mkdir()
            env.update(HOME=str(home),TMPDIR=env['TEMP'])
            candidate = private_package(root/'private package', exe, whisper=True)
            with api.process(candidate,desktop,env,root) as proc:
                top=until('private frame',lambda:api.window(desk,proc.pid,'Audio Capture'))
                assert not api.user.GetMenu(top), 'The main window still has a menu bar'
                archive=until('Recordings',lambda:api.archive_page(top)); assert api.shown(archive)
                if launch=='navigation': api.navigate(top,'Transcribe')
                else: api.click(archive,'Go to Transcribe')
                until('Recordings hidden',lambda:not api.shown(archive))
                choose=api.named(top,'Choose apps…'); start=api.named(top,'Start transcription')
                live_mode=api.control(top,LIVE_AUDIO_MODE)
                assert api.shown(live_mode) and api.read_text(live_mode)=='Live audio'
                for caption in ('Saved file','Sources','Keep','Write a live transcript','Save the audio',
                                'Remember people','Transcript preview','Transcription status'):
                    api.named(top,caption)
                until('local model ready',lambda:api.read_text(api.control(top,203)).startswith('Ready.'))
                assert not api.user.IsWindowEnabled(start) and not api.send(api.control(top,LIVE_CONSENT),BM_GETCHECK)
                preview=api.control(top,148); folder=api.control(top,LIVE_OUTPUT)
                assert api.shown(preview) and not api.shown(folder) and 'after you start' in api.read_text(preview)
                assert api.focus(top)==choose and not api.shown(api.control(top,LIVE_STOP))
                boxes={}
                def check_bounds(label, hwnd):
                    rect=w.RECT()
                    api.checked(api.user.GetClientRect(top,c.byref(rect)))
                    x,y,width,height=api.bounds(top,hwnd)
                    boxes[label]=[x,y,width,height]
                    assert 0<=x and 0<=y<rect.bottom and width>0 and height>0 and x+width<=rect.right, (
                        label,boxes,rect.bottom)
                for label,h in [('app',choose),('start',start),('consent',api.control(top,LIVE_CONSENT)),
                                ('scope',api.control(top,LIVE_SCOPE)),('preview',preview)]:
                    check_bounds(label,h)

                growth = api.reader_growth(top, preview)
                api.button(top,TRANSCRIPT_OPTIONS)
                api.named(top,'Transcript output folder')
                assert api.shown(folder) and api.user.IsWindowEnabled(folder)
                check_bounds('folder',folder)
                api.button(top,TRANSCRIPT_OPTIONS)
                assert not api.shown(folder)
                api.navigate(top,'Transcribe');api.named(top,'Choose apps…')
                api.click(top,'Saved file');api.named(top,'Choose file…');api.named(top,'Transcribe a saved file')
                assert not api.shown(choose) and api.focus(top)==api.named(top,'Choose file…')

                api.post(top,0x100,0x71)  # F2: the main message loop routes to Recordings.
                until('F2 opened Recordings',lambda:api.shown(archive))
                api.post(top,0x100,0x70)  # F1 returns to the last Transcribe mode.
                until('F1 returned to Transcribe',lambda:not api.shown(archive))
                api.named(top,'Choose file…')
                api.click(top,'Live audio');api.named(top,'Choose apps…')
                api.click(top,'Saved file');api.named(top,'Choose file…')
                api.one_frame(desk,proc.pid,top)
                assert not any(output.iterdir()) and not list((home/'state/jobs').glob('*'))
                result[launch]={'mode':'Live audio','bounds':boxes,'preview_visible':True,'no_job':True,'mode_retained':True,'client_and_reader_heights':growth}
                api.post(top,WM_CLOSE);until('fixture exit',lambda:api.kernel.WaitForSingleObject(proc.process,0)==0)
    (evidence/'workspace.json').write_text(json.dumps(result,indent=2)+'\n',encoding='utf-8')
    print(json.dumps(result))


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ('exe','scratch','evidence'): parser.add_argument(name,type=Path)
    a=parser.parse_args();a.evidence.mkdir(exist_ok=True,parents=True);check(a.exe.resolve(strict=True),a.scratch,a.evidence)
