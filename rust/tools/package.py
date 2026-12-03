"""Create a Windows ZIP with a dependency inventory and license notices.

Run from the Rust project:
    python tools/package.py --output C:/path/to/audio-capture.zip

This builds the release executables with Cargo's locked, offline dependency set.
Registry source packages must already be available offline. The ZIP includes the
operator guide, example transcription config, and optional local diarization
script. The ZIP uses fixed timestamps, but the executables' bytes depend on
the build.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
TARGET = "x86_64-pc-windows-msvc"
FIXED_TIME = (2020, 1, 1, 0, 0, 0)
BINARIES = ("audio-capture", "archive", "transcribe")
SUPPORT_FILES = ("README.md", "Start Archive Preview.cmd", "config/transcription.example.json", "tools/diarize_local.py")

ALKOVE = pathlib.Path("vendor/alkove")
ALKOVE_VERSION = "0.6.0"
ALKOVE_CRATES = {
    "core": (
        "LICENSE", "NOTICE",
        *(f"{kind}-alkove-{model}-1.txt"
          for model in ("cue", "timbre", "focus") for kind in ("LICENSE", "NOTICE")),
    ),
    "engine": ("LICENSE", "NOTICE"),
}
ALKOVE_NOTICES = {
    f"licenses/alkove-{crate}-{ALKOVE_VERSION}/{name}": ALKOVE / "crates" / crate / name
    for crate, names in ALKOVE_CRATES.items()
    for name in names
}

# These published crates omit a license file. The sibling crates carry the
# upstream text from the same source revision. Check the text before reuse.
CANDLE_LICENSE = (
    "candle-core", "0.11.1", "Apache-2.0",
    "c71d239df91726fc519c6eb72d318ec65820627232b2f796219e87dcf35d0ab4",
    "https://github.com/huggingface/candle/blob/59f8e903ca80a32ea7f8514b39748fc979e69e82/LICENSE-APACHE",
)
LICENSE_FALLBACKS = {
    ("candle-nn", "0.11.1"): CANDLE_LICENSE,
    ("candle-transformers", "0.11.1"): CANDLE_LICENSE,
    ("pulp-wasm-simd-flag", "0.1.1"): (
        "pulp", "0.22.3", "MIT",
        "d64f878c89bd5f1e5ada7e4aad57690b122727cf5229b7b87ea1980c188da1d9",
        "https://github.com/sarah-quinones/pulp/blob/5eb07fd7b68edf0a5e19f71737d315f72a510295/LICENSE",
    ),
}


def cargo(*args):
    return subprocess.check_output(
        ["cargo", *args], cwd=ROOT, text=True, encoding="utf-8"
    )


def archive_entry(archive, name, data):
    info = zipfile.ZipInfo(name, FIXED_TIME)
    info.compress_type = zipfile.ZIP_DEFLATED
    info.external_attr = 0o100644 << 16
    archive.writestr(info, data, compresslevel=9)


def check_binary_profile_path(name, data):
    # Bundled C code can record its own source file name, which is normally the
    # builder's own profile. The builder's path is expected and carries nothing
    # personal; another user's path would publish someone else's folder names.
    builder = os.environ.get("USERPROFILE", "").replace("\\", "/").rstrip("/").lower()
    own = builder.encode("ascii") if builder else b""
    own_wide = builder.encode("utf-16le") if builder else b""
    for encoding, mine in (("ascii", own), ("utf-16le", own_wide)):
        paths = data.lower().replace(b"\\", b"/")
        needle = ":/users/".encode(encoding)
        start = 0
        while True:
            at = paths.find(needle, start)
            if at < 0:
                break
            start = at + 1  # An ASCII and a UTF-16 copy can overlap by a byte.
            # The match starts at the drive colon; the builder's path starts one
            # character earlier, at the drive letter.
            begin = at - 1 if at >= 1 else 0
            if mine and paths[begin:begin + len(mine)] == mine:
                after = begin + len(mine)
                if after >= len(paths) or paths[after:after + 1] in (b"/", b"\x00/"[:1]):
                    continue
            window = data[max(0, at - 80):at + 120]
            text = window.decode(encoding, "replace").replace("\x00", "")
            shown = "".join(char if " " <= char < "\x7f" else "." for char in text)
            raise RuntimeError(
                f"{name} contains another user's profile path, near ...{shown}..."
            )


def source_digest():
    """Identify the local inputs that can change the package."""
    paths = [ROOT / "Cargo.toml", ROOT / "Cargo.lock"]
    paths.extend(ROOT / name for name in SUPPORT_FILES)
    alkove = ROOT / ALKOVE
    paths.extend((alkove / "Cargo.toml", alkove / "UPSTREAM.json",
                  alkove / "crates/core/models.json"))
    paths.extend(ROOT / name for name in ALKOVE_NOTICES.values())
    directories = [ROOT / "src", ROOT / ".cargo"]
    build_scripts = [ROOT / "build.rs"]
    for crate in ALKOVE_CRATES:
        directory = alkove / "crates" / crate
        paths.append(directory / "Cargo.toml")
        directories.append(directory / "src")
        build_scripts.append(directory / "build.rs")
    for directory in directories:
        if directory.is_dir():
            paths.extend(path for path in directory.rglob("*") if path.is_file())
    paths.extend(script for script in build_scripts if script.is_file())
    digest = hashlib.sha256()
    for path in sorted(paths):
        name = path.relative_to(ROOT).as_posix().encode("utf-8")
        data = path.read_bytes()
        digest.update(len(name).to_bytes(8, "little"))
        digest.update(name)
        digest.update(len(data).to_bytes(8, "little"))
        digest.update(data)
    return digest.hexdigest()


def check_portable_flags():
    # Cargo environment flags replace the target configuration. A caller can
    # add remapping flags, but must retain the static runtime selection.
    override = next((os.environ[name] for name in (
        "CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS",
        "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS"
    ) if os.environ.get(name)), None)
    if override and ("+crt-static" not in override or "-crt-static" in override):
        raise RuntimeError("Rust flags override the portable static CRT configuration")
    c_flags = os.environ.get("_CL_", "")
    if c_flags and ("/MT" not in c_flags.upper() or "/MD" in c_flags.upper()):
        raise RuntimeError("_CL_ overrides the portable static CRT configuration")


def build_binaries(package_id):
    check_portable_flags()
    output = cargo("build", "--offline", "--locked", "--release", "--bins",
                   "--target", TARGET, "--message-format=json-render-diagnostics")
    binaries = {}
    for line in output.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError as error:
            raise RuntimeError("Cargo returned invalid build output") from error
        target = message.get("target", {})
        name = target.get("name")
        if (message.get("reason") == "compiler-artifact"
                and message.get("package_id") == package_id
                and "bin" in target.get("kind", [])
                and name in BINARIES and message.get("executable")):
            path = pathlib.Path(message["executable"])
            if path.name.lower() != f"{name}.exe" or not path.is_file():
                raise RuntimeError(f"Cargo returned an invalid executable for {name}")
            binaries[name] = path
    if set(binaries) != set(BINARIES):
        missing = sorted(set(BINARIES) - set(binaries))
        raise RuntimeError(f"Cargo did not build required binaries: {', '.join(missing)}")
    return binaries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    args = parser.parse_args()
    output = args.output.resolve()
    if output.exists():
        parser.error(f"Output already exists: {output}")
    for name in SUPPORT_FILES:
        if not (ROOT / name).is_file():
            parser.error(f"Required file not found: {name}")

    before = source_digest()
    metadata = json.loads(cargo("metadata", "--offline", "--locked", "--format-version",
                                "1", "--filter-platform", TARGET))
    root_package = next(p for p in metadata["packages"] if p["id"] == metadata["resolve"]["root"])
    binaries = build_binaries(root_package["id"])
    tree = cargo("tree", "--offline", "--locked", "--target", TARGET, "-e", "normal",
                 "--prefix", "none", "--format", "{p}")
    selected = set()
    for line in tree.splitlines():
        match = re.match(r"^([^ ]+) v([^ ]+)", line)
        if match:
            selected.add(match.groups())
    packages = sorted(
        (p for p in metadata["packages"]
         if (p["name"], p["version"]) in selected and p["name"] != "audio-capture"),
        key=lambda p: (p["name"], p["version"]),
    )
    if not packages:
        raise RuntimeError("Cargo returned an empty runtime dependency set")
    found = {(p["name"], p["version"]) for p in packages}
    unmatched = selected - found - {(root_package["name"], root_package["version"])}
    if unmatched:
        raise RuntimeError(f"Missing Cargo metadata for: {sorted(unmatched)}")
    package_dirs = {
        (p["name"], p["version"]): pathlib.Path(p["manifest_path"]).parent
        for p in packages
    }

    entries = {}
    index = ["# Runtime dependency inventory", "",
             "Cargo normal dependencies for " + TARGET + ".", "",
             "License expressions come from Cargo package metadata.", "",
             "The optional diarization script uses a separate Python environment and local models.", ""]
    missing = []
    for package in packages:
        name, version = package["name"], package["version"]
        directory = pathlib.Path(package["manifest_path"]).parent
        label = f"{name}-{version}"
        paths = [p for p in directory.iterdir() if p.is_file()
                 and p.name.lower().startswith(("license", "copying", "notice", "copyright"))]
        if package.get("license_file"):
            candidate = directory / package["license_file"]
            if candidate.is_file() and candidate not in paths:
                paths.append(candidate)
        extra = []
        if name == "opusic-sys":
            extra = [directory / "opus" / "COPYING"]
        elif name == "libflac-sys":
            extra = [directory / "flac" / "COPYING.Xiph"]
        paths += extra
        referenced = []
        for path in sorted(set(paths)):
            if not path.is_file():
                missing.append(f"{label}: missing {path.relative_to(directory)}")
                continue
            dest = f"licenses/{label}/{path.relative_to(directory).as_posix()}"
            entries[dest] = path.read_bytes()
            referenced.append(dest)
        source = None
        fallback = LICENSE_FALLBACKS.get((name, version))
        if not referenced and fallback:
            sibling, sibling_version, license_id, digest, source = fallback
            sibling_dir = package_dirs.get((sibling, sibling_version))
            license_path = sibling_dir / "LICENSE" if sibling_dir else None
            if license_path and license_path.is_file():
                license_text = license_path.read_bytes()
                if hashlib.sha256(license_text).hexdigest() == digest:
                    dest = f"licenses/{label}/LICENSE-{license_id}.txt"
                    entries[dest] = license_text
                    referenced.append(dest)
        if not referenced:
            reason = f"verified {license_id} text unavailable" if fallback else "no license text found"
            missing.append(f"{label}: {reason}")
        index.append(f"- {label}: {package.get('license') or 'license not declared'}")
        index.extend(f"  - {path}" for path in referenced)
        if referenced and source:
            index.append(f"    From [{license_id}]({source})")
        if not package.get("license"):
            missing.append(f"{label}: no declared license expression")

    missing.extend(f"missing required notice: {name}"
                   for name in sorted(ALKOVE_NOTICES.keys() - entries.keys()))
    if missing:
        raise RuntimeError("Notice collection incomplete:\n" + "\n".join(missing))

    entries["licenses/DEPENDENCIES.md"] = ("\n".join(index) + "\n").encode("utf-8")
    notice_count = len(entries)
    for name, binary in binaries.items():
        entry = f"{name}.exe"
        data = binary.read_bytes()
        check_binary_profile_path(entry, data)
        entries[entry] = data
    for name in SUPPORT_FILES:
        entries[name] = (ROOT / name).read_bytes()
    if source_digest() != before:
        raise RuntimeError("Build inputs changed while packaging; run the packager again")
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("xb") as destination, zipfile.ZipFile(destination, "w") as archive:
        for name, data in sorted(entries.items()):
            archive_entry(archive, name, data)
    print(f"Created {output}")
    for name in BINARIES:
        digest = hashlib.sha256(entries[f"{name}.exe"]).hexdigest()
        print(f"{name}.exe SHA-256: {digest}")
    print(f"Archive SHA-256: {hashlib.sha256(output.read_bytes()).hexdigest()}")
    print(f"Included {len(packages)} runtime dependency records and {notice_count} notices.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"Packaging failed: {error}", file=sys.stderr)
        sys.exit(1)
