//! The named Audio Capture library. Looking up a path or inspecting a choice never initializes it.
use crate::archive::{self, ArchiveError, Store};
use crate::prefs;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

const VERSION: u32 = 1;
const ARCHIVE_ENV: &str = "AUDIO_CAPTURE_ARCHIVE";
static ACTIVE: OnceLock<ArchiveSelection> = OnceLock::new();

const SETTINGS_FILES: [&str; 3] = [
    "library.json",
    crate::transcription_config::FILENAME,
    "settings.json",
];

/// Preferences, not a grant to capture, retain a voice, use a server, or upload anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibrarySettings {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub archive: Option<PathBuf>,
    pub setup_complete: bool,
    pub prefer_people: bool,
    pub prefer_server: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored<T> {
    version: u32,
    settings: T,
}

pub fn config_path() -> Result<PathBuf, String> {
    let path = prefs::settings_path()?.with_file_name("library.json");
    if !path.is_absolute() {
        return Err(
            "LOCALAPPDATA is not an absolute path. Cannot locate the library settings.".into(),
        );
    }
    Ok(path)
}

pub fn shared_transcription_path() -> Result<PathBuf, String> {
    Ok(config_path()?.with_file_name(crate::transcription_config::FILENAME))
}

fn normal_archive(metadata: &Path) -> PathBuf {
    metadata.with_file_name("archive").join("archive.db")
}

/// The historic per-user archive; independent of the saved choice and of launch overrides.
pub fn default_path() -> Result<PathBuf, String> {
    Ok(normal_archive(&config_path()?))
}

fn named_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("Choose a full path to a named library file.".into());
    }
    Ok(())
}

// Resolve existing junctions/symlinks/short names. For a fresh profile or a new DB, resolve
// only the nearest existing ancestor and append the missing tail; never enumerate a directory.
fn comparison_path(path: &Path) -> io::Result<PathBuf> {
    resolve_comparison_path(path, 0)
}

fn resolve_comparison_path(path: &Path, followed: usize) -> io::Result<PathBuf> {
    use std::path::{Component, Prefix};
    let absolute = std::path::absolute(path)?;
    let verbatim = matches!(path.components().next(), Some(Component::Prefix(p))
        if matches!(p.kind(), Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)));
    let mut ancestor = absolute.as_path();
    loop {
        match fs::canonicalize(ancestor) {
            Ok(mut resolved) => {
                for part in absolute
                    .strip_prefix(ancestor)
                    .expect("ancestor of absolute path")
                    .components()
                {
                    match part {
                        Component::Normal(name) if !verbatim => match name.to_str() {
                            Some(s) => resolved.push(s.trim_end_matches([' ', '.'])),
                            None => resolved.push(name),
                        },
                        Component::ParentDir => {
                            resolved.pop();
                        }
                        other => resolved.push(other.as_os_str()),
                    }
                }
                // Atomic replacement of a metadata file also replaces its NTFS streams.
                if let Some((base, _)) = resolved
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|s| s.split_once(':'))
                {
                    return Ok(resolved.with_file_name(base));
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // Canonicalization cannot follow a dangling link. Its missing destination is
                // precisely the dangerous case when a user is about to create an archive there.
                if fs::symlink_metadata(ancestor).is_ok_and(|m| m.file_type().is_symlink()) {
                    if followed >= 63 {
                        return Err(io::Error::other(
                            "Cannot resolve the Windows reparse-point chain.",
                        ));
                    }
                    let link = fs::read_link(ancestor)?;
                    let destination = ancestor.parent().ok_or(error)?.join(link);
                    let tail = absolute
                        .strip_prefix(ancestor)
                        .expect("ancestor of absolute path");
                    return resolve_comparison_path(&destination.join(tail), followed + 1);
                }
                ancestor = ancestor.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn same_windows_name(left: &Path, right: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            left: *const u16,
            left_len: i32,
            right: *const u16,
            right_len: i32,
            ignore_case: i32,
        ) -> i32;
    }
    let a: Vec<_> = left.as_os_str().encode_wide().collect();
    let b: Vec<_> = right.as_os_str().encode_wide().collect();
    // CSTR_EQUAL. Windows paths fit in i32; the ordinal comparison is locale-independent.
    unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) == 2 }
}

// Different names are aliases only if the filesystem says so. Attributes access, not file data.
fn hardlink_id(path: &Path) -> Option<(u32, u32, u32)> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    };
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    (info.nNumberOfLinks > 1 && (info.nFileIndexHigh != 0 || info.nFileIndexLow != 0)).then_some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Reject only collisions with owned profile files, not an extension or a drive. In particular
/// another folder can legitimately contain an archive named `library.json`.
pub fn validate_archive_destination(path: &Path) -> Result<(), String> {
    named_path(path)?;
    let Ok(profile) = prefs::settings_path() else {
        // An explicit isolated launcher/Store path does not require a user profile.
        return Ok(());
    };
    let target = comparison_path(path)
        .map_err(|e| format!("Cannot resolve library {}: {e}", path.display()))?;
    let target_id = hardlink_id(path);
    for name in SETTINGS_FILES
        .into_iter()
        .chain(["recent-programs.json", "hidden-legacy-presets.json"])
    {
        let reserved = profile.with_file_name(name);
        let same_leaf = [path.file_name(), target.file_name()]
            .into_iter()
            .flatten()
            .any(|leaf| {
                leaf.eq_ignore_ascii_case(name)
                    || (!leaf.is_ascii() && same_windows_name(Path::new(leaf), Path::new(name)))
            });
        // A differently named, ordinary new DB cannot be a hardlink. A metadata symlink may
        // resolve to an existing DB with a different basename; inspect the link, not its contents.
        let metadata_link = !same_leaf
            && target_id.is_none()
            && fs::symlink_metadata(&reserved).is_ok_and(|m| m.file_type().is_symlink());
        if !same_leaf && target_id.is_none() && !metadata_link {
            continue;
        }
        let owned = comparison_path(&reserved).map_err(|e| {
            format!(
                "Cannot resolve settings destination {}: {e}",
                reserved.display()
            )
        })?;
        if same_windows_name(&target, &owned)
            || target_id.is_some_and(|id| hardlink_id(&reserved) == Some(id))
        {
            return Err(format!(
                "{} is the destination of {}. Choose a separate library file; no files were changed.",
                path.display(),
                reserved.display()
            ));
        }
    }
    Ok(())
}

/// Preflight every JSON destination touched by Settings/Apply before it reserves a new DB name.
pub fn validate_settings_destinations() -> Result<(), String> {
    let metadata = config_path()?;
    for name in SETTINGS_FILES {
        let path = metadata.with_file_name(name);
        prefs::check_json_destination(&path)
            .map_err(|e| format!("Cannot use settings destination {}: {e}", path.display()))?;
    }
    Ok(())
}

fn load_at(path: &Path) -> Result<LibrarySettings, String> {
    let Some(file) = prefs::open_optional(path)
        .map_err(|e| format!("Cannot open library settings {}: {e}", path.display()))?
    else {
        return Ok(LibrarySettings::default());
    };
    let mut reader = BufReader::new(file);
    if reader
        .fill_buf()
        .map_err(|e| format!("Cannot read library settings {}: {e}", path.display()))?
        .starts_with(b"\xef\xbb\xbf")
    {
        reader.consume(3);
    }
    let stored: Stored<LibrarySettings> = serde_json::from_reader(reader)
        .map_err(|e| format!("Invalid library settings in {} at line {}, column {}. Choose or repair the library in Settings.", path.display(), e.line(), e.column()))?;
    if stored.version != VERSION {
        return Err(format!(
            "Unsupported library settings version {} in {}.",
            stored.version,
            path.display()
        ));
    }
    if let Some(selected) = &stored.settings.archive {
        named_path(selected)
            .map_err(|e| format!("Invalid library selection in {}: {e}", path.display()))?;
    }
    Ok(stored.settings)
}

/// Load the choice, not the database. Even a missing selected file can be shown and repaired.
pub fn load() -> Result<LibrarySettings, String> {
    load_at(&config_path()?)
}

fn save_at(path: &Path, settings: &LibrarySettings) -> Result<(), String> {
    if let Some(selected) = &settings.archive {
        probe_archive(selected)?;
    }
    let bytes = serde_json::to_vec_pretty(&Stored {
        version: VERSION,
        settings,
    })
    .map_err(|e| format!("Cannot serialize library settings: {e}"))?;
    prefs::write_atomic(path, &bytes)
}

pub fn save(settings: &LibrarySettings) -> Result<(), String> {
    save_at(&config_path()?, settings)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn no_orphan_journal(path: &Path) -> archive::Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let journal = sidecar(path, suffix);
        if entry_exists(&journal)? {
            return Err(ArchiveError::Invalid(format!(
                "The database is missing but {} remains. Recover the original database or choose a different name; the journal was not changed.",
                journal.display()
            )));
        }
    }
    Ok(())
}

fn pinned_reader(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
}

// Use the exact Windows filename, including Unicode, UNC and literal URI punctuation. Escaping
// separators as well as %, ? and # prevents SQLite treating any part of the path as an authority
// or a URI option. SQLite decodes these bytes before passing the filename to its Windows VFS.
fn immutable_uri(path: &Path) -> Result<String, String> {
    let name = path
        .to_str()
        .ok_or("The library path cannot be represented as Unicode.")?;
    let mut uri = String::with_capacity(5 + name.len() + "?immutable=1".len());
    uri.push_str("file:");
    for c in name.chars() {
        match c {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            '/' => uri.push_str("%2f"),
            '\\' => uri.push_str("%5c"),
            _ => uri.push(c),
        }
    }
    uri.push_str("?immutable=1");
    Ok(uri)
}

pub(crate) fn inspect_archive(path: &Path) -> Result<(), String> {
    inspect_with(path, archive::validate_archive_schema)
}

pub(crate) fn inspect_archive_bound(path: &Path, expected: &str) -> Result<(), String> {
    inspect_with(path, |conn| {
        archive::validate_bound_archive_schema(conn, expected)
    })
}

fn inspect_with(
    path: &Path,
    check: impl FnOnce(&Connection) -> archive::Result<()>,
) -> Result<(), String> {
    let mut file = pinned_reader(path).map_err(|e| e.to_string())?;
    let mut header = [0u8; 20];
    if !file.metadata().map_err(|e| e.to_string())?.is_file()
        || file.read_exact(&mut header).is_err()
        || &header[..16] != b"SQLite format 3\0"
    {
        return Err(
            "Not an Audio Capture library file (empty, invalid header, or not a file).".into(),
        );
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let open = || Connection::open_with_flags(path, flags).map_err(|e| e.to_string());
    let validate = |conn: &Connection| check(conn).map_err(|e| e.to_string());
    if header[18] != 2 && header[19] != 2 {
        // Rollback-journal readers take SQLite's normal locks and never create a journal.
        return validate(&open()?);
    }
    // A normal SQLite read-only open of a *checkpointed* WAL-mode database can create -wal/-shm.
    // With no WAL frames there is nothing to overlay; inspect the main file without side effects.
    let wal = match pinned_reader(&sidecar(path, "-wal")) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    if let Some(wal) = wal
        && wal.metadata().map_err(|e| e.to_string())?.len() > 0
    {
        // Honor committed WAL frames of a live or uncleanly stopped archive. Keep the exact
        // existing sidecars from being deleted/replaced during this very short schema read.
        let shm = match pinned_reader(&sidecar(path, "-shm")) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let conn = open()?;
        if shm.is_none() {
            // SQLite constructs its WAL index in memory in exclusive locking mode. Do not
            // manufacture a missing -shm merely because a file was selected in a picker.
            let mode: String = conn
                .query_row("PRAGMA locking_mode=EXCLUSIVE", [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            if !mode.eq_ignore_ascii_case("exclusive") {
                return Err(
                    "Cannot inspect this WAL without creating a shared-memory file.".into(),
                );
            }
        }
        return validate(&conn);
    }
    let uri = immutable_uri(path)?;
    let conn = Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)
        .map_err(|e| e.to_string())?;
    validate(&conn)
}

/// Inspect only this file and SQLite's own journals. No creation, migration, search, or data copy.
pub fn probe_archive(path: &Path) -> Result<(), String> {
    validate_archive_destination(path)?;
    inspect_archive(path).map_err(|e| format!("Cannot use library {}: {e}", path.display()))
}

/// Reserve a new name atomically; neither an existing database nor an unrelated empty file is ours.
fn open_new(path: &Path) -> archive::Result<Store> {
    validate_archive_destination(path).map_err(ArchiveError::Invalid)?;
    if entry_exists(path)? {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "a file already exists at the chosen name",
        )
        .into());
    }
    no_orphan_journal(path)?;
    fs::create_dir_all(
        path.parent()
            .ok_or_else(|| ArchiveError::Invalid("Choose a library filename.".into()))?,
    )?;
    let _reservation = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)?;
    Store::open(path)
}

/// Only the explicit Create action uses this. It neither changes the current binding nor saves a choice.
pub fn create_archive(path: &Path) -> Result<(), String> {
    open_new(path)
        .map(drop)
        .map_err(|e| format!("Cannot create library {}: {e}", path.display()))
}

/// Carries the inspection across a lock/recovery step. A bare path cannot convey permission to create.
pub struct ArchiveSelection {
    path: PathBuf,
    // Only an absent default/explicit launcher override can initialize once. Never regain that
    // ability after this bound target has existed, even if its file is subsequently removed.
    must_exist: AtomicBool,
    // The logical library (not a drive/file ID). Serialize the very first open so two callers
    // cannot both initialize/migrate different archives and race to publish their identities.
    identity: OnceLock<String>,
    first_open: Mutex<()>,
}

impl ArchiveSelection {
    fn new(path: PathBuf, must_exist: bool) -> Result<Self, String> {
        named_path(&path)?;
        Ok(Self {
            path,
            must_exist: AtomicBool::new(must_exist),
            identity: OnceLock::new(),
            first_open: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn inspect(&self) -> Result<(), String> {
        if entry_exists(&self.path)
            .map_err(|e| format!("Cannot inspect {}: {e}", self.path.display()))?
        {
            if let Some(id) = self.identity.get() {
                validate_archive_destination(&self.path)?;
                inspect_archive_bound(&self.path, id).map_err(|e| {
                    format!("Cannot use the bound library {}: {e}", self.path.display())
                })?;
            } else {
                probe_archive(&self.path)?;
            }
            self.must_exist.store(true, Ordering::Relaxed);
        } else if self.must_exist.load(Ordering::Relaxed) {
            return Err(format!(
                "Selected library {} is missing. Restore it or choose another library in Settings. No new database was created.",
                self.path.display()
            ));
        } else {
            validate_archive_destination(&self.path)?;
            no_orphan_journal(&self.path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn open(&self) -> archive::Result<Store> {
        if let Some(id) = self.identity.get() {
            return self.reopen(id);
        }
        let _first = self
            .first_open
            .lock()
            .map_err(|_| ArchiveError::Invalid("The first library open was interrupted.".into()))?;
        if let Some(id) = self.identity.get() {
            return self.reopen(id);
        }
        let store = if self.must_exist.load(Ordering::Relaxed) {
            validate_archive_destination(&self.path).map_err(ArchiveError::Invalid)?;
            Store::open_existing(&self.path)?
        } else {
            match open_new(&self.path) {
                Err(ArchiveError::Io(e)) if e.kind() == ErrorKind::AlreadyExists => {
                    Store::open_existing(&self.path)?
                }
                result => result?,
            }
        };
        self.must_exist.store(true, Ordering::Relaxed);
        let id = store.library_id()?;
        self.identity.get_or_init(|| id);
        Ok(store)
    }

    fn reopen(&self, id: &str) -> archive::Result<Store> {
        validate_archive_destination(&self.path).map_err(ArchiveError::Invalid)?;
        Store::open_existing_bound(&self.path, id)
    }

    /// GUI startup opens and recovers the Store before pinning. Move *that* validated identity
    /// into the running process; never rediscover a UUID by opening a pathname after recovery.
    pub fn bind_opened(self) -> Result<PathBuf, String> {
        if self.identity.get().is_none() {
            return Err("Open the selected library before binding it.".into());
        }
        if next_target()?.path != self.path {
            return Err(
                "The startup library choice changed. Restart to use the new selection.".into(),
            );
        }
        self.inspect()?;
        match ACTIVE.set(self) {
            Ok(()) => Ok(ACTIVE.get().expect("binding just initialized").path.clone()),
            Err(selection) => {
                let active = ACTIVE.get().expect("binding already initialized");
                let expected = selection
                    .identity
                    .into_inner()
                    .expect("opened selection has an identity");
                let _first = active
                    .first_open
                    .lock()
                    .map_err(|_| "The first library open was interrupted.")?;
                if active.path != selection.path
                    || active.identity.get().is_some_and(|id| id != &expected)
                {
                    return Err("A different library was bound during startup. Restart to choose a library.".into());
                }
                active.must_exist.store(true, Ordering::Relaxed);
                active.identity.get_or_init(|| expected);
                Ok(active.path.clone())
            }
        }
    }
}

fn resolve(
    override_path: Option<PathBuf>,
    metadata: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<ArchiveSelection, String> {
    if let Some(path) = override_path {
        if path.as_os_str().is_empty() {
            return Err(format!(
                "{ARCHIVE_ENV} is empty. Supply a library filename or remove the override."
            ));
        }
        let absolute =
            std::path::absolute(&path).map_err(|e| format!("Cannot resolve {ARCHIVE_ENV}: {e}"))?;
        return ArchiveSelection::new(absolute, false);
    }
    let metadata = metadata()?;
    match load_at(&metadata)?.archive {
        Some(path) => ArchiveSelection::new(path, true),
        None => ArchiveSelection::new(normal_archive(&metadata), false),
    }
}

/// Whether `path` names the user's own library: the per-user default or the one chosen in
/// Settings, including through junctions, short names or hard links. Test-data commands refuse it.
pub fn is_user_library(path: &Path) -> Result<bool, String> {
    let resolve = |path: &Path| {
        comparison_path(path).map_err(|e| format!("Cannot resolve library {}: {e}", path.display()))
    };
    let target = resolve(path)?;
    let target_id = hardlink_id(path);
    let mut own = vec![default_path()?];
    own.extend(load()?.archive);
    for library in own {
        if same_windows_name(&target, &resolve(&library)?)
            || target_id.is_some_and(|id| hardlink_id(&library) == Some(id))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Return the launcher's archive override without treating an empty value as unset.
pub fn archive_override() -> Option<std::ffi::OsString> {
    std::env::var_os(ARCHIVE_ENV)
}

fn next_target() -> Result<ArchiveSelection, String> {
    resolve(archive_override().map(PathBuf::from), config_path)
}

/// Inspect the next target once. Pass this object across the startup lock/open boundary so that
/// losing an existing file is an error, not a second opportunity to initialize an empty one.
pub fn prepare_archive() -> Result<ArchiveSelection, String> {
    let selection = next_target()?;
    selection.inspect()?;
    Ok(selection)
}

/// Next-launch display, independent of the running process's binding. No creation authority.
pub fn next_archive_path() -> Result<PathBuf, String> {
    Ok(prepare_archive()?.path)
}

pub fn archive_path() -> Result<PathBuf, String> {
    match ACTIVE.get() {
        Some(target) => {
            target.inspect()?;
            Ok(target.path.clone())
        }
        None => next_archive_path(),
    }
}

/// Pin after a successful check only. A failed first attempt leaves Settings recovery possible.
pub fn bind_archive() -> Result<PathBuf, String> {
    if ACTIVE.get().is_some() {
        return archive_path();
    }
    let target = prepare_archive()?;
    Ok(ACTIVE.get_or_init(|| target).path.clone())
}

/// Open the exact path previously resolved/locked by the caller. Do not create through a missing
/// selection, or switch to a different archive if Settings changed between resolution and open.
pub fn open_archive(path: &Path) -> archive::Result<Store> {
    let next;
    let bound = ACTIVE.get();
    let target = if let Some(active) = bound {
        active
    } else {
        next = next_target().map_err(ArchiveError::Invalid)?;
        &next
    };
    if target.path != path {
        return Err(ArchiveError::Invalid(
            "The library selection changed. Resolve the library again before opening it.".into(),
        ));
    }
    if bound.is_none() {
        // A path-only snapshot lost its original inspection. It is never proof of absence.
        validate_archive_destination(path).map_err(ArchiveError::Invalid)?;
        return Store::open_existing(path);
    }
    target.open()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::tests::with_isolated_appdata;

    fn profile() -> PathBuf {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
    }

    fn selected(archive: &Path) -> LibrarySettings {
        LibrarySettings {
            archive: Some(archive.into()),
            setup_complete: true,
            ..Default::default()
        }
    }

    #[test]
    fn lookup_and_binding_never_create_files_and_settings_apply_next_launch() {
        with_isolated_appdata(|| {
            let normal = profile().join("AudioCaptureRust/archive/archive.db");
            let named = profile().join("Library two/字幕 #50%.db");
            assert_eq!(load().unwrap(), LibrarySettings::default());
            assert_eq!(archive_path().unwrap(), normal);
            assert_eq!(bind_archive().unwrap(), normal);
            assert!(!normal.parent().unwrap().exists());
            assert!(!config_path().unwrap().exists());
            assert!(probe_archive(&named).is_err());
            assert!(save(&selected(&named)).is_err());
            assert!(!named.parent().unwrap().exists());

            create_archive(&named).unwrap();
            let bytes = fs::read(&named).unwrap();
            assert!(create_archive(&named).is_err());
            assert_eq!(fs::read(&named).unwrap(), bytes);
            save(&selected(&named)).unwrap();
            assert_eq!(load().unwrap().archive.as_deref(), Some(named.as_path()));
            assert_eq!(next_archive_path().unwrap(), named);
            assert_eq!(archive_path().unwrap(), normal);
            assert!(open_archive(&named).is_err());
            drop(open_archive(&normal).unwrap());
            fs::remove_file(&normal).unwrap();
            assert!(archive_path().is_err());
            assert!(open_archive(&normal).is_err());
            assert!(!normal.exists());
            assert_eq!(next_archive_path().unwrap(), named);
        });
    }

    #[test]
    fn legacy_named_archive_is_not_migrated_on_inspection_and_keeps_its_data_on_open() {
        with_isolated_appdata(|| {
            let path = profile().join("Old #100%/previous-name.db");
            let store = Store::open(&path).unwrap();
            let id = store
                .create_window("fixture", "Original caption library")
                .unwrap()
                .id;
            drop(store);
            // The preceding release's on-disk identity is an unmarked v1 schema. Remove the
            // successor's voice tables and both header marks from this generated fixture.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys=OFF;
                DROP TABLE people_voice_passages; DROP TABLE people_voice_assignments;
                DROP TABLE people_voice_history; DROP TABLE people_voice_profiles; DROP TABLE people_voice_evidence;
                DROP TABLE people_live_turns; DROP TABLE people_live_sources; DROP TABLE people_live_intervals;
                DROP TABLE IF EXISTS archive_identity;
                UPDATE schema_version SET version=1; PRAGMA user_version=0; PRAGMA application_id=0;").unwrap();
            drop(conn);
            let original = fs::read(&path).unwrap();
            probe_archive(&path).unwrap();
            save(&selected(&path)).unwrap();
            assert_eq!(archive_path().unwrap(), path);
            assert_eq!(fs::read(&path).unwrap(), original);
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(!sidecar(&path, suffix).exists());
            }
            let store = open_archive(&path).unwrap();
            let window = store
                .get_window(&id)
                .unwrap()
                .expect("legacy window must survive migration");
            assert_eq!(window.title, "Original caption library");
            // The active writer's committed WAL may contain the latest schema; a probe must
            // inspect that archive, not a different file or a stale immutable main snapshot.
            probe_archive(&path).unwrap();
        });
    }

    #[test]
    fn broken_saved_selection_never_adopts_an_adjacent_or_default_database() {
        with_isolated_appdata(|| {
            let path = profile().join("archive/Chosen.db");
            let neighbor = path.with_file_name("archive.db");
            create_archive(&path).unwrap();
            create_archive(&neighbor).unwrap();
            save(&selected(&path)).unwrap();
            fs::remove_file(&path).unwrap();
            let other = fs::read(&neighbor).unwrap();
            assert_eq!(load().unwrap().archive.as_deref(), Some(path.as_path()));
            assert!(bind_archive().is_err());
            assert!(open_archive(&path).is_err());
            assert!(!path.exists() && !default_path().unwrap().exists());

            fs::write(&path, b"not an archive").unwrap();
            assert!(archive_path().is_err());
            assert!(create_archive(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"not an archive");
            fs::remove_file(&path).unwrap();
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE other(secret TEXT); INSERT INTO other VALUES('fixture');",
            )
            .unwrap();
            drop(db);
            let foreign = fs::read(&path).unwrap();
            assert!(next_archive_path().is_err());
            assert!(open_archive(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), foreign);
            assert_eq!(fs::read(&neighbor).unwrap(), other);
            // Failed attempts did not pin. An operator can repair the choice without restarting.
            save(&selected(&neighbor)).unwrap();
            assert_eq!(bind_archive().unwrap(), neighbor);
            assert!(!default_path().unwrap().exists());
        });
    }

    #[test]
    fn malformed_metadata_is_not_first_run_and_the_launcher_override_is_independent() {
        with_isolated_appdata(|| {
            let metadata = config_path().unwrap();
            fs::create_dir_all(metadata.parent().unwrap()).unwrap();
            for malformed in [
                r#"{"#,
                r#"{"version":8,"settings":{"archive":null,"setup_complete":false,"prefer_people":false,"prefer_server":false}}"#,
                r#"{"version":1,"settings":{"archive":"relative.db","setup_complete":true,"prefer_people":false,"prefer_server":false}}"#,
                r#"{"version":1,"settings":{"setup_complete":true,"prefer_people":false,"prefer_server":false}}"#,
                r#"{"version":1,"settings":{"archive":{},"setup_complete":true,"prefer_people":false,"prefer_server":false}}"#,
            ] {
                fs::write(&metadata, malformed).unwrap();
                assert!(load().is_err());
                assert!(bind_archive().is_err());
                assert_eq!(fs::read_to_string(&metadata).unwrap(), malformed);
                assert!(!default_path().unwrap().exists());
            }
            let mut bom = b"\xef\xbb\xbf".to_vec();
            bom.extend_from_slice(br#"{"version":1,"settings":{"archive":null,"setup_complete":true,"prefer_people":false,"prefer_server":false}}"#);
            fs::write(&metadata, bom).unwrap();
            assert!(load().unwrap().setup_complete);
            let path = profile().join("preview/isolated.db");
            let target = resolve(Some(path.clone()), || {
                panic!("override must not consult profile")
            })
            .unwrap();
            target.inspect().unwrap();
            assert_eq!(target.path, path);
            assert!(!path.parent().unwrap().exists());
            drop(target.open().unwrap());
            assert!(path.is_file());
            assert!(!default_path().unwrap().exists());
        });
    }

    #[test]
    fn identity_probe_refuses_a_different_compatible_library_without_creating_sidecars() {
        with_isolated_appdata(|| {
            let approved = profile().join("approved.db");
            let replacement = profile().join("replacement.db");
            create_archive(&approved).unwrap();
            create_archive(&replacement).unwrap();
            let expected: String = Connection::open(&approved)
                .unwrap()
                .query_row(
                    "SELECT library_uuid FROM archive_identity WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let bytes = fs::read(&replacement).unwrap();
            inspect_archive_bound(&approved, &expected).unwrap();
            inspect_archive(&replacement).unwrap();
            assert!(inspect_archive_bound(&replacement, &expected).is_err());
            assert_eq!(fs::read(&replacement).unwrap(), bytes);
            assert!(!sidecar(&replacement, "-wal").exists());
            assert!(!sidecar(&replacement, "-shm").exists());
        });
    }

    fn assert_bound_store_rejects_path_replacement(path: &Path, expected: &str) {
        let approved_bytes = fs::read(path).unwrap();
        let moved = path.with_file_name("moved-approved.db");
        let other = path.with_file_name("other-valid.db");
        create_archive(&other).unwrap();
        let replacement_bytes = fs::read(&other).unwrap();
        fs::rename(path, &moved).unwrap();
        fs::rename(other, path).unwrap();
        assert!(archive_path().is_err());
        assert!(bind_archive().is_err());
        assert!(open_archive(path).is_err());
        assert_eq!(fs::read(path).unwrap(), replacement_bytes);
        assert_eq!(fs::read(&moved).unwrap(), approved_bytes);
        assert!(!sidecar(path, "-shm").exists() && !sidecar(path, "-wal").exists());
        fs::rename(path, path.with_file_name("kept-other.db")).unwrap();
        fs::rename(moved, path).unwrap();
        assert_eq!(open_archive(path).unwrap().library_id().unwrap(), expected);
    }

    #[test]
    fn binding_after_recovery_preserves_the_gui_stores_uuid_for_other_handles() {
        with_isolated_appdata(|| {
            let selection = prepare_archive().unwrap();
            let store = selection.open().unwrap();
            let expected = store.library_id().unwrap();
            drop(store);
            let path = selection.bind_opened().unwrap();
            assert_bound_store_rejects_path_replacement(&path, &expected);
        });
    }

    #[test]
    fn binding_before_first_cli_open_preserves_its_store_uuid_for_reopens() {
        with_isolated_appdata(|| {
            let path = bind_archive().unwrap();
            assert!(!path.exists());
            let expected = open_archive(&path).unwrap().library_id().unwrap();
            assert_bound_store_rejects_path_replacement(&path, &expected);
        });
    }

    #[test]
    fn unsupported_or_ambiguous_schema_and_orphan_journals_are_preserved() {
        with_isolated_appdata(|| {
            let path = profile().join("selected.db");
            create_archive(&path).unwrap();
            save(&selected(&path)).unwrap();
            let writer = Connection::open(&path).unwrap();
            let checkpoint: i64 = writer
                .query_row("PRAGMA wal_autocheckpoint=0", [], |row| row.get(0))
                .unwrap();
            assert_eq!(checkpoint, 0);
            writer.execute_batch("PRAGMA user_version=99").unwrap();
            assert!(
                probe_archive(&path).is_err(),
                "must see the committed incompatible WAL header"
            );
            drop(writer);
            for sql in [
                "UPDATE schema_version SET version=99; PRAGMA user_version=99;",
                "UPDATE schema_version SET version=2; PRAGMA user_version=2; INSERT INTO schema_version VALUES (2);",
                "DELETE FROM schema_version; INSERT INTO schema_version VALUES ('bad');",
            ] {
                Connection::open(&path).unwrap().execute_batch(sql).unwrap();
                let before = fs::read(&path).unwrap();
                assert!(probe_archive(&path).is_err());
                assert!(archive_path().is_err());
                assert_eq!(fs::read(&path).unwrap(), before);
            }
            let missing = profile().join("interrupted.db");
            let wal = sidecar(&missing, "-wal");
            fs::write(&wal, b"unrecovered fixture").unwrap();
            assert!(create_archive(&missing).is_err());
            assert!(!missing.exists());
            assert_eq!(fs::read(&wal).unwrap(), b"unrecovered fixture");
        });
    }

    #[test]
    fn moved_existing_file_is_not_recreated_between_inspection_lock_and_open() {
        with_isolated_appdata(|| {
            let path = default_path().unwrap();
            let moved = profile().join("moved.db");
            create_archive(&path).unwrap();
            let selection = prepare_archive().unwrap();
            assert_eq!(selection.path(), path);
            let display = archive_path().unwrap();
            let explicit_override = resolve(Some(path.clone()), || unreachable!()).unwrap();
            explicit_override.inspect().unwrap();
            fs::rename(&path, &moved).unwrap();
            let _lock = archive::lock_recorder(&path).unwrap();
            assert!(selection.open().is_err());
            assert!(explicit_override.open().is_err());
            assert!(open_archive(&display).is_err());
            assert!(!path.exists());
            probe_archive(&moved).unwrap();
        });
    }

    #[test]
    fn windows_metadata_aliases_are_rejected_before_creating_a_database_or_profile() {
        with_isolated_appdata(|| {
            let metadata = config_path().unwrap();
            let root = metadata.parent().unwrap();
            for name in [
                "library.json",
                "LIBRARY.JSON",
                "settINgs.Json",
                "TRANSCRIPTION.json",
                r"not-created\..\LiBrArY.json",
                "settings.json.",
                "library.json::$DATA",
            ] {
                let candidate = root.join(name);
                assert!(validate_archive_destination(&candidate).is_err(), "{name}");
                assert!(create_archive(&candidate).is_err(), "{name}");
                assert!(!root.exists());
            }
            let independent = profile().join("Other/library.json");
            create_archive(&independent).unwrap();
            assert!(!root.exists());
            probe_archive(&independent).unwrap();
        });
    }

    #[test]
    fn settings_and_import_never_overwrite_a_database_at_any_json_destination() {
        use crate::transcription_config::TranscriptionConfig;
        with_isolated_appdata(|| {
            let library = config_path().unwrap();
            let shared = shared_transcription_path().unwrap();
            let settings = prefs::settings_path().unwrap();
            fs::create_dir_all(library.parent().unwrap()).unwrap();
            let config = TranscriptionConfig {
                endpoint: "https://example.test/v1".into(),
                model: "test".into(),
                ..Default::default()
            };
            let imported = profile().join("explicit-import.json");
            config.save(&imported).unwrap();
            for path in [&library, &shared, &settings] {
                // Could be an old Audio Capture selection or somebody else's SQLite database.
                let db = Connection::open(path).unwrap();
                db.execute_batch(
                    "CREATE TABLE important(value TEXT); INSERT INTO important VALUES ('keep me');",
                )
                .unwrap();
                drop(db);
            }
            let before = [&library, &shared, &settings].map(|path| fs::read(path).unwrap());
            assert!(validate_settings_destinations().is_err());
            assert!(save(&LibrarySettings::default()).is_err());
            assert!(save(&selected(&library)).is_err());
            assert!(prefs::save(&prefs::Settings::default()).is_err());
            assert!(config.save_shared().is_err());
            assert!(TranscriptionConfig::import_shared(&imported).is_err());
            assert!(config.save(&library).is_err());
            for (path, image) in [&library, &shared, &settings].into_iter().zip(&before) {
                assert_eq!(&fs::read(path).unwrap(), image);
            }
            let alias = profile().join("apparently-unrelated.db");
            fs::hard_link(&settings, &alias).unwrap();
            assert!(validate_archive_destination(&alias).is_err());
            assert_eq!(fs::read(alias).unwrap(), before[2]);
            assert!(!default_path().unwrap().exists());
        });
    }
}
