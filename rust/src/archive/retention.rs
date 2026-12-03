//! Managed media is created here. No existing segment implies ownership.

use super::{
    ArchiveError, ImportOutcome, Result, RetentionOutcome, Store, now_ms, row_to_window,
    sha256_reader,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek};
use std::mem::{MaybeUninit, size_of, size_of_val};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, LocalFree};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FileIdInfo, GetDriveTypeW,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    SetFileInformationByHandle,
};

pub(super) const SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS archive_media_root (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        database_path TEXT NOT NULL,
        database_identity TEXT NOT NULL,
        directory_name TEXT NOT NULL,
        directory_identity TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS managed_media (
        window_id TEXT PRIMARY KEY REFERENCES windows(id) ON DELETE CASCADE,
        segment_id TEXT NOT NULL UNIQUE,
        file_name TEXT NOT NULL UNIQUE,
        file_identity TEXT NOT NULL UNIQUE,
        bytes INTEGER NOT NULL CHECK(bytes >= 0),
        sha256 TEXT NOT NULL,
        pending INTEGER NOT NULL DEFAULT 0 CHECK(pending IN (0, 1))
    );
"#;

const ROOT_PREFIX: &str = "archive-media-";
const FILE_PREFIX: &str = "media-";
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

fn invalid(reason: impl Into<String>) -> ArchiveError {
    ArchiveError::Invalid(reason.into())
}

fn id(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 16];
    if unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } < 0
    {
        return Err(invalid("could not allocate a managed archive identity"));
    }
    Ok(format!("{prefix}{}", hex(&bytes)))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to String");
    }
    result
}

fn generated_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|tail| {
        let (key, extension) = tail.split_once('.').unwrap_or((tail, ""));
        key.len() == 32
            && key.bytes().all(|b| b.is_ascii_hexdigit())
            && (key.len() == tail.len() || (prefix == FILE_PREFIX && valid_extension(extension)))
    })
}

fn valid_extension(extension: &str) -> bool {
    (1..=12).contains(&extension.len()) && extension.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("managed archive paths must be valid Unicode"))
}

fn file_options(access: u32, share: u32) -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    options
}

fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = MaybeUninit::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

fn identity(file: &File, info: &BY_HANDLE_FILE_INFORMATION) -> Result<String> {
    let mut id = MaybeUninit::<FILE_ID_INFO>::uninit();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            id.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let id = unsafe { id.assume_init() };
    if id.FileId.Identifier == [0; 16] {
        return Err(invalid(
            "filesystem provides no stable archive file identity",
        ));
    }
    Ok(format!(
        "{:016x}:{}:{:08x}{:08x}",
        id.VolumeSerialNumber,
        hex(&id.FileId.Identifier),
        info.ftCreationTime.dwHighDateTime,
        info.ftCreationTime.dwLowDateTime
    ))
}

fn check_kind(info: &BY_HANDLE_FILE_INFORMATION, directory: bool) -> Result<()> {
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(invalid(
            "managed archive entry is linked, shared, or not an ordinary file or directory",
        ));
    }
    Ok(())
}

fn is_local(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return false;
    };
    let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    path.is_absolute() && matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 6)
}

fn final_path(file: &File) -> Result<PathBuf> {
    let mut path = vec![0u16; 512];
    loop {
        let count = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                0,
            )
        } as usize;
        if count == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if count > 32_767 {
            return Err(invalid("managed archive path exceeds the Windows limit"));
        }
        if count < path.len() {
            let value = PathBuf::from(OsString::from_wide(&path[..count]));
            return if is_local(&value) {
                Ok(value)
            } else {
                Err(invalid("managed archive requires a local disk"))
            };
        }
        path.resize(count + 1, 0);
    }
}

fn hold_directory(path: &Path) -> Result<File> {
    let file = file_options(FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE).open(path)?;
    check_kind(&file_info(&file)?, true)?;
    Ok(file)
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        descriptor: *mut *mut std::ffi::c_void,
        length: *mut u32,
    ) -> i32;
}

fn create_private_directory(path: &Path) -> Result<()> {
    let wide: Vec<_> = path_text(path)?.encode_utf16().chain(Some(0)).collect();
    let sddl: Vec<_> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let created = unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) };
    let error = (created == 0).then(io::Error::last_os_error);
    unsafe { LocalFree(descriptor) };
    error.map_or(Ok(()), |e| Err(e.into()))
}

struct BoundRoot {
    path: PathBuf,
    _handles: Vec<File>,
}

impl BoundRoot {
    fn open(conn: &Connection, create: bool) -> Result<Self> {
        let database = conn
            .path()
            .map(Path::new)
            .ok_or_else(|| invalid("managed archive requires a database file"))?;
        if !is_local(database) {
            return Err(invalid("managed archive requires a local database file"));
        }
        let db = file_options(FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(database)?;
        let info = file_info(&db)?;
        check_kind(&info, false)?;
        let database = final_path(&db)?;
        let database_text = path_text(&database)?;
        let database_identity = identity(&db, &info)?;
        let parent = database
            .parent()
            .ok_or_else(|| invalid("database has no media parent directory"))?;

        let mut handles = vec![db];
        let parents: Vec<_> = parent.ancestors().filter(|path| path.has_root()).collect();
        for directory in parents.into_iter().rev() {
            handles.push(hold_directory(directory)?);
        }
        let pinned_db = file_options(FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&database)?;
        let pinned_info = file_info(&pinned_db)?;
        check_kind(&pinned_info, false)?;
        if identity(&pinned_db, &pinned_info)? != database_identity {
            return Err(invalid(
                "archive database changed while binding managed storage",
            ));
        }

        let owner = conn
            .query_row(
                "SELECT database_path, database_identity, directory_name, directory_identity
             FROM archive_media_root WHERE singleton=1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let (path, root) = if let Some((owner_path, owner_id, name, root_id)) = owner {
            if owner_path != database_text
                || owner_id != database_identity
                || !generated_name(&name, ROOT_PREFIX)
            {
                return Err(invalid(
                    "managed media belongs to a different archive database",
                ));
            }
            let path = parent.join(name);
            let root = hold_directory(&path)?;
            if identity(&root, &file_info(&root)?)? != root_id || final_path(&root)? != path {
                return Err(invalid("archive private media directory was replaced"));
            }
            (path, root)
        } else {
            if !create
                || conn.query_row("SELECT EXISTS(SELECT 1 FROM managed_media)", [], |row| {
                    row.get::<_, bool>(0)
                })?
            {
                return Err(invalid("archive private media ownership is missing"));
            }
            let name = id(ROOT_PREFIX)?;
            let path = parent.join(&name);
            create_private_directory(&path)?;
            let root = hold_directory(&path)?;
            if final_path(&root)? != path {
                return Err(invalid("archive private media directory is not confined"));
            }
            conn.execute(
                "INSERT INTO archive_media_root VALUES (1, ?1, ?2, ?3, ?4)",
                params![
                    database_text,
                    database_identity,
                    name,
                    identity(&root, &file_info(&root)?)?
                ],
            )?;
            (path, root)
        };
        handles.push(root);
        Ok(Self {
            path,
            _handles: handles,
        })
    }

    fn media_path(&self, name: &str) -> Result<PathBuf> {
        if !generated_name(name, FILE_PREFIX) {
            return Err(invalid("unrecognized name in managed media receipt"));
        }
        Ok(self.path.join(name))
    }
}

struct ImportFile<'a> {
    original: &'a Path,
    title: &'a str,
    duration_ms: i64,
    bytes: i64,
    hash: &'a str,
}

impl ImportFile<'_> {
    fn index(&self, conn: &Connection, path: &str) -> Result<(ImportOutcome, String)> {
        let window_id = id("win_")?;
        let source_id = id("src_")?;
        let segment_id = id("seg_")?;
        let now = now_ms();
        let name = self
            .original
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(self.title);
        conn.execute(
            "INSERT INTO windows (id, origin, title, started_at, ended_at, state, revision, source_hash, created_at, updated_at)
             VALUES (?1, 'import', ?2, ?3, ?3, 'complete', 2, ?4, ?3, ?3)",
            params![window_id, self.title, now, self.hash],
        )?;
        conn.execute(
            "INSERT INTO sources (id, window_id, kind, display_name, exe_path, state, started_at, ended_at)
             VALUES (?1, ?2, 'file', ?3, ?4, 'complete', ?5, ?5)",
            params![source_id, window_id, name, self.original.to_str(), now],
        )?;
        conn.execute(
            "INSERT INTO coverage (window_id, source_id, state, started_at, ended_at, gap_ms)
             VALUES (?1, ?2, 'complete', ?3, ?3, 0)",
            params![window_id, source_id, now],
        )?;
        conn.execute(
            "INSERT INTO segments (id, window_id, source_id, seq, path, start_ms, duration_ms, bytes, sha256, state, created_at)
             VALUES (?1, ?2, ?3, 0, ?4, 0, ?5, ?6, ?7, 'complete', ?8)",
            params![segment_id, window_id, source_id, path, self.duration_ms, self.bytes, self.hash, now],
        )?;
        let window = conn.query_row(WINDOW_BY_ID, [&window_id], row_to_window)?;
        Ok((
            ImportOutcome {
                window,
                duplicate: false,
            },
            segment_id,
        ))
    }
}

const WINDOW_BY_ID: &str =
    "SELECT id, origin, title, started_at, ended_at, state, revision, source_hash,
                            folder, created_at, updated_at FROM windows WHERE id=?1";

impl Store {
    /// Ownership is opt-in. An existing source hash never acquires a receipt.
    pub fn import_managed_copy(
        &self,
        path: impl AsRef<Path>,
        title: &str,
        duration_ms: i64,
    ) -> Result<ImportOutcome> {
        self.import_file_in_mode(path.as_ref(), title, duration_ms, true)
    }

    pub(super) fn import_file_in_mode(
        &self,
        path: &Path,
        title: &str,
        duration_ms: i64,
        managed: bool,
    ) -> Result<ImportOutcome> {
        let mut source = if managed {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(path)?
        } else {
            File::open(path)?
        };
        let metadata = source.metadata()?;
        if !metadata.is_file() {
            return Err(invalid("import needs a regular file"));
        }
        let bytes =
            i64::try_from(metadata.len()).map_err(|_| invalid("import file is too large"))?;
        let hash = sha256_reader(&mut source)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id FROM windows WHERE source_hash=?1 LIMIT 1",
                [&hash],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            return Ok(ImportOutcome {
                window: tx.query_row(WINDOW_BY_ID, [existing], row_to_window)?,
                duplicate: true,
            });
        }
        let input = ImportFile {
            original: path,
            title,
            duration_ms,
            bytes,
            hash: &hash,
        };
        if !managed {
            let reference = std::path::absolute(path)?;
            let (outcome, _) = input.index(&tx, &reference.to_string_lossy())?;
            tx.commit()?;
            return Ok(outcome);
        }

        let root = BoundRoot::open(&tx, true)?;
        let mut filename = id(FILE_PREFIX)?;
        if let Some(extension) = path
            .extension()
            .and_then(|value| value.to_str())
            .filter(|ext| valid_extension(ext))
        {
            filename.push('.');
            filename.push_str(extension);
        }
        let destination = root.media_path(&filename)?;
        let mut copy = file_options(GENERIC_READ | GENERIC_WRITE | DELETE, 0)
            .read(true)
            .write(true)
            .create_new(true)
            .open(&destination)?;
        let indexed = (|| {
            let info = file_info(&copy)?;
            check_kind(&info, false)?;
            if final_path(&copy)? != destination {
                return Err(invalid("new managed file is not confined"));
            }
            source.rewind()?;
            let copied = io::copy(&mut source, &mut copy)?;
            copy.sync_all()?;
            copy.rewind()?;
            if copied != bytes as u64
                || copy.metadata()?.len() != copied
                || sha256_reader(&mut copy)? != hash
            {
                return Err(invalid("managed copy differs from its original"));
            }
            let (outcome, segment_id) = input.index(&tx, path_text(&destination)?)?;
            tx.execute(
                "INSERT INTO managed_media (window_id, segment_id, file_name, file_identity, bytes, sha256)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![outcome.window.id, segment_id, filename, identity(&copy, &file_info(&copy)?)?, bytes, hash],
            )?;
            Ok(outcome)
        })();
        match indexed {
            Ok(outcome) => {
                tx.commit()?;
                Ok(outcome)
            }
            Err(error) => {
                if file_info(&copy).is_ok_and(|info| check_kind(&info, false).is_ok())
                    && final_path(&copy).is_ok_and(|path| path == destination)
                {
                    let _ = mark_delete(&copy);
                }
                Err(error)
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct Receipt {
    segment: String,
    name: String,
    identity: String,
    bytes: i64,
    hash: String,
    pending: bool,
}

impl Receipt {
    fn read(conn: &Connection, window: &str) -> Result<Option<Self>> {
        Ok(conn.query_row(
            "SELECT segment_id, file_name, file_identity, bytes, sha256, pending FROM managed_media WHERE window_id=?1",
            [window],
            |row| Ok(Self { segment: row.get(0)?, name: row.get(1)?, identity: row.get(2)?, bytes: row.get(3)?, hash: row.get(4)?, pending: row.get(5)? }),
        ).optional()?)
    }
}

// Both the declared window and actual turn are guards for older citation/evidence rows.
const ELIGIBLE: &str = r#"
    SELECT EXISTS (
        SELECT 1 FROM windows w WHERE w.id=?1 AND w.state='complete' AND w.ended_at IS NOT NULL
          AND w.source_hash=?3
          AND EXISTS (SELECT 1 FROM sources s WHERE s.window_id=w.id)
          AND NOT EXISTS (
              SELECT 1 FROM sources s LEFT JOIN coverage c ON c.window_id=w.id AND c.source_id=s.id
              WHERE s.window_id=w.id AND (s.state!='complete' OR s.ended_at IS NULL
                OR c.state IS NOT 'complete' OR c.started_at IS NULL OR c.ended_at IS NULL
                OR c.gap_ms!=0 OR c.error IS NOT NULL
                OR NOT EXISTS (SELECT 1 FROM segments a WHERE a.source_id=s.id AND a.window_id=w.id))
          )
          AND EXISTS (SELECT 1 FROM segments a WHERE a.window_id=w.id AND a.id=?4)
          AND NOT EXISTS (
              SELECT 1 FROM segments a LEFT JOIN sources s ON s.id=a.source_id AND s.window_id=w.id
              WHERE a.window_id=w.id AND (s.id IS NULL OR a.path!=?2 OR a.sha256!=?3 OR a.state!='complete')
          )
          AND NOT EXISTS (SELECT 1 FROM note_sources n WHERE n.window_id=w.id
              OR n.turn_id IN (SELECT id FROM turns WHERE window_id=w.id))
          AND NOT EXISTS (SELECT 1 FROM note_citation_history n WHERE n.window_id=w.id
              OR n.turn_id IN (SELECT id FROM turns WHERE window_id=w.id))
          AND NOT EXISTS (SELECT 1 FROM voice_samples v WHERE v.window_id=w.id
              OR v.turn_id IN (SELECT id FROM turns WHERE window_id=w.id))
          AND NOT EXISTS (SELECT 1 FROM people_voice_evidence v WHERE v.window_id=w.id AND v.state<>'forgotten')
          AND NOT EXISTS (SELECT 1 FROM match_suggestions m WHERE m.window_id=w.id
              OR m.turn_id IN (SELECT id FROM turns WHERE window_id=w.id))
          AND NOT EXISTS (
              SELECT 1 FROM (
                  SELECT window_id, CASE WHEN json_valid(payload) THEN
                      CASE WHEN json_type(payload,'$.window_id')='text' THEN
                          NULLIF(json_extract(payload,'$.window_id'),'') END END AS payload_window
                  FROM jobs WHERE state NOT IN ('done','failed')
              ) j WHERE j.window_id=w.id OR j.payload_window=w.id
                     OR (j.window_id IS NULL AND j.payload_window IS NULL)
          )
    )
"#;

fn may_reclaim(conn: &Connection, window: &str, receipt: &Receipt, path: &Path) -> Result<bool> {
    Ok(conn.query_row(
        ELIGIBLE,
        params![window, path_text(path)?, receipt.hash, receipt.segment],
        |row| row.get(0),
    )?)
}

fn has_external_reference(
    conn: &Connection,
    window: &str,
    owned_path: &Path,
    owned_id: &str,
) -> Result<bool> {
    let mut statement = conn.prepare("SELECT DISTINCT path FROM segments WHERE window_id!=?1")?;
    let mut rows = statement.query([window])?;
    while let Some(row) = rows.next()? {
        let indexed = row.get::<_, String>(0)?;
        let path = Path::new(&indexed);
        // The original working directory of a legacy relative reference is unknown.
        if !path.is_absolute() {
            return Ok(true);
        }
        if path == owned_path {
            return Ok(true);
        }
        match reference_identity(path) {
            Ok(id) if id == owned_id => return Ok(true),
            Ok(_) => {}
            Err(ArchiveError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
            // An unresolved alias is not proof that the file is unshared.
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

fn reference_identity(path: &Path) -> Result<String> {
    if !is_local(path) {
        return Err(invalid(
            "cannot rule out a nonlocal reference to managed media",
        ));
    }
    let parents: Vec<_> = path
        .ancestors()
        .skip(1)
        .filter(|path| path.has_root())
        .collect();
    let mut handles = Vec::new();
    for directory in parents.into_iter().rev() {
        handles.push(hold_directory(directory)?);
    }
    let file = file_options(FILE_READ_ATTRIBUTES, SHARE_ALL).open(path)?;
    let info = file_info(&file)?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(invalid(
            "cannot rule out a linked reference to managed media",
        ));
    }
    identity(&file, &info)
}

fn verify_file(file: &File, path: &Path, receipt: &Receipt) -> Result<i64> {
    let info = file_info(file)?;
    check_kind(&info, false)?;
    let bytes =
        i64::try_from(file.metadata()?.len()).map_err(|_| invalid("managed media is too large"))?;
    if identity(file, &info)? != receipt.identity
        || final_path(file)? != path
        || bytes != receipt.bytes
    {
        return Err(invalid("managed media file identity or length changed"));
    }
    Ok(bytes)
}

fn mark_delete(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // Use the verified handle, not an unlink by name after verification.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            size_of_val(&disposition) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

enum SweepStep {
    Kept,
    Protected,
    Removed(i64),
}

fn usage(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(bytes),0) FROM managed_media",
        [],
        |row| row.get(0),
    )?)
}

impl Store {
    /// The CLI holds the recorder lock. Each filesystem action rechecks all guards
    /// inside a SQLite write transaction, after its intent has been committed.
    pub fn enforce_quota(&self, quota_bytes: i64) -> Result<RetentionOutcome> {
        let mut outcome = RetentionOutcome {
            removed_windows: 0,
            removed_bytes: 0,
            remaining_managed_bytes: 0,
            protected_bytes: 0,
            quota_met: true,
            failures: Vec::new(),
        };
        if quota_bytes <= 0 {
            return Ok(outcome);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let candidates = {
            let mut statement = tx.prepare(
                "SELECT m.window_id, m.bytes FROM managed_media m LEFT JOIN windows w ON w.id=m.window_id
                 ORDER BY w.started_at, w.created_at, m.window_id",
            )?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if candidates.is_empty() {
            return Ok(outcome);
        }
        outcome.remaining_managed_bytes = usage(&tx)?;
        let root = BoundRoot::open(&tx, false);
        tx.commit()?;
        let root = match root {
            Ok(root) => root,
            Err(error) => {
                outcome.protected_bytes = outcome.remaining_managed_bytes;
                outcome.quota_met = outcome.remaining_managed_bytes <= quota_bytes;
                outcome.failures.push(error.to_string());
                return Ok(outcome);
            }
        };
        for (window, reserved) in candidates {
            match self.sweep_window(&root, &window, quota_bytes) {
                Ok(SweepStep::Kept) => {}
                Ok(SweepStep::Protected) => outcome.protected_bytes += reserved,
                Ok(SweepStep::Removed(bytes)) => {
                    outcome.removed_windows += 1;
                    outcome.removed_bytes += bytes;
                }
                Err(error) => {
                    outcome.protected_bytes += reserved;
                    outcome.failures.push(format!("{window}: {error}"));
                }
            }
        }
        outcome.remaining_managed_bytes = usage(&self.conn)?;
        outcome.quota_met = outcome.remaining_managed_bytes <= quota_bytes;
        Ok(outcome)
    }

    fn sweep_window(&self, root: &BoundRoot, window: &str, quota: i64) -> Result<SweepStep> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(mut receipt) = Receipt::read(&tx, window)? else {
            return Ok(SweepStep::Kept);
        };
        let path = root.media_path(&receipt.name)?;
        let eligible = may_reclaim(&tx, window, &receipt, &path)?
            && !has_external_reference(&tx, window, &path, &receipt.identity)?;
        // A previously interrupted intent is inspected even if now under quota.
        if !eligible && !receipt.pending {
            return Ok(SweepStep::Protected);
        }
        let remove = eligible && usage(&tx)? > quota;
        let access = if remove {
            GENERIC_READ | DELETE
        } else {
            GENERIC_READ
        };
        let share = if remove { 0 } else { FILE_SHARE_READ };
        let opened = (|| {
            let mut file = file_options(access, share).open(&path)?;
            let bytes = verify_file(&file, &path, &receipt)?;
            if sha256_reader(&mut file)? != receipt.hash {
                return Err(invalid("managed media digest changed"));
            }
            Ok((file, bytes))
        })();
        let (file, bytes) = match opened {
            Ok(value) => value,
            Err(error) if receipt.pending => {
                return Err(invalid(format!(
                    "pending managed removal is unconfirmed; window kept: {error}"
                )));
            }
            Err(ArchiveError::Invalid(_)) => return Ok(SweepStep::Protected),
            Err(ArchiveError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SweepStep::Protected);
            }
            Err(error) => return Err(error),
        };
        if !remove {
            if receipt.pending {
                tx.execute(
                    "UPDATE managed_media SET pending=0 WHERE window_id=?1",
                    [window],
                )?;
                tx.commit()?;
            }
            return Ok(if eligible {
                SweepStep::Kept
            } else {
                SweepStep::Protected
            });
        }
        tx.execute(
            "UPDATE managed_media SET pending=1 WHERE window_id=?1",
            [window],
        )?;
        tx.commit()?;
        receipt.pending = true;

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if Receipt::read(&tx, window)?.as_ref() != Some(&receipt) {
            return Err(invalid(
                "managed receipt changed after recording removal intent",
            ));
        }
        let eligible = may_reclaim(&tx, window, &receipt, &path)?
            && !has_external_reference(&tx, window, &path, &receipt.identity)?;
        if !eligible || usage(&tx)? <= quota {
            tx.execute(
                "UPDATE managed_media SET pending=0 WHERE window_id=?1",
                [window],
            )?;
            tx.commit()?;
            return Ok(if eligible {
                SweepStep::Kept
            } else {
                SweepStep::Protected
            });
        }
        tx.execute("DELETE FROM turns_fts WHERE window_id=?1 OR turn_id IN (SELECT id FROM turns WHERE window_id=?1)", [window])?;
        tx.execute("DELETE FROM window_events WHERE window_id=?1", [window])?;
        tx.execute(
            "DELETE FROM jobs WHERE window_id=?1 AND state IN ('done','failed')",
            [window],
        )?;
        if tx.execute("DELETE FROM windows WHERE id=?1", [window])? != 1 {
            return Err(invalid("window disappeared before managed cleanup"));
        }
        verify_file(&file, &path, &receipt)?;
        mark_delete(&file)?;
        drop(file);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(invalid("cannot confirm removal of managed media entry")),
        }
        // If commit fails, the durable intent and window survive. A retry never
        // assumes a now-missing entry was removed by this operation or credits it.
        tx.commit()?;
        Ok(SweepStep::Removed(bytes))
    }
}
