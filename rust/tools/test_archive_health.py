"""Test archive health projection and native selected-row accessibility."""

import argparse
from contextlib import closing
import ctypes as c
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import uuid


ARCHIVE_LIST_ID = 9060
ARCHIVE_HEALTH_ID = 9061
LB_ADDSTRING = 0x0180
LB_GETCOUNT = 0x018B
LB_GETCURSEL = 0x0188
LB_GETITEMRECT = 0x0198
LB_GETTEXT = 0x0189
WM_KEYDOWN = 0x0100
WM_KEYUP = 0x0101
WM_LBUTTONDOWN = 0x0201
WM_LBUTTONUP = 0x0202
WM_CLOSE = 0x0010
WM_GETTEXT = 0x000D
VK_DOWN = 0x28
MK_LBUTTON = 0x0001
WS_TABSTOP = 0x00010000
OBJID_CLIENT = 0xFFFFFFFC
VT_I4 = 3
ROLE_SYSTEM_LISTITEM = 0x22
STATE_SYSTEM_SELECTED = 0x00000002
STATE_SYSTEM_FOCUSED = 0x00000004
STATE_SYSTEM_FOCUSABLE = 0x00100000


def run_projection_tests():
    rust_root = Path(__file__).resolve().parents[1]
    module = rust_root / "src" / "archive_window" / "health.rs"
    scratch = Path(os.environ.get("TMPDIR") or tempfile.gettempdir())
    scratch.mkdir(parents=True, exist_ok=True)
    test_source = f"""
#[path = {json.dumps(str(module))}]
mod health;

use health::{{project, CoverageInput, SourceInput}};

#[test]
fn selected_partial_keeps_health_count_duration_and_failed_source() {{
    let projection = project(
        "partial",
        Some(vec![
            SourceInput {{ id: "process".into(), name: "Microsoft Teams".into() }},
            SourceInput {{ id: "system".into(), name: "Fixture microphone".into() }},
        ]),
        Some(vec![
            CoverageInput {{ source_id: "process".into(), state: "complete".into(), error: None }},
            CoverageInput {{ source_id: "system".into(), state: "failed".into(), error: Some("synthetic device loss".into()) }},
        ]),
    );
    assert_eq!(projection.state_label(), "Partial");
    assert_eq!(projection.coverage_label(), "1 of 2 sources complete");
    let row = projection.row_text("Partial health fixture", "1m 00s");
    assert!(row.contains("Partial"), "{{row}} ");
    assert!(row.contains("Partial health fixture"), "{{row}} ");
    assert!(row.contains("1 of 2 sources complete"), "{{row}} ");
    assert!(row.contains("1m 00s"), "{{row}} ");
    let detail = projection.source_detail_text();
    assert!(detail.contains("Fixture microphone — Failed: synthetic device loss"), "{{detail}} ");
}}

#[test]
fn missing_coverage_row_is_unknown_and_not_counted_complete() {{
    let projection = project(
        "partial",
        Some(vec![
            SourceInput {{ id: "process".into(), name: "Microsoft Teams".into() }},
            SourceInput {{ id: "system".into(), name: "Fixture microphone".into() }},
        ]),
        Some(vec![CoverageInput {{ source_id: "process".into(), state: "complete".into(), error: None }}]),
    );
    assert_eq!(projection.coverage_label(), "1 of 2 sources complete");
    assert!(projection.source_detail_text().contains("Fixture microphone — Coverage unknown (no coverage record)"));
}}

#[test]
fn failed_health_reads_are_unavailable_not_zero_of_zero() {{
    let projection = project("complete", None, None);
    assert_eq!(projection.coverage_label(), "Source coverage unavailable");
    assert!(!projection.row_text("Unknown fixture", "5m 00s").contains("0 of 0"));
    assert!(projection.source_detail_text().contains("Source details unavailable"));

    let coverage_unavailable = project(
        "partial",
        Some(vec![SourceInput {{ id: "process".into(), name: "Microsoft Teams".into() }}]),
        None,
    );
    assert_eq!(coverage_unavailable.coverage_label(), "Source coverage unavailable (1 known source)");
    assert!(coverage_unavailable.source_detail_text().contains("Microsoft Teams — Coverage unavailable"));

    let no_sources = project("complete", Some(vec![]), Some(vec![]));
    assert_eq!(no_sources.coverage_label(), "No sources recorded");
    assert!(!no_sources.row_text("Empty fixture", "0m 00s").contains("0 of 0"));
}}
"""
    with tempfile.TemporaryDirectory(prefix="archive-health-rust-", dir=scratch) as tmp:
        harness = Path(tmp) / "health_projection_tests.rs"
        binary = Path(tmp) / "health_projection_tests"
        harness.write_text(test_source, encoding="utf-8")
        build = subprocess.run(
            ["rustc", "--edition=2024", "--test", str(harness), "-o", str(binary)],
            capture_output=True,
            text=True,
            timeout=60,
        )
        if build.returncode:
            raise AssertionError(f"Focused Rust health tests did not compile:\n{build.stderr}")
        tests = subprocess.run([str(binary)], capture_output=True, text=True, timeout=30)
        print(tests.stdout, end="")
        if tests.returncode:
            raise AssertionError(f"Focused Rust health projection tests failed:\n{tests.stderr}")
    print("Archive health projection: 3 focused Rust tests passed.")


class Guid(c.Structure):
    _fields_ = [
        ("data1", c.c_uint32),
        ("data2", c.c_uint16),
        ("data3", c.c_uint16),
        ("data4", c.c_ubyte * 8),
    ]


class VariantValue(c.Union):
    _fields_ = [("lval", c.c_long), ("pointer", c.c_void_p), ("wide", c.c_uint64)]


class Variant(c.Structure):
    _anonymous_ = ("value",)
    _fields_ = [
        ("vt", c.c_ushort),
        ("reserved1", c.c_ushort),
        ("reserved2", c.c_ushort),
        ("reserved3", c.c_ushort),
        ("value", VariantValue),
    ]


class AccessibleList:
    IID_IAccessible = Guid.from_buffer_copy(
        uuid.UUID("618736e0-3c3d-11cf-810c-00aa00389b71").bytes_le
    )

    def __init__(self, hwnd):
        self.oleacc = c.WinDLL("oleacc")
        self.oleaut = c.WinDLL("oleaut32")
        self.ole32 = c.WinDLL("ole32")
        self.ole32.CoInitializeEx.argtypes = [c.c_void_p, w.DWORD]
        self.ole32.CoInitializeEx.restype = c.c_long
        self.ole32.CoUninitialize.argtypes = []
        self.ole32.CoUninitialize.restype = None
        com_result = self.ole32.CoInitializeEx(None, 2)
        self._com_initialized = com_result in (0, 1)
        if not self._com_initialized and com_result & 0xFFFFFFFF != 0x80010106:
            raise OSError(f"CoInitializeEx failed: 0x{com_result & 0xFFFFFFFF:08x}")
        self.oleacc.AccessibleObjectFromWindow.argtypes = [
            w.HWND, w.DWORD, c.POINTER(Guid), c.POINTER(c.c_void_p),
        ]
        self.oleacc.AccessibleObjectFromWindow.restype = c.c_long
        self.oleaut.SysStringLen.argtypes = [c.c_void_p]
        self.oleaut.SysStringLen.restype = w.UINT
        self.oleaut.SysFreeString.argtypes = [c.c_void_p]
        self.oleaut.SysFreeString.restype = None
        self.pointer = c.c_void_p()
        result = self.oleacc.AccessibleObjectFromWindow(
            hwnd, OBJID_CLIENT, c.byref(self.IID_IAccessible), c.byref(self.pointer),
        )
        if result != 0 or not self.pointer:
            if self._com_initialized:
                self.ole32.CoUninitialize()
            raise AssertionError(
                f"AccessibleObjectFromWindow failed: 0x{result & 0xFFFFFFFF:08x}"
            )
        self.vtable = c.cast(
            self.pointer, c.POINTER(c.POINTER(c.c_void_p)),
        ).contents

    def _child_variant(self, child):
        value = Variant()
        value.vt = VT_I4
        value.lval = child
        return value

    def _variant_int(self, value):
        assert value.vt == VT_I4, f"Expected integer accessibility value, got VARIANT type {value.vt}"
        return value.lval

    def child_count(self):
        function = c.WINFUNCTYPE(c.c_long, c.c_void_p, c.POINTER(c.c_long))(self.vtable[8])
        count = c.c_long()
        result = function(self.pointer, c.byref(count))
        assert result == 0, f"IAccessible::get_accChildCount failed: 0x{result & 0xFFFFFFFF:08x}"
        return count.value

    def item(self, index):
        child = self._child_variant(index + 1)
        name_pointer = c.c_void_p()
        name_fn = c.WINFUNCTYPE(
            c.c_long, c.c_void_p, c.POINTER(Variant), c.POINTER(c.c_void_p),
        )(self.vtable[10])
        role_fn = c.WINFUNCTYPE(
            c.c_long, c.c_void_p, c.POINTER(Variant), c.POINTER(Variant),
        )(self.vtable[13])
        state_fn = c.WINFUNCTYPE(
            c.c_long, c.c_void_p, c.POINTER(Variant), c.POINTER(Variant),
        )(self.vtable[14])
        name_result = name_fn(self.pointer, c.byref(child), c.byref(name_pointer))
        assert name_result == 0 and name_pointer, f"IAccessible::get_accName failed: 0x{name_result & 0xFFFFFFFF:08x}"
        try:
            name = c.wstring_at(name_pointer, self.oleaut.SysStringLen(name_pointer))
        finally:
            self.oleaut.SysFreeString(name_pointer)
        role, state = Variant(), Variant()
        role_result = role_fn(self.pointer, c.byref(child), c.byref(role))
        state_result = state_fn(self.pointer, c.byref(child), c.byref(state))
        assert role_result == 0 and state_result == 0, "IAccessible role/state query failed"
        return name, self._variant_int(role), self._variant_int(state)

    def close(self):
        release = c.WINFUNCTYPE(c.c_ulong, c.c_void_p)(self.vtable[2])
        release(self.pointer)
        self.pointer = None
        if self._com_initialized:
            self.ole32.CoUninitialize()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def prepare_partial_fixture(database):
    with closing(sqlite3.connect(database)) as connection:
        (window_id,), = connection.execute("SELECT DISTINCT window_id FROM note_sources").fetchall()
        sources = dict(connection.execute(
            "SELECT display_name,id FROM sources WHERE window_id=?", (window_id,),
        ))
        assert "Microsoft Teams" in sources and "System audio" in sources, sources
        microphone_id = sources["System audio"]
        connection.execute(
            "UPDATE windows SET title=?,state='partial',started_at=?,ended_at=?,updated_at=? WHERE id=?",
            ("Partial health fixture", 2_000_000_000_000, 2_000_000_060_000, 2_000_000_060_000, window_id),
        )
        changed = connection.execute("UPDATE recording_topic_state SET title_source='user' WHERE window_id=?", (window_id,))
        assert changed.rowcount == 1
        connection.execute(
            "UPDATE sources SET display_name=?,state='failed',ended_at=? WHERE window_id=? AND id=?",
            ("Fixture microphone", 2_000_000_060_000, window_id, microphone_id),
        )
        connection.execute(
            "UPDATE coverage SET state='failed',started_at=COALESCE(started_at,?),ended_at=?,gap_ms=1000,error=? WHERE window_id=? AND source_id=?",
            (2_000_000_000_000, 2_000_000_060_000, "synthetic device loss", window_id, microphone_id),
        )
        connection.commit()


def list_item(api, control, index):
    value = c.create_unicode_buffer(4096)
    api.send(control, LB_GETTEXT, index, c.addressof(value))
    return value.value


def selected_accessible_item(control, index):
    with AccessibleList(control) as accessible:
        assert accessible.child_count() >= index + 1
        item = accessible.item(index)
    name, role, state = item
    assert role == ROLE_SYSTEM_LISTITEM, f"Unexpected native accessible role: 0x{role:x}"
    return name, state


def click_list_item(api, control, index):
    rect = w.RECT()
    assert api.send(control, LB_GETITEMRECT, index, c.addressof(rect)) != -1
    assert rect.right > rect.left and rect.bottom > rect.top
    x = (rect.left + rect.right) // 2
    y = (rect.top + rect.bottom) // 2
    point = (y << 16) | (x & 0xFFFF)
    api.post(control, WM_LBUTTONDOWN, MK_LBUTTON, point)
    api.post(control, WM_LBUTTONUP, 0, point)


def run_native_test(recorder):
    if sys.platform != "win32":
        raise RuntimeError("The private-desktop selection test requires Windows.")
    from test_archive_ui import ArchiveDesktop
    from test_live_ui_latency import until
    from test_local_mp4 import create_profile

    class HealthDesktop(ArchiveDesktop):
        def class_name(self, hwnd):
            name = c.create_unicode_buffer(64)
            self.user.GetClassNameW(hwnd, name, len(name))
            return name.value

    recorder = recorder.resolve(strict=True)
    archive_exe = recorder.with_name("archive.exe")
    assert archive_exe.is_file(), "Keep audio-capture.exe beside archive.exe"
    fixture = Path(tempfile.mkdtemp(prefix="ac-archive-health-", dir=os.environ.get("TEMP")))
    profile_root = fixture / "profile"
    _, env = create_profile(profile_root)
    database = profile_root / "archive.db"
    env["AUDIO_CAPTURE_ARCHIVE"] = str(database)
    subprocess.run(
        [str(archive_exe), "seed"], env=env, cwd=fixture,
        capture_output=True, text=True, timeout=30, check=True,
    )
    prepare_partial_fixture(database)

    api = HealthDesktop()
    api.bind(api.user, "GetForegroundWindow", w.HWND)
    with api.desktop() as (desktop, desk):
        with api.process(recorder, desktop, env, fixture) as process:
            app = until("recorder window", lambda: api.window(desk, process.pid, "Audio Capture"))
            archive = until("Archive child", lambda: api.archive_page(app))
            rows = api.control(archive, ARCHIVE_LIST_ID)
            detail = api.control(archive, ARCHIVE_HEALTH_ID)
            assert api.class_name(rows) == "ListBox", api.class_name(rows)
            assert api.shown(archive) and api.shown(rows), "Archive selection list is not visible"
            assert api.shown(detail), "Selected recording health detail is not visible"
            assert api.user.GetWindowLongPtrW(rows, -16) & WS_TABSTOP, "Archive selection list is not keyboard reachable"
            assert api.send(rows, LB_GETCOUNT) == 3

            labels = [list_item(api, rows, index) for index in range(api.send(rows, LB_GETCOUNT))]
            partial_index = next(index for index, text in enumerate(labels) if "Partial health fixture" in text)
            row = labels[partial_index]
            assert "Partial" in row and "1 of 2 sources complete" in row and "1m 00s" in row, row
            selected = api.send(rows, LB_GETCURSEL)
            assert selected == partial_index, f"Paint/accessibility selection did not bind fixture: {selected}"
            name, state = selected_accessible_item(rows, partial_index)
            assert "Partial health fixture" in name and "Partial" in name and "1 of 2 sources complete" in name and "1m 00s" in name, name
            assert state & STATE_SYSTEM_SELECTED, f"MSAA did not expose selected row state: 0x{state:x}"
            detail_text = api.read_text(detail)
            assert detail_text.startswith("Partial · 1 of 2 sources complete"), detail_text
            assert "Fixture microphone" in detail_text and "Failed" in detail_text and "synthetic device loss" in detail_text, detail_text

            click_list_item(api, rows, partial_index)
            until("list receives thread-local keyboard focus", lambda: api.focus(archive) == rows)
            _, focused_state = selected_accessible_item(rows, partial_index)
            assert focused_state & STATE_SYSTEM_FOCUSABLE and focused_state & STATE_SYSTEM_SELECTED
            # WS_VISIBLE propagates within an inactive desktop too. Query the private
            # desktop handle itself; never switch desktops or activate the recorder.
            receives_input = w.BOOL()
            api.checked(api.user.GetUserObjectInformationW(
                desk, 6, c.byref(receives_input), c.sizeof(receives_input), None,  # UOI_IO
            ))
            if receives_input.value and api.user.GetForegroundWindow() == app:
                assert focused_state & STATE_SYSTEM_FOCUSED, f"Native list focus not exposed: 0x{focused_state:x}"
            else:
                print("Recorder is not the foreground window on the input desktop; verified app-thread focus and MSAA selection.")
            api.send(rows, WM_KEYDOWN, VK_DOWN, 0)
            api.send(rows, WM_KEYUP, VK_DOWN, 0)
            next_index = until(
                "native list keyboard selection",
                lambda: api.send(rows, LB_GETCURSEL) if api.send(rows, LB_GETCURSEL) != partial_index else None,
            )
            next_name, next_state = selected_accessible_item(rows, next_index)
            assert next_state & STATE_SYSTEM_SELECTED and "Partial health fixture" not in next_name, (next_name, next_state)
            expected_state = next_name.split(";", 2)[1].strip()
            next_detail = until(
                "detail follows keyboard-selected accessible row",
                lambda: api.read_text(detail)
                if api.read_text(detail).startswith(expected_state)
                else None,
            )
            assert "Fixture microphone" not in next_detail, next_detail

            api.send(rows, WM_KEYDOWN, 0x26, 0)
            api.send(rows, WM_KEYUP, 0x26, 0)
            until(
                "keyboard reselects the partial row",
                lambda: api.send(rows, LB_GETCURSEL) == partial_index,
            )
            keyboard_name, keyboard_state = selected_accessible_item(rows, partial_index)
            keyboard_detail = api.read_text(detail)
            assert keyboard_state & STATE_SYSTEM_SELECTED and "Partial health fixture" in keyboard_name
            assert "Partial · 1 of 2 sources complete" in keyboard_detail
            assert "Fixture microphone" in keyboard_detail and "synthetic device loss" in keyboard_detail

            click_list_item(api, rows, next_index)
            until("native mouse selects another recording", lambda: api.send(rows, LB_GETCURSEL) == next_index)
            click_list_item(api, rows, partial_index)
            until("native mouse selection returns to partial fixture", lambda: (
                api.send(rows, LB_GETCURSEL) == partial_index
                and api.read_text(detail) == keyboard_detail
            ))
            mouse_name, mouse_state = selected_accessible_item(rows, partial_index)
            assert mouse_state & STATE_SYSTEM_SELECTED and "Partial health fixture" in mouse_name
            query = api.control(archive, 9001)
            api.post(query, WM_LBUTTONDOWN, MK_LBUTTON, 0x20002)
            api.post(query, WM_LBUTTONUP, 0, 0x20002)
            until("query receives keyboard focus", lambda: api.focus(archive) == query)
            _, unfocused_state = selected_accessible_item(rows, partial_index)
            assert unfocused_state & STATE_SYSTEM_SELECTED, f"Selection was lost on focus change: 0x{unfocused_state:x}"
            assert not unfocused_state & STATE_SYSTEM_FOCUSED, f"Focus was conflated with selection: 0x{unfocused_state:x}"
            api.post(app, WM_CLOSE)
            until("root application closes", lambda: not api.window(desk, process.pid, "Audio Capture"))
    print("Private desktop: mouse and keyboard selection, MSAA list-item role/state/name, Partial coverage, duration, and failed-source detail passed; no audio opened.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recorder", nargs="?", type=Path, help="Extracted audio-capture.exe")
    parser.add_argument("--unit-only", action="store_true", help="Run portable projection tests only")
    args = parser.parse_args()
    run_projection_tests()
    if args.unit_only:
        return
    if not args.recorder:
        parser.error("Supply the path to audio-capture.exe or use --unit-only")
    run_native_test(args.recorder)


if __name__ == "__main__":
    main()
