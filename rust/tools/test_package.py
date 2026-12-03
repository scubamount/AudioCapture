import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

from check_package import verify_payload

MODULE = Path(__file__).with_name("package.py")
EXAMPLE_PATH = "config/transcription.example.json"
spec = importlib.util.spec_from_file_location("packager_under_test", MODULE)
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)


class PackagingTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "project"
        (self.root / "src").mkdir(parents=True)
        (self.root / "src/main.rs").write_text("initial", encoding="utf-8")
        (self.root / "Cargo.toml").write_text("package", encoding="utf-8")
        (self.root / "Cargo.lock").write_text("locked", encoding="utf-8")
        (self.root / "README.md").write_text("readme", encoding="utf-8")
        self.launcher = self.root / "Start Archive Preview.cmd"
        self.launcher.write_text("@rem test fixture", encoding="ascii")
        self.adapter = self.root / "tools/diarize_local.py"
        self.adapter.parent.mkdir()
        self.adapter.write_text("# Optional local adapter", encoding="utf-8")
        self.example = self.root / EXAMPLE_PATH
        self.example.parent.mkdir()
        self.example_data = (MODULE.parent.parent / EXAMPLE_PATH).read_bytes()
        self.example.write_bytes(self.example_data)
        self.dep = self.root / "dependency"
        self.dep.mkdir()
        (self.dep / "LICENSE").write_text("license", encoding="utf-8")
        self.output = Path(self.temp.name) / "output.zip"
        self.built = []
        self.change_during_build = None
        self.additional_packages = []
        vendor = self.root / packager.ALKOVE
        vendor.mkdir(parents=True)
        (vendor / "Cargo.toml").write_text("[workspace]", encoding="utf-8")
        (vendor / "UPSTREAM.json").write_text("{}", encoding="utf-8")
        for crate, notices in packager.ALKOVE_CRATES.items():
            directory = vendor / "crates" / crate
            (directory / "src").mkdir(parents=True)
            manifest = directory / "Cargo.toml"
            manifest.write_text("[package]", encoding="utf-8")
            (directory / "src" / "lib.rs").write_text("mod model;", encoding="utf-8")
            for name in notices:
                (directory / name).write_text(f"{crate} {name}", encoding="utf-8")
            self.additional_packages.append({
                "id": crate, "name": f"alkove-{crate}", "version": "0.6.0",
                "manifest_path": str(manifest), "license": "Apache-2.0",
            })
        (vendor / "crates/core/models.json").write_text("{}", encoding="utf-8")
        (vendor / "crates/core/build.rs").write_text("fn main() {}", encoding="utf-8")
        self.patches = [
            patch.object(packager, "ROOT", self.root),
            patch.object(packager, "cargo", self.cargo),
            patch.dict(os.environ, {}, clear=True),
        ]
        for item in self.patches:
            item.start()
            self.addCleanup(item.stop)

    def cargo(self, *args):
        command = args[0]
        if command == "metadata":
            return json.dumps({
                "resolve": {"root": "root-id"},
                "packages": [
                    {"id": "root-id", "name": "audio-capture", "version": "0.1.0"},
                    {"id": "dep-id", "name": "dep", "version": "1.0.0",
                     "manifest_path": str(self.dep / "Cargo.toml"), "license": "MIT"},
                    *self.additional_packages,
                ],
            })
        if command == "tree":
            return "audio-capture v0.1.0\ndep v1.0.0\n" + "".join(
                f"{package['name']} v{package['version']}\n"
                for package in self.additional_packages
            )
        if command != "build":
            raise AssertionError(args)
        self.built.append(args)
        self.assertIn("--offline", args)
        self.assertIn("--locked", args)
        self.assertIn("--release", args)
        self.assertIn("--bins", args)
        messages = []
        for name in packager.BINARIES:
            executable = self.root / f"{name}.exe"
            executable.write_text((self.root / "src/main.rs").read_text(), encoding="utf-8")
            messages.append(json.dumps({
                "reason": "compiler-artifact", "package_id": "root-id",
                "target": {"name": name, "kind": ["bin"]},
                "executable": str(executable),
            }))
        if self.change_during_build is not None:
            self.change_during_build.write_text("changed during build", encoding="utf-8")
        return "\n".join(messages)

    def run_main(self, output=None):
        with patch.object(sys, "argv", ["package.py", "--output", str(output or self.output)]):
            packager.main()

    def test_rebuilds_required_executables_and_archive_is_deterministic(self):
        (self.root / "audio-capture.exe").write_text("stale", encoding="utf-8")
        (self.root / "archive.exe").write_text("stale", encoding="utf-8")
        (self.root / "transcribe.exe").write_text("stale", encoding="utf-8")
        (self.root / "src/main.rs").write_text("updated", encoding="utf-8")
        for excluded in ("model.onnx", "python.exe", "private.opus", "test_package.py"):
            self.adapter.with_name(excluded).write_bytes(b"excluded")
        (self.root / "transcription.json").write_text("private settings", encoding="utf-8")
        self.example.with_name("personal.json").write_text("private settings", encoding="utf-8")
        self.run_main()
        with zipfile.ZipFile(self.output) as archive:
            self.assertEqual(archive.read("audio-capture.exe"), b"updated")
            self.assertEqual(archive.read("archive.exe"), b"updated")
            self.assertEqual(archive.read("transcribe.exe"), b"updated")
            self.assertEqual(archive.read("tools/diarize_local.py"), self.adapter.read_bytes())
            self.assertEqual(archive.read(EXAMPLE_PATH), self.example_data)
            example = json.loads(archive.read(EXAMPLE_PATH))
            self.assertEqual(example["version"], 1)
            self.assertFalse(example["speech_gating"])
            self.assertFalse(example["speaker_labels"])
            self.assertEqual(set(archive.namelist()), {
                "audio-capture.exe", "archive.exe", "transcribe.exe", "README.md", "Start Archive Preview.cmd",
                "tools/diarize_local.py",
                "licenses/DEPENDENCIES.md", "licenses/dep-1.0.0/LICENSE", EXAMPLE_PATH,
                *packager.ALKOVE_NOTICES,
            })
        second = Path(self.temp.name) / "second.zip"
        self.run_main(second)
        self.assertEqual(self.output.read_bytes(), second.read_bytes())
        self.assertEqual(len(self.built), 2)

    def test_verify_payload_rejects_missing_example_and_unlisted_files(self):
        self.run_main()
        with zipfile.ZipFile(self.output) as archive:
            verify_payload(archive, self.root)
            entries = {name: archive.read(name) for name in archive.namelist()}
        focus_notice = "licenses/alkove-core-0.6.0/NOTICE-alkove-focus-1.txt"
        inventory = "licenses/DEPENDENCIES.md"
        without_focus = {name: data for name, data in entries.items() if name != focus_notice}
        without_focus[inventory] = entries[inventory].replace(f"  - {focus_notice}\n".encode(), b"")
        mistakes = (
            {name: data for name, data in entries.items() if name != EXAMPLE_PATH},
            {**entries, "transcription.json": b"private"},
            {**entries, "licenses/dep-1.0.0/private.opus": b"private"},
            {**entries, EXAMPLE_PATH: b"{}"},
            without_focus,  # Removing both the notice and its inventory row must still fail.
            {**entries, focus_notice: b"truncated notice"},
            {**entries, "models/alkove-1/v1/alkove-timbre-1.alk": b"weights"},
        )
        for index, contents in enumerate(mistakes):
            path = self.root / f"unexpected-{index}.zip"
            with zipfile.ZipFile(path, "w") as archive:
                for name, data in contents.items():
                    archive.writestr(name, data)
            with zipfile.ZipFile(path) as archive:
                with self.assertRaises(RuntimeError):
                    verify_payload(archive, self.root)

    def test_verify_payload_checks_the_archived_executable_bytes(self):
        self.run_main()
        with zipfile.ZipFile(self.output) as archive:
            entries = {name: archive.read(name) for name in archive.namelist()}
        for prefix in (b"MZ", b"MZ!"):
            with self.subTest(offset=len(prefix)):
                path = "/".join(("X:", "uSeRs", "someone-else", "codec.c"))
                entries["archive.exe"] = prefix + path.encode("utf-16le")
                saved = self.root / f"readback-{len(prefix)}.zip"
                with zipfile.ZipFile(saved, "x") as archive:
                    for name, data in entries.items():
                        archive.writestr(name, data)
                with zipfile.ZipFile(saved) as archive:
                    with self.assertRaisesRegex(RuntimeError, "archive.exe.*profile path"):
                        verify_payload(archive, self.root)

    def test_fallback_notice_requires_the_verified_sibling_text(self):
        bare = self.root / "bare-crate"
        bare.mkdir()
        self.additional_packages.append({
            "id": "bare-id", "name": "bare", "version": "1.0.0",
            "manifest_path": str(bare / "Cargo.toml"), "license": "MIT",
        })
        data = (self.dep / "LICENSE").read_bytes()
        upstream = "https://example.invalid/bare/LICENSE"
        fallback = {
            ("bare", "1.0.0"): ("dep", "1.0.0", "MIT", hashlib.sha256(data).hexdigest(), upstream),
        }
        with patch.object(packager, "LICENSE_FALLBACKS", fallback):
            self.run_main()
            with zipfile.ZipFile(self.output) as archive:
                verify_payload(archive, self.root)
                self.assertEqual(archive.read("licenses/bare-1.0.0/LICENSE-MIT.txt"), data)
                self.assertIn(upstream.encode(), archive.read("licenses/DEPENDENCIES.md"))
            (self.dep / "LICENSE").write_bytes(b"modified")
            second = self.root / "second.zip"
            with self.assertRaisesRegex(RuntimeError, "verified MIT text unavailable"):
                self.run_main(second)
            self.assertFalse(second.exists())

    def test_rejects_profile_paths_in_packaged_executables(self):
        for name in packager.BINARIES:
            for encoding in ("ascii", "utf-16le"):
                with self.subTest(binary=name, encoding=encoding):
                    root = "X:" + "\\" + "Users" + "\\" + "someone-else" + "\\"
                    path = root + "library.c"
                    output = self.output.with_name(f"{name}-{encoding}.zip")
                    inputs = {bin_name: self.root / f"{bin_name}-{encoding}.exe" for bin_name in packager.BINARIES}
                    for bin_name, exe in inputs.items():
                        exe.write_bytes(b"MZ!" + (path.encode(encoding) if bin_name == name else b"neutral"))
                    with patch.object(packager, "build_binaries", return_value=inputs):
                        with self.assertRaisesRegex(RuntimeError, "profile path"):
                            self.run_main(output)
                    self.assertFalse(output.exists())

    def test_accepts_the_builders_own_profile_in_a_packaged_executable(self):
        own = os.environ.get("USERPROFILE") or "C:\\Users\\runner"
        path = own.replace("\\", "/") + "/.cargo/registry/opus.c"
        with patch.dict(os.environ, {"USERPROFILE": own}):
            packager.check_binary_profile_path("audio-capture.exe", b"MZ!" + path.encode())

    def test_rejects_source_change_during_build(self):
        for name in ("src/main.rs", "vendor/alkove/crates/engine/src/lib.rs",
                     "vendor/alkove/crates/core/models.json", "vendor/alkove/crates/core/build.rs"):
            with self.subTest(name=name):
                self.change_during_build = self.root / name
                with self.assertRaisesRegex(RuntimeError, "changed while packaging"):
                    self.run_main()
                self.assertFalse(self.output.exists())

    def test_rejects_adapter_change_during_build(self):
        self.change_during_build = self.adapter
        with self.assertRaisesRegex(RuntimeError, "changed while packaging"):
            self.run_main()
        self.assertFalse(self.output.exists())

    def test_rejects_example_change_during_build(self):
        self.change_during_build = self.example
        with self.assertRaisesRegex(RuntimeError, "changed while packaging"):
            self.run_main()
        self.assertFalse(self.output.exists())

    def test_missing_adapter_fails_before_build(self):
        self.adapter.unlink()
        with self.assertRaises(SystemExit):
            self.run_main()
        self.assertFalse(self.output.exists())
        self.assertEqual(self.built, [])

    def test_existing_output_is_not_replaced(self):
        self.output.write_bytes(b"previous")
        with self.assertRaises(SystemExit):
            self.run_main()
        self.assertEqual(self.output.read_bytes(), b"previous")
        self.assertEqual(self.built, [])

    def test_rejects_nonportable_override(self):
        with patch.dict(os.environ, {"RUSTFLAGS": "-C debuginfo=0"}):
            with self.assertRaisesRegex(RuntimeError, "static CRT"):
                self.run_main()
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
