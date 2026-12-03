//! Verify and stage the pinned local speech and People model packs before activating them.

mod package;
mod plan;
pub(super) use package::{
    PACK_BYTES, PACK_HOST, PACK_PATH, PACK_SHA256, download_url, install_zip,
};
pub(super) use plan::{DOWNLOADS, Need, SetupPlan};

use audio_capture::voice_models::{self, PACK_ASSETS};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptHashData,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

pub(super) const MODEL_NAME: &str = "base.en";
pub(super) const MODEL_FORMAT: &str = "Whisper Safetensors";
pub(super) const MODEL_LICENSE: &str = "Apache-2.0";
pub(super) const REVISION: &str = "911407f4214e0e1d82085af863093ec0b66f9cd6";
pub(super) const MODEL_SOURCE: &str =
    "https://huggingface.co/openai/whisper-base.en/tree/911407f4214e0e1d82085af863093ec0b66f9cd6";
pub(super) const WEIGHTS_SHA256: &str =
    "d4dd5542fd6a1d35639e21384238f3bfe6c557c849d392b5905d33ee29e71db5";
pub(super) const WHISPER_ZIP_FILENAME: &str = "AudioCapture-Whisper-base.en-model.zip";
const VERIFY_BLOCK_SIZE: usize = 256 * 1024;

struct Asset {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const WHISPER_ZIP: Asset = Asset {
    name: WHISPER_ZIP_FILENAME,
    bytes: PACK_BYTES,
    sha256: PACK_SHA256,
};

const ASSETS: [Asset; 3] = [
    Asset {
        name: "config.json",
        bytes: 1_937,
        sha256: "160c1df40a60d4ef5a6014d536fd845c33aabfd1f318458ac7f87cfe91ebbe76",
    },
    Asset {
        name: "tokenizer.json",
        bytes: 2_405_679,
        sha256: "5eb60cec1e77aeeb6869a2bb5a8e01a84c3fe5d072d75369343021fe6f5310d0",
    },
    Asset {
        name: "model.safetensors",
        bytes: 290_401_888,
        sha256: WEIGHTS_SHA256,
    },
];

fn model_root() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("LOCALAPPDATA must name an absolute directory")?;
    Ok(base
        .join("AudioCaptureRust")
        .join("models")
        .join("whisper-base.en"))
}

fn reparse(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn model_directories(root: &Path) -> [&Path; 3] {
    let models = root.parent().expect("models directory");
    let app = models.parent().expect("application directory");
    [app, models, root]
}

fn ensure_directory(path: &Path) -> io::Result<File> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err),
    }
    hold_directory(path)
}

fn create_model_root(root: &Path) -> io::Result<[File; 3]> {
    // Keep each app-owned ancestor open before creating or using its child.
    let [app, models, root] = model_directories(root);
    Ok([
        ensure_directory(app)?,
        ensure_directory(models)?,
        ensure_directory(root)?,
    ])
}

fn hold_directory(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        // MoveFileExW needs write sharing on the destination's parent to add a
        // child name. Deny delete sharing to keep the validated directory pinned.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || reparse(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected an ordinary model directory, not a reparse point",
        ));
    }
    Ok(dir)
}

fn open_model_file(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
        )
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || reparse(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected an ordinary model file, not a reparse point",
        ));
    }
    Ok((file, meta.len()))
}

fn open_asset(dir: &Path, asset: &Asset) -> io::Result<File> {
    let (file, bytes) = open_model_file(&dir.join(asset.name))?;
    if bytes != asset.bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Expected {} bytes, found {bytes}", asset.bytes),
        ));
    }
    Ok(file)
}

fn read_asset(dir: &Path, asset: &Asset) -> Result<File, String> {
    open_asset(dir, asset).map_err(|err| format!("Cannot open {}: {err}", asset.name))
}

struct Sha256(BCRYPT_HASH_HANDLE);

impl Sha256 {
    fn new() -> io::Result<Self> {
        let mut handle = null_mut();
        // Windows owns the hash object when the caller supplies an empty object buffer.
        let status = unsafe {
            BCryptCreateHash(
                BCRYPT_SHA256_ALG_HANDLE,
                &mut handle,
                null_mut(),
                0,
                null(),
                0,
                0,
            )
        };
        Self::status(status)?;
        Ok(Self(handle))
    }

    fn status(status: i32) -> io::Result<()> {
        if status < 0 {
            Err(io::Error::other(format!(
                "Windows SHA-256 error {status:#x}"
            )))
        } else {
            Ok(())
        }
    }

    fn update(&mut self, data: &[u8]) -> io::Result<()> {
        let bytes = u32::try_from(data.len())
            .map_err(|_| io::Error::other("SHA-256 block is too large"))?;
        Self::status(unsafe { BCryptHashData(self.0, data.as_ptr(), bytes, 0) })
    }

    fn finish(self) -> io::Result<[u8; 32]> {
        let mut digest = [0_u8; 32];
        Self::status(unsafe {
            BCryptFinishHash(self.0, digest.as_mut_ptr(), digest.len() as u32, 0)
        })?;
        Ok(digest)
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        unsafe { BCryptDestroyHash(self.0) };
    }
}

struct VerifiedWriter<'a, W> {
    asset: &'a Asset,
    output: W,
    hash: Sha256,
    written: u64,
}

impl<'a, W: Write> VerifiedWriter<'a, W> {
    fn new(asset: &'a Asset, output: W) -> io::Result<Self> {
        Ok(Self {
            asset,
            output,
            hash: Sha256::new()?,
            written: 0,
        })
    }

    fn finish(self) -> io::Result<()> {
        if self.written != self.asset.bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected model length",
            ));
        }
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let calculated = self
            .hash
            .finish()?
            .into_iter()
            .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 0xf)]]);
        if !calculated.eq(self.asset.sha256.bytes()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SHA-256 verification failed",
            ));
        }
        Ok(())
    }
}

impl<W: Write> Write for VerifiedWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self.written + data.len() as u64;
        if next > self.asset.bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected model length",
            ));
        }
        self.output.write_all(data)?;
        self.hash.update(data)?;
        self.written = next;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn copy_verified(
    mut input: impl Read,
    output: impl Write,
    asset: &Asset,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut writer = VerifiedWriter::new(asset, output)?;
    loop {
        let bytes = input.read(buffer)?;
        if bytes == 0 {
            return writer.finish();
        }
        writer.write_all(&buffer[..bytes])?;
    }
}

fn verify_and_copy(
    input: impl Read,
    output: impl Write,
    asset: &Asset,
    buffer: &mut [u8],
) -> Result<(), String> {
    copy_verified(input, output, asset, buffer)
        .map_err(|err| format!("Cannot verify {}: {err}", asset.name))
}

#[derive(Clone, Copy)]
pub(super) enum WhisperOrigin {
    Installed,
    Shipped,
}

impl WhisperOrigin {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Shipped => "shipped",
        }
    }
}

pub(super) struct WhisperFailure {
    pub(super) status: &'static str,
    pub(super) message: String,
}

impl WhisperFailure {
    fn io(err: io::Error, item: &str, when_missing: &'static str) -> Self {
        let status = match err.kind() {
            io::ErrorKind::NotFound => when_missing,
            io::ErrorKind::InvalidData | io::ErrorKind::NotADirectory => "invalid",
            _ => "unavailable",
        };
        Self {
            status,
            message: format!("Cannot verify Whisper {item}: {err}"),
        }
    }

    fn unavailable(message: String) -> Self {
        Self {
            status: "unavailable",
            message,
        }
    }
}

/// Keep the pack open while inference opens and reads the verified assets.
pub(super) struct VerifiedPack {
    path: PathBuf,
    origin: WhisperOrigin,
    _files: Vec<File>,
}

impl VerifiedPack {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn origin(&self) -> WhisperOrigin {
        self.origin
    }

    fn open(
        root: &Path,
        origin: WhisperOrigin,
        verify_hashes: bool,
    ) -> Result<Self, WhisperFailure> {
        let path = root.join(REVISION);
        let [app, models, root] = model_directories(root);
        let mut files = Vec::with_capacity(4 + ASSETS.len());
        for dir in [app, models, root, &path] {
            files.push(
                hold_directory(dir)
                    .map_err(|err| WhisperFailure::io(err, "model directory", "missing"))?,
            );
        }
        let mut buffer = verify_hashes.then(|| vec![0; VERIFY_BLOCK_SIZE]);
        for asset in &ASSETS {
            let file = open_asset(&path, asset)
                .map_err(|err| WhisperFailure::io(err, asset.name, "invalid"))?;
            if let Some(buffer) = &mut buffer {
                copy_verified(&file, io::sink(), asset, buffer)
                    .map_err(|err| WhisperFailure::io(err, asset.name, "invalid"))?;
            }
            files.push(file);
        }
        Ok(Self {
            path,
            origin,
            _files: files,
        })
    }
}

// Imports always target the user profile. A portable distribution can carry
// the same read-only assets beside the worker. Never resolve them from the CWD.
fn shipped_root() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe
        .parent()
        .ok_or("Cannot locate the shipped Whisper model directory")?;
    Ok(dir.join("models").join("whisper-base.en"))
}

fn find_whisper(verify_hashes: bool) -> Result<VerifiedPack, WhisperFailure> {
    let open = |root: Result<PathBuf, String>, origin| {
        let root = root.map_err(WhisperFailure::unavailable)?;
        VerifiedPack::open(&root, origin, verify_hashes)
    };
    let installed = match open(model_root(), WhisperOrigin::Installed) {
        Ok(pack) => return Ok(pack),
        Err(failure) => failure,
    };
    match open(shipped_root(), WhisperOrigin::Shipped) {
        Ok(pack) => Ok(pack),
        Err(shipped) if installed.status == "missing" => Err(shipped),
        Err(_) => Err(installed),
    }
}

pub(super) fn installed() -> bool {
    find_whisper(false).is_ok()
}

/// Explicit discovery verifies the installed or shipped bytes without loading a recognizer.
pub(super) fn probe_whisper() -> Result<VerifiedPack, WhisperFailure> {
    find_whisper(true)
}

pub(super) fn readiness() -> &'static str {
    match probe_whisper() {
        Ok(_) => "ready",
        Err(failure) => failure.status,
    }
}

pub(super) fn verified() -> Result<VerifiedPack, String> {
    probe_whisper().map_err(|failure| failure.message)
}

#[allow(dead_code)]
pub(super) fn resolve() -> Result<PathBuf, String> {
    Ok(verified()?.path)
}

fn import_lock(root: &Path) -> Result<File, String> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join("import.lock"))
        .map_err(|err| {
            format!("Cannot acquire the model import lock; finish any other setup and retry: {err}")
        })?;
    let meta = lock
        .metadata()
        .map_err(|err| format!("Cannot inspect the model import lock: {err}"))?;
    if !meta.is_file() || reparse(&meta) {
        return Err("The model import lock is not an ordinary file.".into());
    }
    Ok(lock)
}

fn destination_present(destination: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(destination) {
        Ok(meta) if !meta.is_dir() || reparse(&meta) => Err(format!(
            "Left {} untouched: the managed model destination is not an ordinary directory. Check that path and retry.",
            destination.display()
        )),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("Cannot inspect the model destination: {err}")),
    }
}

fn check_staging(
    directory: &Path,
    assets: &[Asset],
    scratch: Option<&str>,
    complete: bool,
) -> Result<(), String> {
    let inspect = |err| {
        format!(
            "Cannot inspect staging directory {}: {err}",
            directory.display()
        )
    };
    let mut count = 0;
    for entry in fs::read_dir(directory).map_err(inspect)? {
        let entry = entry.map_err(inspect)?;
        let name = entry.file_name();
        let meta = entry.metadata().map_err(inspect)?;
        let expected = assets.iter().any(|asset| name == asset.name);
        if !meta.is_file()
            || reparse(&meta)
            || !(expected || !complete && scratch.is_some_and(|s| name == s))
        {
            return Err(format!(
                "Left {} untouched: {} is not an ordinary member of this model pack. Check this item and retry after moving it yourself.",
                directory.display(),
                entry.path().display()
            ));
        }
        count += usize::from(expected);
    }
    if complete && count != assets.len() {
        return Err(format!(
            "The staged pack at {} changed before activation. Retry setup.",
            directory.display()
        ));
    }
    Ok(())
}

/// Check only the names this pack owns. Unrelated entries in an installed
/// version are not read, moved, replaced, or used as a reason to reject repair.
fn installed_directory(destination: &Path, assets: &[Asset]) -> Result<Option<File>, String> {
    if !destination_present(destination)? {
        return Ok(None);
    }
    let held = hold_directory(destination)
        .map_err(|err| format!("Cannot secure {} for repair: {err}", destination.display()))?;
    for asset in assets {
        let path = destination.join(asset.name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && !reparse(&meta) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(format!(
                    "Left {} untouched: expected an ordinary model file, not a directory or reparse point.",
                    path.display()
                ));
            }
            Err(err) => return Err(format!("Cannot inspect {}: {err}", path.display())),
        }
    }
    Ok(Some(held))
}

fn move_model(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let encoded: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if encoded.len() <= 260 || encoded.starts_with(&[92, 92, 63, 92]) {
            return Ok(encoded);
        }
        // MoveFileExW needs the extended spelling for long paths. Resolve only
        // the already held parent, never the destination leaf we may replace.
        let parent = fs::canonicalize(path.parent().expect("managed model parent"))?;
        let leaf = parent.join(path.file_name().expect("managed model filename"));
        Ok(leaf.as_os_str().encode_wide().chain(Some(0)).collect())
    }
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    if unsafe { MoveFileExW(wide(from)?.as_ptr(), wide(to)?.as_ptr(), flags) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn clear_stage(path: &Path, assets: &[Asset], scratch: Option<&str>) -> Result<(), String> {
    for name in assets.iter().map(|asset| asset.name).chain(scratch) {
        let file = path.join(name);
        match fs::symlink_metadata(&file) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() && !reparse(&meta) => {}
            Ok(_) => {
                return Err(format!(
                    "Cannot clear {}: it is not an ordinary staged file.",
                    file.display()
                ));
            }
            Err(err) => return Err(format!("Cannot inspect {}: {err}", file.display())),
        }
        fs::remove_file(&file)
            .map_err(|err| format!("Cannot clear {} for retry: {err}", file.display()))?;
    }
    Ok(())
}

struct Staging<'a> {
    path: PathBuf,
    scratch: Option<&'static str>,
    _workspace: File,
    _owner: File,
    assets: &'a [Asset],
    held: Option<File>,
    files: Vec<File>,
}

impl<'a> Staging<'a> {
    fn new(
        root: &Path,
        assets: &'a [Asset],
        scratch: Option<&'static str>,
    ) -> Result<Self, String> {
        // A single marked workspace per pack bounds crash leftovers. The import
        // lock serializes it. Never reclaim somebody else's directory by its name alone.
        let workspace = root.join("setup-staging");
        let workspace_guard = ensure_directory(&workspace)
            .map_err(|err| format!("Cannot open model staging {}: {err}", workspace.display()))?;
        let marker = workspace.join(".audiocapture-model-staging-v1");
        let owner = match open_model_file(&marker) {
            Ok((file, 0)) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if fs::read_dir(&workspace)
                    .map_err(|err| err.to_string())?
                    .next()
                    .is_some()
                {
                    return Err(format!(
                        "Left {} untouched: existing nonempty staging directory has no AudioCapture ownership marker.",
                        workspace.display()
                    ));
                }
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .share_mode(FILE_SHARE_READ)
                    .open(&marker)
                    .map_err(|err| format!("Cannot own model staging: {err}"))?;
                file.sync_all()
                    .map_err(|err| format!("Cannot persist staging ownership: {err}"))?;
                file
            }
            Ok(_) => {
                return Err(format!(
                    "Left {} untouched: invalid staging ownership marker.",
                    workspace.display()
                ));
            }
            Err(err) => {
                return Err(format!(
                    "Cannot verify model staging ownership at {}: {err}",
                    marker.display()
                ));
            }
        };
        let path = workspace.join("pack");
        let held = ensure_directory(&path)
            .map_err(|err| format!("Cannot secure {}: {err}", path.display()))?;
        check_staging(&path, assets, scratch, false)?;
        clear_stage(&path, assets, scratch)?;
        Ok(Self {
            path,
            assets,
            scratch,
            held: Some(held),
            _workspace: workspace_guard,
            _owner: owner,
            files: Vec::with_capacity(assets.len()),
        })
    }

    fn publish(
        mut self,
        destination: &Path,
        existing: Option<File>,
        buffer: &mut Vec<u8>,
    ) -> Result<(), String> {
        check_staging(&self.path, self.assets, self.scratch, true)?;
        if let Some(_version_guard) = existing {
            // Pins are immutable for this version. Decide all actions against held
            // ordinary files before modifying the first slot. Never rename v1 itself.
            let mut healthy = Vec::with_capacity(self.assets.len());
            let mut repairs = Vec::new();
            for asset in self.assets {
                let path = destination.join(asset.name);
                let inspect = |err| format!("Cannot inspect {} for repair: {err}", path.display());
                let (file, bytes) = match open_model_file(&path) {
                    Ok(opened) => opened,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        repairs.push((asset, None));
                        continue;
                    }
                    Err(err) => return Err(inspect(err)),
                };
                if bytes == asset.bytes {
                    if buffer.is_empty() {
                        buffer.resize(VERIFY_BLOCK_SIZE, 0);
                    }
                    match copy_verified(&file, io::sink(), asset, buffer) {
                        Ok(()) => {
                            healthy.push(file);
                            continue;
                        }
                        Err(err) if err.kind() == io::ErrorKind::InvalidData => {}
                        Err(err) => return Err(inspect(err)),
                    }
                }
                repairs.push((asset, Some(file)));
            }
            self.files.clear();
            for (asset, previous) in repairs {
                let path = destination.join(asset.name);
                let replace = previous.is_some();
                drop(previous);
                move_model(&self.path.join(asset.name), &path, replace).map_err(|err| format!(
                    "Cannot atomically repair {}: {err}. Close any app holding the file and retry; healthy model files stay in place.", path.display()
                ))?;
            }
            return Ok(());
        }

        // The first active version appears at once and must never replace a
        // destination that unexpectedly appeared after admission.
        self.files.clear();
        drop(self.held.take());
        move_model(&self.path, destination, false).map_err(|err| format!(
            "Cannot activate the verified pack at {}: {err}. Retry reuses the same staging slot.", destination.display()
        ))
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        self.files.clear();
        // Do not reopen a released directory name for cleanup. If the first
        // rename failed, the next confirmed retry recovers this same bounded slot.
        if let Some(held) = self.held.take() {
            let _ = clear_stage(&self.path, self.assets, self.scratch);
            drop(held);
            let _ = fs::remove_dir(&self.path);
        }
    }
}

pub(super) fn install(source: &Path) -> Result<PathBuf, String> {
    let _source =
        hold_directory(source).map_err(|err| format!("Cannot open model folder: {err}"))?;
    if matches!(fs::symlink_metadata(source.join("model.safetensors")), Err(err) if err.kind() == io::ErrorKind::NotFound)
        && fs::symlink_metadata(source.join("model.bin"))
            .is_ok_and(|meta| meta.is_file() && !reparse(&meta))
    {
        return Err("This looks like a CTranslate2 model. Import the pinned Whisper base.en Safetensors files.".into());
    }
    stage_and_activate(|dir, buffer| {
        for asset in &ASSETS {
            stage_asset(dir, asset, read_asset(source, asset)?, buffer)?;
        }
        Ok(())
    })
}

fn import_whisper_zip(source: &Path) -> Result<PathBuf, String> {
    let file = read_asset(source, &WHISPER_ZIP).map_err(|err| format!(
        "{err}. Include the pinned Whisper ZIP if no verified copy is available on this computer."
    ))?;
    install_zip(file)
}

fn ensure_whisper(plan: &SetupPlan, offline: Option<&Path>) -> Result<PathBuf, String> {
    if let Some((WhisperOrigin::Installed, path)) = &plan.whisper_installed {
        return Ok(path.clone());
    }
    let shipped = plan
        .whisper_installed
        .as_ref()
        .map(|(_, path)| path.as_path());
    plan.whisper.supply(
        shipped,
        |path| {
            let zip = path.ends_with(WHISPER_ZIP_FILENAME);
            let dir = if zip {
                path.parent().expect("local model ZIP directory")
            } else {
                path
            };
            let (_held, resolved) = crate::local_batch::hold_model_source(dir)?;
            if zip {
                import_whisper_zip(&resolved)
            } else {
                install(&resolved)
            }
        },
        || match offline {
            Some(folder) => import_whisper_zip(folder),
            None => package::download(),
        },
    )
}

/// The approved Whisper-only operation also looks for a verified copy before downloading.
pub(super) fn download() -> Result<PathBuf, String> {
    ensure_whisper(&SetupPlan::discover(true), None)
}

fn create_staged_asset(dir: &Path, asset: &Asset) -> Result<File, String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(dir.join(asset.name))
        .map_err(|err| format!("Cannot stage {}: {err}", asset.name))
}

fn sync_staged_asset(file: &File, asset: &Asset) -> Result<(), String> {
    file.sync_all()
        .map_err(|err| format!("Cannot save {}: {err}", asset.name))
}

fn stage_asset(
    dir: &Path,
    asset: &Asset,
    input: impl Read,
    buffer: &mut [u8],
) -> Result<File, String> {
    let mut output = create_staged_asset(dir, asset)?;
    verify_and_copy(input, &mut output, asset, buffer)?;
    sync_staged_asset(&output, asset)?;
    Ok(output)
}

fn stage_and_activate(
    fill: impl FnOnce(&Path, &mut [u8]) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let root = model_root()?;
    let _dirs =
        create_model_root(&root).map_err(|err| format!("Cannot create model storage: {err}"))?;
    let _lock = import_lock(&root)?;
    let destination = root.join(REVISION);
    let existing = installed_directory(&destination, &ASSETS)?;
    let mut stage = Staging::new(&root, &ASSETS, Some("download.zip"))?;
    let mut buffer = vec![0; VERIFY_BLOCK_SIZE];
    fill(&stage.path, &mut buffer)?;
    for asset in &ASSETS {
        stage.files.push(read_asset(&stage.path, asset)?);
    }
    stage.publish(&destination, existing, &mut buffer)?;
    Ok(destination)
}

fn stage_voice_download(dir: &Path, asset: &Asset) -> Result<File, String> {
    let mut file = create_staged_asset(dir, asset)?;
    let mut writer = VerifiedWriter::new(asset, &mut file)
        .map_err(|err| format!("Cannot verify {}: {err}", asset.name))?;
    crate::transport::download_voice_model(asset.name, &mut writer).map_err(|err| {
        format!("Model download failed: {err}. Retry or import the pinned .alk files offline.")
    })?;
    writer
        .finish()
        .map_err(|err| format!("Cannot verify {}: {err}", asset.name))?;
    sync_staged_asset(&file, asset)?;
    Ok(file)
}

/// Verify the complete People pack and make Whisper ready before publishing a replacement.
pub(super) fn setup_models(
    destination: &Path,
    source: Option<&Path>,
    approved_downloads: Option<&[&str]>,
) -> Result<PathBuf, String> {
    let assets = &plan::VOICE_ASSETS;
    // The confirmed operations share this lock; check all members once under
    // the lock so a retry observes a completed installation instead of fetching it again.
    let root = destination.parent().expect("People model directory");
    let _dirs = create_model_root(root)
        .map_err(|err| format!("Cannot create People model storage: {err}"))?;
    let _lock = import_lock(root)?;
    let plan = SetupPlan::discover(false);
    plan.check(approved_downloads)?;
    if plan.people_state == "ready" {
        if let Some(source) = source {
            // Explicit offline input still has to match all pins, even if no write is needed.
            let mut buffer = vec![0; VERIFY_BLOCK_SIZE];
            for asset in assets {
                verify_and_copy(read_asset(source, asset)?, io::sink(), asset, &mut buffer)?;
            }
        }
        return ensure_whisper(&plan, source);
    }

    let existing = installed_directory(destination, assets)?;
    let mut stage = Staging::new(root, assets, None)?;
    let mut buffer = vec![0; VERIFY_BLOCK_SIZE];
    for (asset, need) in assets.iter().zip(&plan.people) {
        let copy = |dir: &Path| {
            let (_held, resolved) = crate::local_batch::hold_model_source(dir)?;
            stage_asset(
                &stage.path,
                asset,
                read_asset(&resolved, asset)?,
                &mut buffer,
            )
        };
        let selected = source.or_else(|| (need.state == "ready").then_some(destination));
        let file = need.supply(selected, copy, || stage_voice_download(&stage.path, asset))?;
        // Keep the staged file immutable while obtaining the remaining models.
        stage.files.push(file);
    }
    let whisper = ensure_whisper(&plan, source)?;
    stage.publish(destination, existing, &mut buffer)?;
    Ok(whisper)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_content_and_rejects_length_or_digest_changes() {
        let asset = Asset {
            name: "fixture",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let mut buffer = [0; 2];
        let mut output = Vec::new();
        verify_and_copy(&b"abc"[..], &mut output, &asset, &mut buffer).unwrap();
        assert_eq!(output, b"abc");
        for bad in [&b"ab"[..], &b"abd"[..], &b"abcd"[..]] {
            assert!(verify_and_copy(bad, io::sink(), &asset, &mut buffer).is_err());
        }
    }
}
