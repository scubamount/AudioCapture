//! Durable archive records and the queue that keeps them current.
//!
//! The archive is the source of truth for windows, per-source coverage,
//! segments, transcripts, people, notes, and analysis work. Audio files stay
//! on disk; SQLite holds the index and the durable job queue.

mod browse;
mod catchup;
mod folder;
mod retention;
mod topics;
pub use topics::{TopicPassage, TopicSummary};
pub mod voices;
use folder::{
    AdmissionPolicy, DirectoryIdentity, EntryRole, MAX_VISITED_DIRECTORIES, directory_identity,
    mark_directory_seen,
};
mod export;
pub use export::{ExportArchiveOutcome, ExportOutcome, ExportStatus};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, ArchiveError>;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub enum ArchiveError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    NotFound(String),
    Invalid(String),
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(error) => write!(f, "library database error: {error}"),
            Self::Io(error) => write!(f, "library file error: {error}"),
            Self::NotFound(what) => write!(f, "library record not found: {what}"),
            Self::Invalid(what) => write!(f, "invalid library operation: {what}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

impl From<rusqlite::Error> for ArchiveError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}

impl From<std::io::Error> for ArchiveError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn new_id(prefix: &str) -> String {
    let counter = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{:x}_{counter:x}", now_ms())
}

/// Windows releases the exclusive handle if the recorder crashes. Never truncate a lock file.
pub fn lock_recorder(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut name = path.as_os_str().to_owned();
    name.push(".recorder.lock");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(name).map_err(|e|if e.raw_os_error()==Some(32){ArchiveError::Invalid("Another recorder is using this library. Open its existing window or choose a different library.".into())}else{e.into()})
}

pub fn default_archive_path() -> Result<PathBuf> {
    crate::library::archive_path().map_err(ArchiveError::Invalid)
}

const ARCHIVE_APPLICATION: i64 = 0x4155_4350; // AUCP
const ARCHIVE_IDENTITY_VERSION: i64 = 2;
const ARCHIVE_VERSION: i64 = 3;

/// The library identity is not a pathname or a person identifier. A database
/// gets a single random version-4 UUID when it is first initialized/upgraded.
pub fn valid_library_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => b == b'4',
            19 => matches!(b, b'8' | b'9' | b'a' | b'b'),
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

fn read_library_id(conn: &Connection) -> Result<String> {
    let id: String = conn.query_row(
        "SELECT library_uuid FROM archive_identity WHERE singleton=1 AND typeof(library_uuid)='text'
         AND length(library_uuid)=36 AND NOT EXISTS(SELECT 1 FROM archive_identity WHERE singleton<>1)",
        [], |r| r.get(0),
    ).optional()?.filter(|id: &String| valid_library_id(id))
        .ok_or_else(|| ArchiveError::Invalid("Library has no valid persistent library identity.".into()))?;
    Ok(id)
}

pub(crate) fn validate_bound_archive_schema(conn: &Connection, expected: &str) -> Result<()> {
    if !valid_library_id(expected)
        || archive_schema_version(conn)? < ARCHIVE_IDENTITY_VERSION
        || read_library_id(conn)? != expected
    {
        return Err(ArchiveError::Invalid(
            "The selected library does not match the approved library. No records were changed."
                .into(),
        ));
    }
    Ok(())
}

/// A probe never creates a schema, changes journal mode, or reads archived content.
pub(crate) fn validate_archive_schema(conn: &Connection) -> Result<()> {
    if archive_schema_version(conn)? >= ARCHIVE_IDENTITY_VERSION {
        read_library_id(conn)?;
    }
    Ok(())
}

fn archive_schema_version(conn: &Connection) -> Result<i64> {
    let invalid = || {
        ArchiveError::Invalid("Not a supported Audio Capture library. No changes were made.".into())
    };
    let app: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let header: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if header > ARCHIVE_VERSION {
        return Err(ArchiveError::Invalid(format!(
            "This library uses a newer database version ({header}). No changes were made."
        )));
    }
    if (app != 0 && app != ARCHIVE_APPLICATION) || header < 0 {
        return Err(invalid());
    }
    let tables: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN
         ('schema_version','windows','sources','segments','transcripts','turns','people',
          'person_revisions','voice_samples','match_suggestions','merges')",
        [],
        |r| r.get(0),
    )?;
    if tables != 11 {
        return Err(invalid());
    }
    let (n, version, integers): (i64, Option<i64>, i64) = conn.query_row(
        "SELECT count(*), min(version), count(CASE WHEN typeof(version)='integer' THEN 1 END) FROM schema_version",
        [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    if let Some(v) = version.filter(|&v| v > ARCHIVE_VERSION) {
        return Err(ArchiveError::Invalid(format!(
            "This library uses a newer database version ({v}). No changes were made."
        )));
    }
    let version = version
        .filter(|v| (1..=ARCHIVE_VERSION).contains(v))
        .ok_or_else(invalid)?;
    if n != 1
        || integers != 1
        || (header != 0 && header != version)
        || (version >= ARCHIVE_IDENTITY_VERSION
            && (app != ARCHIVE_APPLICATION || header != version))
    {
        return Err(invalid());
    }
    // Structural signature of the original unmarked v1 database (folder was additive).
    conn.prepare(
        "SELECT w.id,w.origin,w.started_at,w.source_hash,s.id,s.kind,s.display_name,
        a.seq,a.sha256,t.revision,t.engine,u.source_id,u.person_id,u.start_ms,p.display_name,
        p.state,p.revision,r.action,v.embedding,v.quality,m.score,g.detail
        FROM windows w,sources s,segments a,transcripts t,turns u,people p,person_revisions r,
        voice_samples v,match_suggestions m,merges g LIMIT 0",
    )?;
    if version >= ARCHIVE_IDENTITY_VERSION {
        conn.prepare("SELECT e.model_id,e.first_frame,e.end_frame,e.pcm,e.pcm_digest,e.embedding,e.revision,h.action,
            i.session,i.interval,i.origin,i.cutoff,f.end_frame,p.example_id,s.ordinal,a.owner,c.samples,c.vector_sum
            FROM people_voice_evidence e,people_voice_history h,people_live_intervals i,people_live_turns f,
            people_voice_passages p,people_live_sources s,people_voice_assignments a,people_voice_profiles c LIMIT 0")?;
    }
    if version >= 3 {
        catchup::validate_schema(conn)?;
    }
    if version >= 3 {
        topics::validate_schema(conn)?;
    }
    Ok(version)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowState {
    Recording,
    Complete,
    Partial,
    Failed,
}

impl WindowState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "recording" => Ok(Self::Recording),
            "complete" => Ok(Self::Complete),
            "partial" => Ok(Self::Partial),
            "failed" => Ok(Self::Failed),
            other => Err(ArchiveError::Invalid(format!(
                "unknown window state {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Process,
    System,
    Microphone,
    File,
    Unknown,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::System => "system",
            Self::Microphone => "microphone",
            Self::File => "file",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "process" => Self::Process,
            "system" => Self::System,
            "microphone" => Self::Microphone,
            "file" => Self::File,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageState {
    Pending,
    Running,
    Complete,
    Partial,
    Silent,
    SourceEnded,
    DeviceLost,
    Ambiguous,
    Failed,
}

impl CoverageState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Silent => "silent",
            Self::SourceEnded => "source_ended",
            Self::DeviceLost => "device_lost",
            Self::Ambiguous => "ambiguous",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            "silent" => Self::Silent,
            "source_ended" => Self::SourceEnded,
            "device_lost" => Self::DeviceLost,
            "ambiguous" => Self::Ambiguous,
            _ => Self::Failed,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Complete
                | Self::Partial
                | Self::Silent
                | Self::SourceEnded
                | Self::DeviceLost
                | Self::Failed
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Transcribe,
    Match,
    Note,
    Import,
    Export,
    Retention,
    Backup,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transcribe => "transcribe",
            Self::Match => "match",
            Self::Note => "note",
            Self::Import => "import",
            Self::Export => "export",
            Self::Retention => "retention",
            Self::Backup => "backup",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "transcribe" => Self::Transcribe,
            "match" => Self::Match,
            "note" => Self::Note,
            "import" => Self::Import,
            "export" => Self::Export,
            "retention" => Self::Retention,
            "backup" => Self::Backup,
            _ => Self::Transcribe,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Done,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "done" => Self::Done,
            _ => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonState {
    Confirmed,
    Inferred,
    Suggested,
    Unknown,
}

impl PersonState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Inferred => "inferred",
            Self::Suggested => "suggested",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "confirmed" => Self::Confirmed,
            "inferred" => Self::Inferred,
            "suggested" => Self::Suggested,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteState {
    Current,
    Stale,
}

impl NoteState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Stale => "stale",
        }
    }

    pub fn parse(value: &str) -> Self {
        if value == "stale" {
            Self::Stale
        } else {
            Self::Current
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub id: String,
    pub origin: String,
    pub title: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub state: WindowState,
    pub revision: i64,
    pub source_hash: Option<String>,
    pub folder: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub id: String,
    pub window_id: String,
    pub kind: SourceKind,
    pub display_name: String,
    pub exe_path: Option<String>,
    pub pid: Option<u32>,
    pub process_created_at: Option<i64>,
    pub endpoint_id: Option<String>,
    pub state: CoverageState,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub window_id: String,
    pub source_id: String,
    pub state: CoverageState,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub gap_ms: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub id: String,
    pub window_id: String,
    pub source_id: String,
    pub seq: i64,
    pub path: String,
    pub start_ms: i64,
    pub duration_ms: i64,
    pub bytes: i64,
    pub sha256: String,
    pub state: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    pub key: String,
    pub kind: JobKind,
    pub payload: String,
    pub state: JobState,
    pub attempts: i64,
    pub max_attempts: i64,
    pub lease_until: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub id: String,
    pub transcript_id: String,
    pub window_id: String,
    pub source_id: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub confidence: Option<f64>,
    pub person_id: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub id: String,
    pub window_id: String,
    pub revision: i64,
    pub engine: String,
    pub model: Option<String>,
    pub state: String,
    pub created_at: i64,
    pub turns: Vec<Turn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub turn_id: String,
    pub window_id: String,
    pub source_id: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub rank: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    pub display_name: String,
    pub state: PersonState,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub id: String,
    pub window_id: String,
    pub turn_id: String,
    pub person_id: String,
    pub score: f64,
    pub state: String,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub body: String,
    pub state: NoteState,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteSource {
    pub note_id: String,
    pub window_id: String,
    pub turn_id: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorIssue {
    pub kind: String,
    pub window_id: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    pub window: Window,
    pub duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionOutcome {
    pub removed_windows: usize,
    pub removed_bytes: i64,
    /// Outstanding receipts remain charged at their verified import lengths.
    pub remaining_managed_bytes: i64,
    pub protected_bytes: i64,
    pub quota_met: bool,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFolderOutcome {
    pub imported: usize,
    pub duplicates: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRecord {
    pub id: String,
    pub from_id: String,
    pub into_id: String,
    pub from_name: String,
    pub from_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MergeDetail {
    samples: Vec<String>,
    turns: Vec<String>,
    suggestions: Vec<String>,
    #[serde(default)]
    suggestion_states: HashMap<String, (String, Option<i64>)>,
    #[serde(default)]
    voices: Vec<(String, i64)>,
    #[serde(default)]
    turn_decisions: HashMap<String, i64>,
    #[serde(default)]
    collisions: Vec<SavedSuggestion>,
    #[serde(default)]
    from_revision: i64,
    #[serde(default)]
    from_created_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedSuggestion {
    id: String,
    window: String,
    turn: String,
    score: f64,
    state: String,
    created: i64,
    decided: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub struct NewSegment<'a> {
    pub window_id: &'a str,
    pub source_id: &'a str,
    pub seq: i64,
    pub path: &'a str,
    pub start_ms: i64,
    pub duration_ms: i64,
    pub bytes: i64,
    pub sha256: &'a str,
}

pub struct NewTurn<'a> {
    pub source_id: Option<&'a str>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: &'a str,
    pub confidence: Option<f64>,
    pub person_id: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct TranscriptCue {
    pub source_id: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

pub struct NewNoteSource<'a> {
    pub window_id: &'a str,
    pub turn_id: &'a str,
    pub start_ms: i64,
    pub end_ms: i64,
}

pub struct Store {
    conn: Connection,
    path: Option<PathBuf>,
    live_write: Option<LiveWriteGuard>,
}

/// One grant's shared write budget. Stop can shorten it from another thread
/// even after an example was dequeued or its SQLite transaction started.
#[derive(Clone)]
pub struct LiveWriteGuard(Arc<LiveWriteClock>);

struct LiveWriteClock {
    start: Instant,
    cutoff_ns: [AtomicU64; 3],
    canceled: AtomicBool,
}

#[derive(Clone, Copy)]
enum WritePhase {
    Example,
    Import,
    Link,
}

impl Default for LiveWriteGuard {
    fn default() -> Self {
        Self(Arc::new(LiveWriteClock {
            start: Instant::now(),
            cutoff_ns: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            canceled: AtomicBool::new(false),
        }))
    }
}

impl LiveWriteGuard {
    fn tick(&self, time: Instant) -> u64 {
        time.saturating_duration_since(self.0.start)
            .as_nanos()
            .min(u128::from(u64::MAX - 1)) as u64
    }

    pub fn set_deadlines(
        &self,
        examples_until: Instant,
        import_until: Instant,
        link_until: Instant,
    ) {
        // Repeated Stop/abandon notifications must never renew the grant.
        for (slot, at) in self
            .0
            .cutoff_ns
            .iter()
            .zip([examples_until, import_until, link_until])
        {
            slot.fetch_min(self.tick(at), Ordering::AcqRel);
        }
    }

    pub fn cancel(&self) {
        self.0.canceled.store(true, Ordering::Release);
    }

    fn remaining(&self, phase: WritePhase) -> Duration {
        if self.0.canceled.load(Ordering::Acquire) {
            return Duration::ZERO;
        }
        let cutoff = self.0.cutoff_ns[phase as usize].load(Ordering::Acquire);
        Duration::from_nanos(cutoff.saturating_sub(self.tick(Instant::now())))
    }
}

const STORE_BUSY: Duration = Duration::from_secs(5);
const LIVE_BUSY_SLICE: Duration = Duration::from_millis(10);

/// Per-operation hooks. This binding precedes the transaction binding in the
/// caller, so every failure rolls the transaction back before removing them.
struct LiveWriteScope<'a> {
    conn: &'a Connection,
    guard: Option<&'a LiveWriteGuard>,
    phase: WritePhase,
}

impl<'a> LiveWriteScope<'a> {
    fn new(store: &'a Store, phase: WritePhase) -> Result<Self> {
        let scope = Self {
            conn: &store.conn,
            guard: store.live_write.as_ref(),
            phase,
        };
        scope.check()?;
        if let Some(guard) = scope.guard {
            let progress = guard.clone();
            scope
                .conn
                .progress_handler(1000, Some(move || progress.remaining(phase).is_zero()));
            let fence = guard.clone();
            scope
                .conn
                .commit_hook(Some(move || fence.remaining(phase).is_zero()));
        }
        Ok(scope)
    }

    fn check(&self) -> Result<()> {
        if self
            .guard
            .is_some_and(|g| g.remaining(self.phase).is_zero())
        {
            Err(ArchiveError::Invalid(
                "Live library write canceled or its Stop budget expired.".into(),
            ))
        } else {
            Ok(())
        }
    }

    fn begin(&self) -> Result<rusqlite::Transaction<'a>> {
        let conn = self.conn;
        let Some(guard) = self.guard else {
            return Ok(rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?);
        };
        let start = Instant::now();
        loop {
            self.check()?;
            let left = guard
                .remaining(self.phase)
                .min(STORE_BUSY.saturating_sub(start.elapsed()));
            // Never hand SQLite the whole, potentially stale, pre-Stop wait.
            // Only retry BEGIN IMMEDIATE, which has not run any mutation yet.
            conn.busy_timeout(left.min(LIVE_BUSY_SLICE))?;
            match rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            ) {
                Ok(tx) => {
                    self.check()?;
                    return Ok(tx);
                }
                Err(e)
                    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                        && start.elapsed() < STORE_BUSY =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn commit(&self, tx: rusqlite::Transaction<'_>) -> Result<()> {
        self.check()?;
        // The commit hook fences the actual SQLite commit boundary, not just
        // dispatch of COMMIT here. Fsync may still finish after an admitted commit.
        tx.commit()?;
        Ok(())
    }
}

impl Drop for LiveWriteScope<'_> {
    fn drop(&mut self) {
        if self.guard.is_some() {
            self.conn.progress_handler(0, None::<fn() -> bool>);
            self.conn.commit_hook(None::<fn() -> bool>);
            let _ = self.conn.busy_timeout(STORE_BUSY);
        }
    }
}

pub struct LiveIndexSource<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub kind: SourceKind,
    pub coverage: CoverageState,
    pub gap_ms: i64,
}

pub struct LiveIndexWindow<'a> {
    pub id: &'a str,
    pub digest: &'a str,
    pub title: &'a str,
    pub started_at: i64,
    pub ended_at: i64,
    pub complete: bool,
    pub sources: &'a [LiveIndexSource<'a>],
    pub turns: &'a [NewTurn<'a>],
}

pub struct LiveIndexOutcome {
    pub window: String,
    pub already_archived: bool,
}

/// Original sealed journal coordinates, in the same order as LiveIndexWindow::turns.
pub struct LiveIndexProvenance<'a> {
    pub session: &'a str,
    pub interval: &'a str,
    pub origin: u64,
    pub cutoff: u64,
    pub turn_frames: &'a [(u64, u64)],
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = std::path::absolute(path.as_ref())?;
        let fresh = match fs::metadata(&path) {
            Ok(file) => file.len() == 0,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e.into()),
        };
        if !fresh {
            return Self::open_existing(path);
        }
        crate::library::validate_archive_destination(&path).map_err(ArchiveError::Invalid)?;
        crate::library::no_orphan_journal(&path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        let store = Self {
            conn,
            path: Some(path),
            live_write: None,
        };
        store.configure(true, true)?;
        Ok(store)
    }

    fn verified_existing(path: &Path, expected: Option<&str>) -> Result<(PathBuf, fs::File)> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let path = std::path::absolute(path)?;
        let pin = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)?;
        // A normal SQLite read-only open can create WAL sidecars on an
        // unrelated checkpointed file. The library probe accounts for that
        // while still observing live committed WAL frames.
        match expected {
            Some(id) => crate::library::inspect_archive_bound(&path, id),
            None => crate::library::inspect_archive(&path),
        }
        .map_err(ArchiveError::Invalid)?;
        Ok((path, pin))
    }

    /// Open the approved existing archive without ever initializing a replacement.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_existing_inner(path.as_ref(), None)
    }

    /// Match the exact logical library selected at Start, not just any valid
    /// archive that now occupies the selected path. Never create or repair it.
    pub fn open_existing_bound(path: &Path, id: &str) -> Result<Self> {
        if !valid_library_id(id) {
            return Err(ArchiveError::Invalid(
                "Invalid approved library UUID.".into(),
            ));
        }
        Self::open_existing_inner(path, Some(id))
    }

    fn open_existing_inner(path: &Path, expected: Option<&str>) -> Result<Self> {
        let (path, _pin) = Self::verified_existing(path, expected)?;
        let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let store = Self {
            conn,
            path: Some(path),
            live_write: None,
        };
        if let Some(id) = expected {
            // Test this *actual writer connection* before WAL setup, migrations
            // or any write. A junction may have changed since the path probe.
            validate_bound_archive_schema(&store.conn, id)?;
            store.connection_settings()?;
        } else {
            store.configure(false, true)?;
        }
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn,
            path: None,
            live_write: None,
        };
        store.configure(true, false)?;
        Ok(store)
    }

    pub fn library_id(&self) -> Result<String> {
        read_library_id(&self.conn)
    }

    pub fn set_live_write_guard(&mut self, guard: LiveWriteGuard) {
        self.live_write = Some(guard);
    }

    fn connection_settings(&self) -> Result<()> {
        self.conn.busy_timeout(STORE_BUSY)?;
        self.conn
            .execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
        let secure_delete: i64 = self
            .conn
            .query_row("PRAGMA secure_delete=ON", [], |row| row.get(0))?;
        if secure_delete != 1 {
            return Err(ArchiveError::Invalid(
                "SQLite did not enable secure deletion for this library.".into(),
            ));
        }
        Ok(())
    }

    fn configure(&self, allow_empty: bool, wal: bool) -> Result<()> {
        self.connection_settings()?;
        self.migrate(allow_empty)?;
        if wal {
            let _: String = self
                .conn
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        Ok(())
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn migrate(&self, allow_empty: bool) -> Result<()> {
        let version = |conn: &Connection| -> Result<i64> {
            if allow_empty
                && conn.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)
                AND (SELECT application_id FROM pragma_application_id)=0
                AND (SELECT user_version FROM pragma_user_version)=0",
                    [],
                    |r| r.get::<_, bool>(0),
                )?
            {
                Ok(0)
            } else {
                archive_schema_version(conn)
            }
        };
        if version(&self.conn)? == ARCHIVE_VERSION {
            return Ok(());
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let previous = version(&tx)?;
        if previous == ARCHIVE_VERSION {
            return Ok(());
        }
        if previous < ARCHIVE_IDENTITY_VERSION {
            tx.execute_batch(
                r#"
            CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS windows (
                id TEXT PRIMARY KEY,
                origin TEXT NOT NULL,
                title TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                ended_at INTEGER,
                state TEXT NOT NULL,
                revision INTEGER NOT NULL,
                source_hash TEXT,
                folder TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS windows_started ON windows(started_at DESC);
            CREATE INDEX IF NOT EXISTS windows_hash ON windows(source_hash);
            CREATE TABLE IF NOT EXISTS sources (
                id TEXT PRIMARY KEY,
                window_id TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
                kind TEXT NOT NULL,
                display_name TEXT NOT NULL,
                exe_path TEXT,
                pid INTEGER,
                process_created_at INTEGER,
                endpoint_id TEXT,
                state TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                ended_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS coverage (
                window_id TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
                source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                state TEXT NOT NULL,
                started_at INTEGER,
                ended_at INTEGER,
                gap_ms INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                PRIMARY KEY (window_id, source_id)
            );
            CREATE TABLE IF NOT EXISTS segments (
                id TEXT PRIMARY KEY,
                window_id TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
                source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL,
                path TEXT NOT NULL,
                start_ms INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL,
                bytes INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                state TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                UNIQUE (window_id, source_id, seq)
            );
            CREATE INDEX IF NOT EXISTS segments_window ON segments(window_id, source_id, seq);
            CREATE TABLE IF NOT EXISTS transcripts (
                id TEXT PRIMARY KEY,
                window_id TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
                revision INTEGER NOT NULL,
                engine TEXT NOT NULL,
                model TEXT,
                state TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                UNIQUE (window_id, revision)
            );
            CREATE TABLE IF NOT EXISTS turns (
                id TEXT PRIMARY KEY,
                transcript_id TEXT NOT NULL REFERENCES transcripts(id) ON DELETE CASCADE,
                window_id TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
                source_id TEXT,
                start_ms INTEGER NOT NULL,
                end_ms INTEGER NOT NULL,
                text TEXT NOT NULL,
                confidence REAL,
                person_id TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS turns_window ON turns(window_id, start_ms);
            CREATE INDEX IF NOT EXISTS turns_person ON turns(person_id);
            CREATE VIRTUAL TABLE IF NOT EXISTS turns_fts USING fts5(
                text,
                turn_id UNINDEXED,
                window_id UNINDEXED
            );
            CREATE TABLE IF NOT EXISTS people (
                id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                state TEXT NOT NULL,
                revision INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS person_revisions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                person_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                action TEXT NOT NULL,
                old_name TEXT,
                new_name TEXT,
                detail TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS voice_samples (
                id TEXT PRIMARY KEY,
                person_id TEXT NOT NULL,
                window_id TEXT NOT NULL,
                turn_id TEXT NOT NULL,
                embedding TEXT NOT NULL,
                quality REAL NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS voice_samples_person ON voice_samples(person_id);
            CREATE TABLE IF NOT EXISTS match_suggestions (
                id TEXT PRIMARY KEY,
                window_id TEXT NOT NULL,
                turn_id TEXT NOT NULL,
                person_id TEXT NOT NULL,
                score REAL NOT NULL,
                state TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                decided_at INTEGER,
                UNIQUE (turn_id, person_id)
            );
            CREATE TABLE IF NOT EXISTS notes (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                state TEXT NOT NULL,
                revision INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS note_sources (
                note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
                window_id TEXT NOT NULL,
                turn_id TEXT NOT NULL,
                start_ms INTEGER NOT NULL,
                end_ms INTEGER NOT NULL,
                PRIMARY KEY (note_id, window_id, turn_id)
            );
            CREATE INDEX IF NOT EXISTS note_sources_window ON note_sources(window_id);
            CREATE TABLE IF NOT EXISTS note_revisions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                note_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                body TEXT NOT NULL,
                state TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS note_citation_history (
                note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
                revision INTEGER NOT NULL, window_id TEXT NOT NULL, turn_id TEXT NOT NULL,
                start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
                PRIMARY KEY(note_id,revision,window_id,turn_id)
            );
            CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                key TEXT NOT NULL UNIQUE,
                window_id TEXT,
                kind TEXT NOT NULL,
                payload TEXT NOT NULL,
                state TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                max_attempts INTEGER NOT NULL DEFAULT 5,
                lease_until INTEGER,
                last_error TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS jobs_state ON jobs(state, created_at);
            CREATE TABLE IF NOT EXISTS outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                topic TEXT NOT NULL,
                payload TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                delivered_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS window_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                window_id TEXT NOT NULL,
                source_id TEXT,
                kind TEXT NOT NULL,
                detail TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS merges (
                id TEXT PRIMARY KEY,
                from_id TEXT NOT NULL,
                into_id TEXT NOT NULL,
                from_name TEXT NOT NULL,
                from_state TEXT NOT NULL,
                detail TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                undone_at INTEGER
            );
            "#,
            )?;
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('windows') WHERE name='folder')",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                tx.execute("ALTER TABLE windows ADD COLUMN folder TEXT", [])?;
            }
            tx.execute_batch(retention::SCHEMA)?;
            tx.execute_batch(voices::SCHEMA)?;
            tx.execute_batch("CREATE TABLE archive_identity(
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),library_uuid TEXT NOT NULL CHECK(length(library_uuid)=36))")?;
            tx.execute("INSERT INTO archive_identity VALUES(1,lower(hex(randomblob(4))||'-'||hex(randomblob(2))
                ||'-4'||substr(hex(randomblob(2)),2)||'-'||substr('89ab',(random() & 3)+1,1)
                ||substr(hex(randomblob(2)),2)||'-'||hex(randomblob(6))))", [])?;
        } else {
            read_library_id(&tx)?;
        }
        tx.execute_batch(catchup::SCHEMA)?;
        catchup::validate_schema(&tx)?;
        topics::migrate(&tx)?;
        if tx.execute("UPDATE schema_version SET version=?1", [ARCHIVE_VERSION])? == 0 {
            tx.execute("INSERT INTO schema_version VALUES (?1)", [ARCHIVE_VERSION])?;
        }
        tx.pragma_update(None, "application_id", ARCHIVE_APPLICATION)?;
        tx.pragma_update(None, "user_version", ARCHIVE_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    pub fn create_window(&self, origin: &str, title: &str) -> Result<Window> {
        let id = new_id("win");
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO windows (id, origin, title, started_at, ended_at, state, revision, source_hash, folder, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, 1, NULL, NULL, ?4, ?4)",
            params![id, origin, title, now, WindowState::Recording.as_str()],
        )?;
        self.get_window(&id)?
            .ok_or_else(|| ArchiveError::NotFound(id))
    }

    pub fn set_window_folder(&self, id: &str, folder: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE windows SET folder = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, folder, now_ms()],
        )?;
        Ok(())
    }

    pub fn add_partial_segment(
        &self,
        window_id: &str,
        source_id: &str,
        seq: i64,
        path: &str,
        start_ms: i64,
        duration_ms: i64,
    ) -> Result<bool> {
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO segments
             (id, window_id, source_id, seq, path, start_ms, duration_ms, bytes, sha256, state, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'partial', ?10)",
            params![
                new_id("seg"),
                window_id,
                source_id,
                seq,
                path,
                start_ms,
                duration_ms,
                fs::metadata(path).map(|value| value.len() as i64).unwrap_or(0),
                sha256_file(Path::new(path)).unwrap_or_default(),
                now_ms()
            ],
        )?;
        Ok(inserted > 0)
    }

    pub fn get_window(&self, id: &str) -> Result<Option<Window>> {
        self.conn
            .query_row(
                "SELECT id, origin, title, started_at, ended_at, state, revision, source_hash, folder, created_at, updated_at
                 FROM windows WHERE id = ?1",
                [id],
                row_to_window,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_windows(&self, limit: usize) -> Result<Vec<Window>> {
        let mut statement = self.conn.prepare(
            "SELECT id, origin, title, started_at, ended_at, state, revision, source_hash, folder, created_at, updated_at
             FROM windows ORDER BY started_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], row_to_window)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn add_source(
        &self,
        window_id: &str,
        kind: SourceKind,
        display_name: &str,
        exe_path: Option<&str>,
        pid: Option<u32>,
        process_created_at: Option<i64>,
        endpoint_id: Option<&str>,
    ) -> Result<Source> {
        let id = new_id("src");
        let now = now_ms();
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO sources (id, window_id, kind, display_name, exe_path, pid, process_created_at, endpoint_id, state, started_at, ended_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
            params![
                id,
                window_id,
                kind.as_str(),
                display_name,
                exe_path,
                pid.map(i64::from),
                process_created_at,
                endpoint_id,
                CoverageState::Pending.as_str(),
                now
            ],
        )?;
        transaction.execute(
            "INSERT INTO coverage (window_id, source_id, state, started_at, ended_at, gap_ms, error)
             VALUES (?1, ?2, ?3, NULL, NULL, 0, NULL)",
            params![window_id, id, CoverageState::Pending.as_str()],
        )?;
        transaction.commit()?;
        self.get_source(window_id, &id)?
            .ok_or_else(|| ArchiveError::NotFound(id))
    }

    pub fn get_source(&self, window_id: &str, source_id: &str) -> Result<Option<Source>> {
        self.conn
            .query_row(
                "SELECT id, window_id, kind, display_name, exe_path, pid, process_created_at, endpoint_id, state, started_at, ended_at
                 FROM sources WHERE window_id = ?1 AND id = ?2",
                params![window_id, source_id],
                row_to_source,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_sources(&self, window_id: &str) -> Result<Vec<Source>> {
        let mut statement = self.conn.prepare(
            "SELECT id, window_id, kind, display_name, exe_path, pid, process_created_at, endpoint_id, state, started_at, ended_at
             FROM sources WHERE window_id = ?1 ORDER BY started_at, id",
        )?;
        let rows = statement.query_map([window_id], row_to_source)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn set_coverage(
        &self,
        window_id: &str,
        source_id: &str,
        state: CoverageState,
        gap_ms: i64,
        error: Option<&str>,
    ) -> Result<()> {
        let now = now_ms();
        let terminal = if state.is_terminal() { 1 } else { 0 };
        let transaction = self.conn.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE coverage
             SET state = ?3,
                 gap_ms = ?4,
                 error = ?5,
                 started_at = COALESCE(started_at, ?6),
                 ended_at = CASE WHEN ?7 = 1 THEN ?6 ELSE ended_at END
             WHERE window_id = ?1 AND source_id = ?2",
            params![
                window_id,
                source_id,
                state.as_str(),
                gap_ms,
                error,
                now,
                terminal
            ],
        )?;
        if changed == 0 {
            return Err(ArchiveError::NotFound(format!(
                "coverage {window_id}/{source_id}"
            )));
        }
        transaction.execute(
            "UPDATE sources SET state = ?3, ended_at = CASE WHEN ?4 = 1 THEN ?5 ELSE ended_at END
             WHERE window_id = ?1 AND id = ?2",
            params![window_id, source_id, state.as_str(), terminal, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn coverage(&self, window_id: &str) -> Result<Vec<Coverage>> {
        let mut statement = self.conn.prepare(
            "SELECT window_id, source_id, state, started_at, ended_at, gap_ms, error
             FROM coverage WHERE window_id = ?1 ORDER BY source_id",
        )?;
        let rows = statement.query_map([window_id], |row| {
            Ok(Coverage {
                window_id: row.get(0)?,
                source_id: row.get(1)?,
                state: CoverageState::parse(&row.get::<_, String>(2)?),
                started_at: row.get(3)?,
                ended_at: row.get(4)?,
                gap_ms: row.get(5)?,
                error: row.get(6)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn adopt_orphans(&self, window: &Window) -> Result<()> {
        let Some(folder) = window.folder.as_deref() else {
            return Ok(());
        };
        let Ok(entries) = fs::read_dir(folder) else {
            return Ok(());
        };
        let Some(source) = self.list_sources(&window.id)?.into_iter().next() else {
            return Ok(());
        };
        let mut seq = self
            .list_segments(&window.id)?
            .iter()
            .map(|segment| segment.seq)
            .max()
            .unwrap_or(-1)
            + 1;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("part") {
                continue;
            }
            let path = path.to_string_lossy().to_string();
            self.add_partial_segment(&window.id, &source.id, seq, &path, 0, 0)?;
            seq += 1;
        }
        Ok(())
    }

    pub fn recover_open_windows(&self) -> Result<usize> {
        let mut statement = self
            .conn
            .prepare("SELECT id FROM windows WHERE state = 'recording'")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in &ids {
            if let Some(window) = self.get_window(id)? {
                self.adopt_orphans(&window)?;
            }
            let state = if self.list_segments(id)?.is_empty() {
                WindowState::Failed
            } else {
                WindowState::Partial
            };
            for source in self.list_sources(id)? {
                if matches!(
                    source.state,
                    CoverageState::Pending | CoverageState::Running
                ) {
                    self.set_coverage(
                        id,
                        &source.id,
                        CoverageState::SourceEnded,
                        0,
                        Some("recorder stopped before the window closed"),
                    )?;
                }
            }
            self.close_window(id, state)?;
            self.enqueue(
                JobKind::Transcribe,
                &format!("transcribe:{id}"),
                &serde_json::json!({ "window_id": id }).to_string(),
            )?;
        }
        Ok(ids.len())
    }

    pub fn close_window(&self, window_id: &str, state: WindowState) -> Result<()> {
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE windows
             SET state = ?2, ended_at = COALESCE(ended_at, ?3), revision = revision + 1, updated_at = ?3
             WHERE id = ?1",
            params![window_id, state.as_str(), now],
        )?;
        if changed == 0 {
            return Err(ArchiveError::NotFound(window_id.into()));
        }
        Ok(())
    }

    pub fn record_event(
        &self,
        window_id: &str,
        source_id: Option<&str>,
        kind: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO window_events (window_id, source_id, kind, detail, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![window_id, source_id, kind, detail, now_ms()],
        )?;
        Ok(())
    }

    pub fn add_segment(&self, segment: NewSegment<'_>) -> Result<bool> {
        let id = new_id("seg");
        let now = now_ms();
        let transaction = self.conn.unchecked_transaction()?;
        let inserted = transaction.execute(
            "INSERT OR IGNORE INTO segments
             (id, window_id, source_id, seq, path, start_ms, duration_ms, bytes, sha256, state, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'complete', ?10)",
            params![
                id,
                segment.window_id,
                segment.source_id,
                segment.seq,
                segment.path,
                segment.start_ms,
                segment.duration_ms,
                segment.bytes,
                segment.sha256,
                now
            ],
        )? > 0;
        if inserted {
            transaction.execute(
                "UPDATE coverage SET state = ?3, started_at = COALESCE(started_at, ?4)
                 WHERE window_id = ?1 AND source_id = ?2 AND state = 'pending'",
                params![
                    segment.window_id,
                    segment.source_id,
                    CoverageState::Running.as_str(),
                    now
                ],
            )?;
        }
        transaction.commit()?;
        Ok(inserted)
    }

    pub fn list_segments(&self, window_id: &str) -> Result<Vec<Segment>> {
        let mut statement = self.conn.prepare(
            "SELECT id, window_id, source_id, seq, path, start_ms, duration_ms, bytes, sha256, state, created_at
             FROM segments WHERE window_id = ?1 ORDER BY source_id, seq",
        )?;
        let rows = statement.query_map([window_id], |row| {
            Ok(Segment {
                id: row.get(0)?,
                window_id: row.get(1)?,
                source_id: row.get(2)?,
                seq: row.get(3)?,
                path: row.get(4)?,
                start_ms: row.get(5)?,
                duration_ms: row.get(6)?,
                bytes: row.get(7)?,
                sha256: row.get(8)?,
                state: row.get(9)?,
                created_at: row.get(10)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn usage_bytes(&self) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(bytes), 0) FROM segments WHERE state != 'missing'",
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn enqueue(&self, kind: JobKind, key: &str, payload: &str) -> Result<Job> {
        let key = if key.is_empty() {
            new_id("job")
        } else {
            key.to_string()
        };
        let id = new_id("job");
        let now = now_ms();
        self.conn.execute(
            "INSERT OR IGNORE INTO jobs
             (id, key, kind, payload, state, attempts, max_attempts, lease_until, last_error, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'queued', 0, 5, NULL, NULL, ?5, ?5)",
            params![id, key, kind.as_str(), payload, now],
        )?;
        self.job_by_key(&key)?
            .ok_or_else(|| ArchiveError::NotFound(key))
    }

    pub fn job_by_key(&self, key: &str) -> Result<Option<Job>> {
        self.conn
            .query_row(
                "SELECT id, key, kind, payload, state, attempts, max_attempts, lease_until, last_error, created_at, updated_at
                 FROM jobs WHERE key = ?1",
                [key],
                row_to_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn job(&self, id: &str) -> Result<Option<Job>> {
        self.conn
            .query_row(
                "SELECT id, key, kind, payload, state, attempts, max_attempts, lease_until, last_error, created_at, updated_at
                 FROM jobs WHERE id = ?1",
                [id],
                row_to_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_jobs(&self, limit: usize) -> Result<Vec<Job>> {
        let mut statement = self.conn.prepare(
            "SELECT id, key, kind, payload, state, attempts, max_attempts, lease_until, last_error, created_at, updated_at
             FROM jobs ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], row_to_job)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn lease_job(&self, lease_ms: i64) -> Result<Option<Job>> {
        let now = now_ms();
        let transaction = self.conn.unchecked_transaction()?;
        let candidate: Option<String> = transaction
            .query_row(
                "SELECT id FROM jobs
                 WHERE state = 'queued' OR (state = 'running' AND lease_until IS NOT NULL AND lease_until < ?1)
                 ORDER BY created_at, id LIMIT 1",
                [now],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = candidate else {
            transaction.commit()?;
            return Ok(None);
        };
        transaction.execute(
            "UPDATE jobs SET state = 'running', attempts = attempts + 1, lease_until = ?2, updated_at = ?3
             WHERE id = ?1",
            params![id, now + lease_ms, now],
        )?;
        transaction.commit()?;
        self.job(&id)
    }

    pub fn complete_job(&self, id: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE jobs SET state = 'done', lease_until = NULL, last_error = NULL, updated_at = ?2 WHERE id = ?1",
            params![id, now_ms()],
        )?;
        if changed == 0 {
            return Err(ArchiveError::NotFound(id.into()));
        }
        Ok(())
    }

    pub fn fail_job(&self, id: &str, error: &str, retry: bool) -> Result<()> {
        let job = self
            .job(id)?
            .ok_or_else(|| ArchiveError::NotFound(id.into()))?;
        let state = if retry && job.attempts < job.max_attempts {
            JobState::Queued
        } else {
            JobState::Failed
        };
        self.conn.execute(
            "UPDATE jobs SET state = ?2, lease_until = NULL, last_error = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, state.as_str(), error, now_ms()],
        )?;
        Ok(())
    }

    pub fn recover_expired(&self) -> Result<usize> {
        self.conn
            .execute(
                "UPDATE jobs SET state = 'queued', lease_until = NULL, updated_at = ?1
                 WHERE state = 'running' AND lease_until IS NOT NULL AND lease_until < ?1",
                [now_ms()],
            )
            .map_err(Into::into)
    }

    pub fn insert_transcript(
        &self,
        window_id: &str,
        engine: &str,
        model: Option<&str>,
        state: &str,
        turns: &[NewTurn<'_>],
    ) -> Result<Transcript> {
        let transaction = self.conn.unchecked_transaction()?;
        let result = Self::write_transcript(&transaction, window_id, engine, model, state, turns)?;
        transaction.commit()?;
        Ok(result)
    }

    /// An imported live index owns transcript rows, not the original audio or its path.
    pub fn import_live_index(&self, input: &LiveIndexWindow<'_>) -> Result<()> {
        self.import_live_rows(input, None).map(|_| ())
    }

    pub fn import_live_index_with_provenance(
        &self,
        input: &LiveIndexWindow<'_>,
        provenance: &LiveIndexProvenance<'_>,
    ) -> Result<()> {
        self.import_live_rows(input, Some(provenance)).map(|_| ())
    }

    pub fn import_live_rows(
        &self,
        input: &LiveIndexWindow<'_>,
        provenance: Option<&LiveIndexProvenance<'_>>,
    ) -> Result<LiveIndexOutcome> {
        let scope = LiveWriteScope::new(self, WritePhase::Import)?;
        let transaction = scope.begin()?;
        let v3 = transaction.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? >= 3;
        let saved = catchup::journal_state(&transaction, input.id, input.digest, v3)?;
        if saved.standalone {
            if let Some(p) = provenance {
                voices::record_live_index(&transaction, input, p, None)?;
            }
            scope.commit(transaction)?;
            return Ok(LiveIndexOutcome {
                window: input.id.to_owned(),
                already_archived: true,
            });
        }
        if let Some(window) = saved.projected.flatten() {
            scope.commit(transaction)?;
            return Ok(LiveIndexOutcome {
                window,
                already_archived: true,
            });
        }
        let state = if input.complete {
            "complete"
        } else {
            "partial"
        };
        transaction.execute("INSERT INTO windows (id,origin,title,started_at,ended_at,state,revision,source_hash,created_at,updated_at) VALUES (?1,'live-index',?2,?3,?4,?5,1,?6,?7,?7)", params![input.id,input.title,input.started_at,input.ended_at,state,input.digest,now_ms()])?;
        for s in input.sources {
            transaction.execute("INSERT INTO sources (id,window_id,kind,display_name,state,started_at,ended_at) VALUES (?1,?2,?3,?4,?5,?6,?7)", params![s.id,input.id,s.kind.as_str(),s.label,s.coverage.as_str(),input.started_at,input.ended_at])?;
            transaction.execute("INSERT INTO coverage (window_id,source_id,state,started_at,ended_at,gap_ms) VALUES (?1,?2,?3,?4,?5,?6)", params![input.id,s.id,s.coverage.as_str(),input.started_at,input.ended_at,s.gap_ms])?;
        }
        let transcript = Self::write_transcript(
            &transaction,
            input.id,
            "live-index",
            None,
            state,
            input.turns,
        )?;
        if let Some(p) = provenance {
            voices::record_live_index(&transaction, input, p, Some(&transcript.turns))?;
        }
        scope.commit(transaction)?;
        Ok(LiveIndexOutcome {
            window: input.id.to_owned(),
            already_archived: false,
        })
    }

    fn write_transcript(
        transaction: &Connection,
        window_id: &str,
        engine: &str,
        model: Option<&str>,
        state: &str,
        turns: &[NewTurn<'_>],
    ) -> Result<Transcript> {
        let now = now_ms();
        let revision: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(revision), 0) + 1 FROM transcripts WHERE window_id = ?1",
            [window_id],
            |row| row.get(0),
        )?;
        let transcript_id = new_id("tr");
        transaction.execute(
            "INSERT INTO transcripts (id, window_id, revision, engine, model, state, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                transcript_id,
                window_id,
                revision,
                engine,
                model,
                state,
                now
            ],
        )?;
        transaction.execute("DELETE FROM turns_fts WHERE window_id = ?1", [window_id])?;
        if revision>1 && transaction.execute("UPDATE notes SET state='stale',updated_at=?2 WHERE state='current' AND id IN (SELECT note_id FROM note_sources WHERE window_id=?1)",params![window_id,now])?>0 {
            transaction.execute("INSERT INTO outbox(topic,payload,created_at) VALUES('note.stale',?1,?2)",params![window_id,now])?;
        }
        let mut stored = Vec::with_capacity(turns.len());
        for turn in turns {
            let id = new_id("turn");
            transaction.execute(
                "INSERT INTO turns
                 (id, transcript_id, window_id, source_id, start_ms, end_ms, text, confidence, person_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    transcript_id,
                    window_id,
                    turn.source_id,
                    turn.start_ms,
                    turn.end_ms,
                    turn.text,
                    turn.confidence,
                    turn.person_id,
                    now
                ],
            )?;
            transaction.execute(
                "INSERT INTO turns_fts (text, turn_id, window_id) VALUES (?1, ?2, ?3)",
                params![turn.text, id, window_id],
            )?;
            stored.push(Turn {
                id,
                transcript_id: transcript_id.clone(),
                window_id: window_id.to_string(),
                source_id: turn.source_id.map(str::to_string),
                start_ms: turn.start_ms,
                end_ms: turn.end_ms,
                text: turn.text.to_string(),
                confidence: turn.confidence,
                person_id: turn.person_id.map(str::to_string),
                created_at: now,
            });
        }
        transaction.execute(
            "INSERT INTO outbox (topic, payload, created_at) VALUES ('transcript.changed', ?1, ?2)",
            params![window_id, now],
        )?;
        Ok(Transcript {
            id: transcript_id,
            window_id: window_id.to_string(),
            revision,
            engine: engine.to_string(),
            model: model.map(str::to_string),
            state: state.to_string(),
            created_at: now,
            turns: stored,
        })
    }

    pub fn latest_transcript(&self, window_id: &str) -> Result<Option<Transcript>> {
        let transcript = self
            .conn
            .query_row(
                "SELECT id, window_id, revision, engine, model, state, created_at
                 FROM transcripts WHERE window_id = ?1 ORDER BY revision DESC LIMIT 1",
                [window_id],
                |row| {
                    Ok(Transcript {
                        id: row.get(0)?,
                        window_id: row.get(1)?,
                        revision: row.get(2)?,
                        engine: row.get(3)?,
                        model: row.get(4)?,
                        state: row.get(5)?,
                        created_at: row.get(6)?,
                        turns: Vec::new(),
                    })
                },
            )
            .optional()?;
        let Some(mut transcript) = transcript else {
            return Ok(None);
        };
        transcript.turns = self.turns_for_transcript(&transcript.id)?;
        Ok(Some(transcript))
    }

    pub fn turns_for_transcript(&self, transcript_id: &str) -> Result<Vec<Turn>> {
        let mut statement = self.conn.prepare(
            "SELECT id, transcript_id, window_id, source_id, start_ms, end_ms, text, confidence, person_id, created_at
             FROM turns WHERE transcript_id = ?1 ORDER BY start_ms, id",
        )?;
        let rows = statement.query_map([transcript_id], row_to_turn)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn turns_for_window(&self, window_id: &str) -> Result<Vec<Turn>> {
        let Some(transcript) = self.latest_transcript(window_id)? else {
            return Ok(Vec::new());
        };
        Ok(transcript.turns)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let query = fts_query(query);
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare(
            "SELECT t.id, t.window_id, t.source_id, t.start_ms, t.end_ms,
                    snippet(turns_fts, 0, '<mark>', '</mark>', '...', 12), bm25(turns_fts)
             FROM turns_fts JOIN turns t ON t.id = turns_fts.turn_id
             WHERE turns_fts MATCH ?1
             ORDER BY bm25(turns_fts) LIMIT ?2",
        )?;
        let rows = statement.query_map(params![query, limit as i64], |row| {
            Ok(SearchHit {
                turn_id: row.get(0)?,
                window_id: row.get(1)?,
                source_id: row.get(2)?,
                start_ms: row.get(3)?,
                end_ms: row.get(4)?,
                text: row.get(5)?,
                rank: row.get(6)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn create_person(&self, display_name: &str, state: PersonState) -> Result<Person> {
        let id = new_id("per");
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO people (id, display_name, state, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, ?4, ?4)",
            params![id, display_name, state.as_str(), now],
        )?;
        self.get_person(&id)?
            .ok_or_else(|| ArchiveError::NotFound(id))
    }

    pub fn get_person(&self, id: &str) -> Result<Option<Person>> {
        self.conn
            .query_row(
                "SELECT id, display_name, state, revision, created_at, updated_at FROM people WHERE id = ?1",
                [id],
                row_to_person,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_people(&self) -> Result<Vec<Person>> {
        let mut statement = self.conn.prepare(
            "SELECT id, display_name, state, revision, created_at, updated_at FROM people ORDER BY display_name, id",
        )?;
        let rows = statement.query_map([], row_to_person)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn rename_person(&self, id: &str, new_name: &str) -> Result<Person> {
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let person = self
            .get_person(id)?
            .ok_or_else(|| ArchiveError::NotFound(id.into()))?;
        let now = now_ms();
        transaction.execute(
            "UPDATE people SET display_name = ?2, revision = revision + 1, updated_at = ?3 WHERE id = ?1",
            params![id, new_name, now],
        )?;
        transaction.execute(
            "INSERT INTO person_revisions (person_id, revision, action, old_name, new_name, detail, created_at)
             VALUES (?1, ?2, 'rename', ?3, ?4, NULL, ?5)",
            params![id, person.revision + 1, person.display_name, new_name, now],
        )?;
        transaction.execute(
            "UPDATE notes SET state = 'stale', updated_at = ?2
             WHERE state = 'current' AND id IN (
                 SELECT ns.note_id FROM note_sources ns JOIN turns t ON t.id = ns.turn_id
                 WHERE t.person_id = ?1
             )",
            params![id, now],
        )?;
        transaction.execute(
            "INSERT INTO outbox (topic, payload, created_at) VALUES ('person.renamed', ?1, ?2)",
            params![id, now],
        )?;
        transaction.commit()?;
        self.get_person(id)?
            .ok_or_else(|| ArchiveError::NotFound(id.into()))
    }

    pub fn add_voice_sample(
        &self,
        person_id: &str,
        window_id: &str,
        turn_id: &str,
        embedding: &[f32],
        quality: f64,
    ) -> Result<()> {
        let id = new_id("voice");
        let embedding = serde_json::to_string(embedding)
            .map_err(|error| ArchiveError::Invalid(error.to_string()))?;
        self.conn.execute(
            "INSERT INTO voice_samples (id, person_id, window_id, turn_id, embedding, quality, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, person_id, window_id, turn_id, embedding, quality, now_ms()],
        )?;
        Ok(())
    }

    pub fn suggest_match(
        &self,
        window_id: &str,
        turn_id: &str,
        person_id: &str,
        score: f64,
    ) -> Result<Suggestion> {
        let id = new_id("sug");
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO match_suggestions (id, window_id, turn_id, person_id, score, state, created_at, decided_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'suggested', ?6, NULL)
             ON CONFLICT(turn_id, person_id) DO UPDATE SET
                 score = excluded.score, state = 'suggested', decided_at = NULL
             WHERE match_suggestions.state = 'suggested'",
            params![id, window_id, turn_id, person_id, score, now],
        )?;
        self.suggestion_for(window_id, turn_id, person_id)?
            .ok_or_else(|| ArchiveError::NotFound(format!("suggestion {turn_id}/{person_id}")))
    }

    pub fn suggest_matches(
        &self,
        window_id: &str,
        turn_id: &str,
        embedding: &[f32],
        threshold: f64,
    ) -> Result<Vec<Suggestion>> {
        let mut statement = self.conn.prepare(
            "SELECT vs.person_id, vs.embedding
             FROM voice_samples vs JOIN people p ON p.id = vs.person_id
             WHERE p.state = 'confirmed'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut scores: HashMap<String, (f64, usize)> = HashMap::new();
        for row in rows {
            let (person_id, encoded) = row?;
            let Ok(sample) = serde_json::from_str::<Vec<f32>>(&encoded) else {
                continue;
            };
            let score = cosine_similarity(embedding, &sample);
            let entry = scores.entry(person_id).or_insert((0.0, 0));
            entry.0 += score;
            entry.1 += 1;
        }
        let mut suggestions = Vec::new();
        for (person_id, (sum, count)) in scores {
            let score = sum / count as f64;
            if score >= threshold {
                suggestions.push(self.suggest_match(window_id, turn_id, &person_id, score)?);
            }
        }
        suggestions.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(suggestions)
    }

    fn suggestion_people(&self, turn_id: &str) -> Result<HashSet<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT person_id FROM match_suggestions WHERE turn_id = ?1")?;
        let rows = statement.query_map([turn_id], |row| row.get::<_, String>(0))?;
        let mut people = HashSet::new();
        for row in rows {
            people.insert(row?);
        }
        Ok(people)
    }

    pub fn auto_suggest_for_source(
        &self,
        window_id: &str,
        source_id: &str,
        threshold: f64,
    ) -> Result<usize> {
        // Historical unversioned prints can justify a suggestion for their OWN
        // passage only. Another voice in the same app/channel is not evidence.
        let mut statement = self.conn.prepare(
            "SELECT vs.turn_id,vs.embedding FROM voice_samples vs
             JOIN turns t ON t.id=vs.turn_id AND t.window_id=vs.window_id
             JOIN people p ON p.id=vs.person_id AND p.state='confirmed'
             JOIN transcripts tr ON tr.id=t.transcript_id
             WHERE t.window_id=?1 AND t.source_id=?2 AND t.person_id IS NULL
             AND tr.revision=(SELECT MAX(revision) FROM transcripts WHERE window_id=?1)",
        )?;
        let rows = statement.query_map(params![window_id, source_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut created = 0;
        for row in rows {
            let (turn, encoded) = row?;
            let Ok(embedding) = serde_json::from_str::<Vec<f32>>(&encoded) else {
                continue;
            };
            let existing = self.suggestion_people(&turn)?;
            created += self
                .suggest_matches(window_id, &turn, &embedding, threshold)?
                .into_iter()
                .filter(|s| !existing.contains(&s.person_id))
                .count();
        }
        Ok(created)
    }

    /// Suggest only where the actual passage has a legacy sample.
    pub fn auto_suggest(&self, window_id: &str, threshold: f64) -> Result<usize> {
        let mut created = 0;
        for source in self.list_sources(window_id)? {
            created += self.auto_suggest_for_source(window_id, &source.id, threshold)?;
        }
        Ok(created)
    }

    pub fn suggestion_for(
        &self,
        window_id: &str,
        turn_id: &str,
        person_id: &str,
    ) -> Result<Option<Suggestion>> {
        self.conn
            .query_row(
                "SELECT id, window_id, turn_id, person_id, score, state, created_at, decided_at
                 FROM match_suggestions WHERE window_id = ?1 AND turn_id = ?2 AND person_id = ?3",
                params![window_id, turn_id, person_id],
                row_to_suggestion,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn decide_suggestion(&self, id: &str, accept: bool) -> Result<()> {
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let suggestion = self
            .conn
            .query_row(
                "SELECT id, window_id, turn_id, person_id, score, state, created_at, decided_at
                 FROM match_suggestions WHERE id = ?1",
                [id],
                row_to_suggestion,
            )
            .optional()?
            .ok_or_else(|| ArchiveError::NotFound(id.into()))?;
        let now = now_ms();
        let state = if accept { "accepted" } else { "rejected" };
        if transaction.execute(
            "UPDATE match_suggestions SET state = ?2, decided_at = ?3 WHERE id = ?1 AND state = 'suggested'",
            params![id, state, now],
        )? != 1 { return Err(ArchiveError::Invalid("This suggestion was already reviewed.".into())); }
        if accept {
            if transaction.execute(
                "UPDATE turns SET person_id = ?2 WHERE id = ?1 AND (person_id IS NULL OR person_id = ?2 OR EXISTS
                 (SELECT 1 FROM people_voice_assignments a WHERE a.turn_id=?1 AND a.person_id=turns.person_id AND a.owner='evidence'))",
                params![suggestion.turn_id, suggestion.person_id],
            )? != 1 { return Err(ArchiveError::Invalid("This passage already has a different speaker.".into())); }
            voices::mark_reviewed_turn(&transaction, &suggestion.turn_id, &suggestion.person_id)?;
        } else {
            voices::reject_turn(&transaction, &suggestion.turn_id, &suggestion.person_id)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn decide_suggestions(&self, ids: &[String], accept: bool) -> Result<usize> {
        for id in ids {
            self.decide_suggestion(id, accept)?;
        }
        Ok(ids.len())
    }

    pub fn review_queue(&self) -> Result<Vec<Suggestion>> {
        self.list_suggestions(Some("suggested"))
    }

    pub fn list_suggestions(&self, state: Option<&str>) -> Result<Vec<Suggestion>> {
        let mut statement = self.conn.prepare(
            "SELECT id, window_id, turn_id, person_id, score, state, created_at, decided_at
             FROM match_suggestions WHERE (?1 IS NULL OR state = ?1) ORDER BY created_at DESC",
        )?;
        let rows = statement.query_map([state], row_to_suggestion)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn merge_people(&self, from_id: &str, into_id: &str) -> Result<MergeRecord> {
        if from_id == into_id {
            return Err(ArchiveError::Invalid(
                "cannot merge a person into themself".into(),
            ));
        }
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let from = self
            .get_person(from_id)?
            .ok_or_else(|| ArchiveError::NotFound(from_id.into()))?;
        let into = self
            .get_person(into_id)?
            .ok_or_else(|| ArchiveError::NotFound(into_id.into()))?;
        let now = now_ms();
        let samples = ids_for(
            &transaction,
            "SELECT id FROM voice_samples WHERE person_id = ?1",
            from_id,
        )?;
        let turns = ids_for(
            &transaction,
            "SELECT id FROM turns WHERE person_id = ?1",
            from_id,
        )?;
        let suggestion_states = {
            let mut st = transaction
                .prepare("SELECT id,state,decided_at FROM match_suggestions WHERE person_id=?1")?;
            st.query_map([from_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?),
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?
        };
        let (voices, turn_decisions) = voices::merge_evidence(&transaction, from_id, into_id)?;
        let collisions = {
            let mut st = transaction.prepare("SELECT s.id,s.window_id,s.turn_id,s.score,s.state,s.created_at,s.decided_at
                FROM match_suggestions s WHERE s.person_id=?1 AND EXISTS (SELECT 1 FROM match_suggestions d
                WHERE d.person_id=?2 AND d.turn_id=s.turn_id)")?;
            st.query_map(params![from_id, into_id], |r| {
                Ok(SavedSuggestion {
                    id: r.get(0)?,
                    window: r.get(1)?,
                    turn: r.get(2)?,
                    score: r.get(3)?,
                    state: r.get(4)?,
                    created: r.get(5)?,
                    decided: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        transaction.execute(
            "UPDATE voice_samples SET person_id = ?2 WHERE person_id = ?1",
            params![from_id, into_id],
        )?;
        transaction.execute(
            "UPDATE turns SET person_id = ?2 WHERE person_id = ?1",
            params![from_id, into_id],
        )?;
        transaction.execute(
            "UPDATE OR IGNORE match_suggestions SET person_id = ?2 WHERE person_id = ?1",
            params![from_id, into_id],
        )?;
        transaction.execute(
            "DELETE FROM match_suggestions WHERE person_id = ?1",
            [from_id],
        )?;
        transaction.execute("DELETE FROM people WHERE id = ?1", [from_id])?;
        transaction.execute(
            "UPDATE people SET revision = revision + 1, updated_at = ?2 WHERE id = ?1",
            params![into_id, now],
        )?;
        transaction.execute(
            "INSERT INTO person_revisions (person_id, revision, action, old_name, new_name, detail, created_at)
             VALUES (?1, ?2, 'merge', ?3, ?4, ?5, ?6)",
            params![
                into_id,
                into.revision + 1,
                from.display_name,
                into.display_name,
                from_id,
                now
            ],
        )?;
        let detail = MergeDetail {
            samples,
            turns,
            suggestions: suggestion_states.keys().cloned().collect(),
            suggestion_states,
            voices,
            turn_decisions,
            collisions,
            from_revision: from.revision,
            from_created_at: Some(from.created_at),
        };
        let merge_id = new_id("merge");
        transaction.execute(
            "INSERT INTO merges (id, from_id, into_id, from_name, from_state, detail, created_at, undone_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
            params![
                merge_id,
                from_id,
                into_id,
                from.display_name,
                from.state.as_str(),
                serde_json::to_string(&detail)
                    .map_err(|error| ArchiveError::Invalid(error.to_string()))?,
                now
            ],
        )?;
        voices::refresh_people(&transaction, &[from_id, into_id])?;
        transaction.execute(
            "INSERT INTO outbox (topic, payload, created_at) VALUES ('person.merged', ?1, ?2)",
            params![merge_id, now],
        )?;
        transaction.commit()?;
        Ok(MergeRecord {
            id: merge_id,
            from_id: from_id.to_string(),
            into_id: into_id.to_string(),
            from_name: from.display_name,
            from_state: from.state.as_str().to_string(),
        })
    }

    /// Durable undo selection for the currently displayed surviving profile.
    pub fn latest_merge(&self, into_id: &str) -> Result<Option<MergeRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT m.id,m.from_id,m.into_id,m.from_name,m.from_state FROM merges m
             JOIN people p ON p.id=m.into_id WHERE m.into_id=?1 AND m.undone_at IS NULL
             ORDER BY m.created_at DESC,m.rowid DESC LIMIT 1",
                [into_id],
                |r| {
                    Ok(MergeRecord {
                        id: r.get(0)?,
                        from_id: r.get(1)?,
                        into_id: r.get(2)?,
                        from_name: r.get(3)?,
                        from_state: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn unmerge_people(&self, record: &MergeRecord) -> Result<()> {
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        // A UI record is a selection, not authority to manufacture a person or
        // override the identity stored in a historical merge.
        let (record, detail) = transaction.query_row(
            "SELECT id,from_id,into_id,from_name,from_state,detail FROM merges WHERE id=?1 AND undone_at IS NULL",
            [&record.id], |r| Ok((MergeRecord { id:r.get(0)?, from_id:r.get(1)?, into_id:r.get(2)?,
                from_name:r.get(3)?, from_state:r.get(4)? },r.get::<_,String>(5)?)))
            .optional()?.ok_or_else(||ArchiveError::NotFound(record.id.clone()))?;
        if !transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM people WHERE id=?1)",
            [&record.into_id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(ArchiveError::Invalid(
                "The surviving profile was merged again; undo the later merge first.".into(),
            ));
        }
        let detail: MergeDetail = serde_json::from_str(&detail)
            .map_err(|error| ArchiveError::Invalid(error.to_string()))?;
        let now = now_ms();
        let revision = if detail.from_created_at.is_some() {
            detail.from_revision + 1
        } else {
            // Old merge records didn't save this field, but historical rename
            // revisions are still authoritative and must not restart at one.
            transaction.query_row(
                "SELECT COALESCE(MAX(revision),0)+1 FROM person_revisions WHERE person_id=?1",
                [&record.from_id],
                |row| row.get(0),
            )?
        };
        transaction.execute(
            "INSERT INTO people (id, display_name, state, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.from_id,
                record.from_name,
                record.from_state,
                revision,
                detail.from_created_at.unwrap_or(now),
                now
            ],
        )?;
        for id in &detail.samples {
            transaction.execute(
                "UPDATE voice_samples SET person_id = ?2 WHERE id = ?1 AND person_id = ?3",
                params![id, record.from_id, record.into_id],
            )?;
        }
        voices::unmerge_evidence(&transaction, &record, &detail)?;
        for id in &detail.turns {
            let stamp = detail.turn_decisions.get(id).copied().unwrap_or(0);
            transaction.execute(
                "UPDATE turns SET person_id=?2 WHERE id=?1 AND person_id=?3 AND
                 COALESCE((SELECT revision FROM people_voice_assignments WHERE turn_id=?1),0)=?4",
                params![id, record.from_id, record.into_id, stamp],
            )?;
            transaction.execute(
                "UPDATE people_voice_assignments SET person_id=?2 WHERE turn_id=?1 AND person_id=?3 AND revision=?4
                 AND (SELECT person_id FROM turns WHERE id=?1)=?2", params![id, record.from_id, record.into_id, stamp])?;
        }
        for id in &detail.suggestions {
            if let Some((state, decided)) = detail.suggestion_states.get(id) {
                transaction.execute("UPDATE match_suggestions SET person_id=?2 WHERE id=?1 AND person_id=?3 AND state=?4 AND decided_at IS ?5",
                    params![id,record.from_id,record.into_id,state,decided])?;
            } else {
                transaction.execute("UPDATE match_suggestions SET person_id=?2 WHERE id=?1 AND person_id=?3 AND
                    (decided_at IS NULL OR decided_at <= (SELECT created_at FROM merges WHERE id=?4))",
                    params![id,record.from_id,record.into_id,record.id])?;
            }
        }
        for row in &detail.collisions {
            transaction.execute("INSERT INTO match_suggestions(id,window_id,turn_id,person_id,score,state,created_at,decided_at)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![row.id,row.window,row.turn,record.from_id,row.score,row.state,row.created,row.decided])?;
        }
        transaction.execute("INSERT INTO person_revisions(person_id,revision,action,old_name,new_name,detail,created_at)
            VALUES(?1,?2,'unmerge',NULL,?3,?4,?5)", params![record.from_id,revision,record.from_name,record.into_id,now])?;
        transaction.execute(
            "UPDATE people SET revision=revision+1,updated_at=?2 WHERE id=?1",
            params![record.into_id, now],
        )?;
        transaction.execute("INSERT INTO person_revisions(person_id,revision,action,old_name,new_name,detail,created_at)
            SELECT id,revision,'unmerge',?2,display_name,?3,?4 FROM people WHERE id=?1",
            params![record.into_id,record.from_name,record.from_id,now])?;
        voices::refresh_people(&transaction, &[&record.from_id, &record.into_id])?;
        transaction.execute(
            "UPDATE merges SET undone_at = ?2 WHERE id = ?1",
            params![record.id, now],
        )?;
        transaction.execute(
            "INSERT INTO outbox (topic, payload, created_at) VALUES ('person.unmerged', ?1, ?2)",
            params![record.id, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn create_note(
        &self,
        title: &str,
        body: &str,
        sources: &[NewNoteSource<'_>],
    ) -> Result<Note> {
        let id = new_id("note");
        let now = now_ms();
        let automatic_title = title
            .trim()
            .is_empty()
            .then(|| self.automatic_note_title(body, sources))
            .transpose()?;
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO notes (id, title, body, state, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'current', 1, ?4, ?4)",
            params![id, automatic_title.as_deref().unwrap_or(title), body, now],
        )?;
        for source in sources {
            transaction.execute(
                "INSERT INTO note_sources (note_id, window_id, turn_id, start_ms, end_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    source.window_id,
                    source.turn_id,
                    source.start_ms,
                    source.end_ms
                ],
            )?;
        }
        transaction.execute(
            "INSERT INTO note_revisions (note_id, revision, body, state, created_at)
             VALUES (?1, 1, ?2, 'current', ?3)",
            params![id, body, now],
        )?;
        transaction.execute(
            "INSERT INTO outbox (topic, payload, created_at) VALUES ('note.created', ?1, ?2)",
            params![id, now],
        )?;
        transaction.commit()?;
        self.get_note(&id)?
            .ok_or_else(|| ArchiveError::NotFound(id))
    }

    pub fn get_note(&self, id: &str) -> Result<Option<Note>> {
        self.conn
            .query_row(
                "SELECT id, title, body, state, revision, created_at, updated_at FROM notes WHERE id = ?1",
                [id],
                row_to_note,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_notes(&self, limit: usize) -> Result<Vec<Note>> {
        let mut statement = self.conn.prepare(
            "SELECT id, title, body, state, revision, created_at, updated_at
             FROM notes ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], row_to_note)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn note_sources(&self, note_id: &str) -> Result<Vec<NoteSource>> {
        let mut statement = self.conn.prepare(
            "SELECT note_id, window_id, turn_id, start_ms, end_ms FROM note_sources WHERE note_id = ?1",
        )?;
        let rows = statement.query_map([note_id], |row| {
            Ok(NoteSource {
                note_id: row.get(0)?,
                window_id: row.get(1)?,
                turn_id: row.get(2)?,
                start_ms: row.get(3)?,
                end_ms: row.get(4)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn mark_notes_stale_for_window(&self, window_id: &str) -> Result<usize> {
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE notes SET state = 'stale', updated_at = ?2
             WHERE state = 'current' AND id IN (
                 SELECT note_id FROM note_sources WHERE window_id = ?1
             )",
            params![window_id, now],
        )?;
        if changed > 0 {
            self.conn.execute(
                "INSERT INTO outbox (topic, payload, created_at) VALUES ('note.stale', ?1, ?2)",
                params![window_id, now],
            )?;
        }
        Ok(changed)
    }

    pub fn doctor(&self) -> Result<Vec<DoctorIssue>> {
        let mut issues = Vec::new();
        let mut statement = self
            .conn
            .prepare("SELECT id, window_id, path FROM segments WHERE state != 'missing'")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, window_id, path) = row?;
            if !Path::new(&path).exists() {
                issues.push(DoctorIssue {
                    kind: "missing_segment".into(),
                    window_id: Some(window_id),
                    detail: format!("{id}: {path}"),
                });
            }
        }
        let now = now_ms();
        let mut statement = self.conn.prepare(
            "SELECT id, window_id FROM jobs WHERE state = 'running' AND lease_until IS NOT NULL AND lease_until < ?1",
        )?;
        let rows = statement.query_map([now], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (id, window_id) = row?;
            issues.push(DoctorIssue {
                kind: "expired_job".into(),
                window_id,
                detail: id,
            });
        }
        Ok(issues)
    }

    pub fn backup(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if path.exists() {
            return Err(ArchiveError::Invalid(format!(
                "backup destination exists: {}",
                path.display()
            )));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        self.conn
            .execute("VACUUM INTO ?1", [path.to_string_lossy().to_string()])?;
        Ok(())
    }

    /// Import every supported media file in a folder. `quiet_seconds` skips
    /// files modified more recently than the quiet period.
    pub fn import_folder(
        &self,
        folder: impl AsRef<Path>,
        recursive: bool,
        quiet_seconds: u64,
    ) -> Result<ImportFolderOutcome> {
        let (admission, root_identity) =
            AdmissionPolicy::open(folder.as_ref()).map_err(|error| {
                ArchiveError::Invalid(format!("folder import root is inadmissible: {error}"))
            })?;
        let root_entries = fs::read_dir(&admission.root)
            .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
            .map_err(|error| {
                ArchiveError::Invalid(format!("folder import root is unreadable: {error}"))
            })?;
        let mut outcome = ImportFolderOutcome {
            imported: 0,
            duplicates: 0,
            skipped: 0,
        };
        let mut visited = std::collections::HashSet::<DirectoryIdentity>::new();
        visited.insert(root_identity);
        let mut stack = vec![root_entries];
        while let Some(entries) = stack.pop() {
            for entry in entries {
                let path = entry.path();
                let inspected = match admission.inspect(&path) {
                    Ok(Some(inspected)) => inspected,
                    Ok(None) | Err(_) => {
                        outcome.skipped += 1;
                        continue;
                    }
                };
                if inspected.admits(EntryRole::Directory) {
                    if recursive {
                        let Some(identity) = directory_identity(&path, &inspected.metadata) else {
                            outcome.skipped += 1;
                            continue;
                        };
                        if !mark_directory_seen(&mut visited, identity, MAX_VISITED_DIRECTORIES) {
                            outcome.skipped += 1;
                            continue;
                        }
                        match fs::read_dir(&path)
                            .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
                        {
                            Ok(entries) => stack.push(entries),
                            Err(_) => outcome.skipped += 1,
                        }
                    }
                    continue;
                }
                if !inspected.admits(EntryRole::Media) {
                    outcome.skipped += 1;
                    continue;
                }
                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if matches!(extension.as_str(), "srt" | "vtt" | "txt")
                    && crate::TRANSCRIPTION_EXTENSIONS.iter().any(|audio| {
                        admission
                            .inspect(&path.with_extension(audio))
                            .ok()
                            .flatten()
                            .is_some_and(|candidate| candidate.admits(EntryRole::Media))
                    })
                {
                    continue;
                }
                if !crate::TRANSCRIPTION_EXTENSIONS.contains(&extension.as_str()) {
                    outcome.skipped += 1;
                    continue;
                }
                if quiet_seconds > 0 {
                    let recent = inspected
                        .metadata
                        .modified()
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age.as_secs() < quiet_seconds);
                    if recent {
                        outcome.skipped += 1;
                        continue;
                    }
                }
                let title = path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .unwrap_or("Imported audio");
                match self.import_file(&path, title, 0) {
                    Ok(result) if result.duplicate => outcome.duplicates += 1,
                    Ok(result) => {
                        outcome.imported += 1;
                        if self
                            .import_sidecar(&admission, &result.window.id, &path)
                            .is_err()
                        {
                            outcome.skipped += 1;
                        }
                    }
                    Err(_) => outcome.skipped += 1,
                }
            }
        }
        Ok(outcome)
    }

    fn import_sidecar(
        &self,
        admission: &AdmissionPolicy,
        window_id: &str,
        audio: &Path,
    ) -> Result<()> {
        for extension in ["srt", "vtt", "txt"] {
            let sidecar = audio.with_extension(extension);
            let Some(entry) = admission.inspect(&sidecar)? else {
                continue;
            };
            if entry.admits(EntryRole::Sidecar) {
                self.import_transcript(window_id, &sidecar, "sidecar")?;
                break;
            }
        }
        Ok(())
    }

    pub fn import_file(
        &self,
        path: impl AsRef<Path>,
        title: &str,
        duration_ms: i64,
    ) -> Result<ImportOutcome> {
        self.import_file_in_mode(path.as_ref(), title, duration_ms, false)
    }

    pub fn import_transcript(
        &self,
        window_id: &str,
        path: impl AsRef<Path>,
        parser: &str,
    ) -> Result<Transcript> {
        self.import_transcript_for(window_id, None, path, parser)
    }

    pub fn import_transcript_for(
        &self,
        window_id: &str,
        source_id: Option<&str>,
        path: impl AsRef<Path>,
        parser: &str,
    ) -> Result<Transcript> {
        let path = path.as_ref();
        let text = fs::read_to_string(path)?;
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let cues = if matches!(extension.as_str(), "srt" | "vtt") {
            parse_transcript_cues(&text)
        } else if extension == "json" {
            parse_transcript_json(&text).ok_or_else(|| {
                ArchiveError::Invalid("transcript JSON has no segments or text".into())
            })?
        } else {
            let text = text.trim();
            if text.is_empty() {
                Vec::new()
            } else {
                vec![(0, 0, text.to_string())]
            }
        };
        self.import_transcript_cues(window_id, source_id, parser, &cues)
    }

    pub fn import_transcript_cues(
        &self,
        window_id: &str,
        source_id: Option<&str>,
        parser: &str,
        cues: &[(i64, i64, String)],
    ) -> Result<Transcript> {
        if cues.is_empty() {
            return Err(ArchiveError::Invalid("transcript has no text".into()));
        }
        let sources = self.list_sources(window_id)?;
        let source = match source_id {
            Some(source_id) => Some(
                sources
                    .iter()
                    .find(|source| source.id == source_id)
                    .map(|source| source.id.clone())
                    .ok_or_else(|| ArchiveError::NotFound(format!("source {source_id}")))?,
            ),
            None => sources.into_iter().next().map(|source| source.id),
        };
        let existing = self.turns_for_window(window_id)?;
        let mut kept: Vec<(i64, i64, String)> = Vec::new();
        for cue in cues {
            let duplicate = existing.iter().any(|turn| {
                turn.source_id == source
                    && turn.text == cue.2
                    && (cue.0 < turn.end_ms.max(turn.start_ms + 1)
                        && turn.start_ms < cue.1.max(cue.0 + 1))
            }) || kept.iter().any(|turn| {
                turn.2 == cue.2 && (cue.0 < turn.1.max(turn.0 + 1) && turn.0 < cue.1.max(cue.0 + 1))
            });
            if !duplicate {
                kept.push(cue.clone());
            }
        }
        if kept.is_empty() {
            return self
                .latest_transcript(window_id)?
                .ok_or_else(|| ArchiveError::Invalid("transcript has no new text".into()));
        }
        let turns: Vec<NewTurn<'_>> = kept
            .iter()
            .map(|(start_ms, end_ms, text)| NewTurn {
                source_id: source.as_deref(),
                start_ms: *start_ms,
                end_ms: *end_ms,
                text,
                confidence: None,
                person_id: None,
            })
            .collect();
        self.insert_transcript(window_id, parser, None, "ready", &turns)
    }

    pub fn import_transcript_rows(
        &self,
        window_id: &str,
        parser: &str,
        cues: &[TranscriptCue],
    ) -> Result<Transcript> {
        if cues.is_empty() {
            return Err(ArchiveError::Invalid("transcript has no text".into()));
        }
        let turns: Vec<NewTurn<'_>> = cues
            .iter()
            .map(|cue| NewTurn {
                source_id: cue.source_id.as_deref(),
                start_ms: cue.start_ms,
                end_ms: cue.end_ms,
                text: &cue.text,
                confidence: None,
                person_id: None,
            })
            .collect();
        self.insert_transcript(window_id, parser, None, "ready", &turns)
    }
}

pub fn parse_transcript_json(text: &str) -> Option<Vec<(i64, i64, String)>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut cues = Vec::new();
    if let Some(segments) = value.get("segments").and_then(|value| value.as_array()) {
        for segment in segments {
            let Some(body) = segment.get("text").and_then(|value| value.as_str()) else {
                continue;
            };
            if body.trim().is_empty() {
                continue;
            }
            let start = segment
                .get("start_ms")
                .and_then(|value| value.as_i64())
                .or_else(|| {
                    segment
                        .get("start")
                        .and_then(|value| value.as_f64())
                        .map(|value| (value * 1000.0) as i64)
                })
                .unwrap_or(0);
            let end = segment
                .get("end_ms")
                .and_then(|value| value.as_i64())
                .or_else(|| {
                    segment
                        .get("end")
                        .and_then(|value| value.as_f64())
                        .map(|value| (value * 1000.0) as i64)
                })
                .unwrap_or(start);
            cues.push((start, end, body.trim().to_string()));
        }
    }
    if cues.is_empty()
        && let Some(body) = value.get("text").and_then(|value| value.as_str())
        && !body.trim().is_empty()
    {
        cues.push((0, 0, body.trim().to_string()));
    }
    (!cues.is_empty()).then_some(cues)
}

fn parse_transcript_cues(text: &str) -> Vec<(i64, i64, String)> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n") {
        let mut lines = block.lines().filter(|line| !line.trim().is_empty());
        let Some(timing) = lines.find(|line| line.contains("-->")) else {
            continue;
        };
        let mut times = timing.split_whitespace();
        let Some(start) = times.next().and_then(parse_timestamp) else {
            continue;
        };
        let Some(end) = times.nth(1).and_then(parse_timestamp) else {
            continue;
        };
        let body = lines
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !body.is_empty() {
            cues.push((start, end, body));
        }
    }
    cues
}

fn parse_timestamp(value: &str) -> Option<i64> {
    let value = value.trim().replace(',', ".");
    let parts = value.split(':').collect::<Vec<_>>();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [hours, minutes, seconds] => (
            hours.parse::<i64>().ok()?,
            minutes.parse::<i64>().ok()?,
            *seconds,
        ),
        [minutes, seconds] => (0, minutes.parse::<i64>().ok()?, *seconds),
        _ => return None,
    };
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let whole = whole.parse::<i64>().ok()?;
    let mut fraction = fraction.to_string();
    fraction.truncate(3);
    while fraction.len() < 3 {
        fraction.push('0');
    }
    let millis = fraction.parse::<i64>().ok()?;
    Some(((hours * 60 + minutes) * 60 + whole) * 1000 + millis)
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;
    for (left, right) in a.iter().zip(b) {
        let left = *left as f64;
        let right = *right as f64;
        dot += left * right;
        norm_a += left * left;
        norm_b += right * right;
    }
    let denominator = norm_a.sqrt() * norm_b.sqrt();
    if denominator == 0.0 {
        0.0
    } else {
        dot / denominator
    }
}

fn ids_for(transaction: &rusqlite::Transaction<'_>, sql: &str, id: &str) -> Result<Vec<String>> {
    let mut statement = transaction.prepare(sql)?;
    let rows = statement.query_map([id], |row| row.get::<_, String>(0))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .filter_map(|term| {
            let clean: String = term
                .chars()
                .filter(|character| {
                    character.is_alphanumeric() || *character == '_' || *character == '\''
                })
                .collect();
            if clean.is_empty() {
                None
            } else {
                Some(format!("\"{}\"*", clean.replace('"', "\"\"")))
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

pub fn sha256_file(path: &Path) -> Result<String> {
    sha256_reader(fs::File::open(path)?)
}

pub(crate) fn sha256_reader(mut file: impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn row_to_window(row: &Row<'_>) -> rusqlite::Result<Window> {
    let state: String = row.get(5)?;
    Ok(Window {
        id: row.get(0)?,
        origin: row.get(1)?,
        title: row.get(2)?,
        started_at: row.get(3)?,
        ended_at: row.get(4)?,
        state: WindowState::parse(&state).unwrap_or(WindowState::Failed),
        revision: row.get(6)?,
        source_hash: row.get(7)?,
        folder: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn row_to_source(row: &Row<'_>) -> rusqlite::Result<Source> {
    let kind: String = row.get(2)?;
    let state: String = row.get(8)?;
    Ok(Source {
        id: row.get(0)?,
        window_id: row.get(1)?,
        kind: SourceKind::parse(&kind),
        display_name: row.get(3)?,
        exe_path: row.get(4)?,
        pid: row.get::<_, Option<i64>>(5)?.map(|value| value as u32),
        process_created_at: row.get(6)?,
        endpoint_id: row.get(7)?,
        state: CoverageState::parse(&state),
        started_at: row.get(9)?,
        ended_at: row.get(10)?,
    })
}

fn row_to_job(row: &Row<'_>) -> rusqlite::Result<Job> {
    let kind: String = row.get(2)?;
    let state: String = row.get(4)?;
    Ok(Job {
        id: row.get(0)?,
        key: row.get(1)?,
        kind: JobKind::parse(&kind),
        payload: row.get(3)?,
        state: JobState::parse(&state),
        attempts: row.get(5)?,
        max_attempts: row.get(6)?,
        lease_until: row.get(7)?,
        last_error: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn row_to_turn(row: &Row<'_>) -> rusqlite::Result<Turn> {
    Ok(Turn {
        id: row.get(0)?,
        transcript_id: row.get(1)?,
        window_id: row.get(2)?,
        source_id: row.get(3)?,
        start_ms: row.get(4)?,
        end_ms: row.get(5)?,
        text: row.get(6)?,
        confidence: row.get(7)?,
        person_id: row.get(8)?,
        created_at: row.get(9)?,
    })
}

fn row_to_person(row: &Row<'_>) -> rusqlite::Result<Person> {
    let state: String = row.get(2)?;
    Ok(Person {
        id: row.get(0)?,
        display_name: row.get(1)?,
        state: PersonState::parse(&state),
        revision: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn row_to_suggestion(row: &Row<'_>) -> rusqlite::Result<Suggestion> {
    Ok(Suggestion {
        id: row.get(0)?,
        window_id: row.get(1)?,
        turn_id: row.get(2)?,
        person_id: row.get(3)?,
        score: row.get(4)?,
        state: row.get(5)?,
        created_at: row.get(6)?,
        decided_at: row.get(7)?,
    })
}

fn row_to_note(row: &Row<'_>) -> rusqlite::Result<Note> {
    let state: String = row.get(3)?;
    Ok(Note {
        id: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        state: NoteState::parse(&state),
        revision: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_window() -> (Store, Window, Source) {
        let store = Store::open_in_memory().unwrap();
        let window = store.create_window("capture", "Test window").unwrap();
        let source = store
            .add_source(
                &window.id,
                SourceKind::Microphone,
                "Microphone",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        (store, window, source)
    }

    #[test]
    fn imports_transcript_rows_across_sources() {
        let (store, window, source) = store_with_window();
        let second = store
            .add_source(
                &window.id,
                SourceKind::System,
                "System audio",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let cues = vec![
            TranscriptCue {
                source_id: Some(source.id.clone()),
                start_ms: 5_000,
                end_ms: 6_000,
                text: "First source line.".into(),
            },
            TranscriptCue {
                source_id: Some(second.id.clone()),
                start_ms: 1_000,
                end_ms: 2_000,
                text: "Second source line.".into(),
            },
        ];
        let transcript = store
            .import_transcript_rows(&window.id, "worker", &cues)
            .unwrap();
        assert_eq!(transcript.turns.len(), 2);
        assert_eq!(transcript.turns[0].start_ms, 5_000);
        assert_eq!(
            transcript.turns[1].source_id.as_deref(),
            Some(second.id.as_str())
        );
        assert_eq!(store.search("source line", 10).unwrap().len(), 2);
    }

    #[test]
    fn imports_worker_json_transcript() {
        let (store, window, _source) = store_with_window();
        let folder = std::env::temp_dir().join(new_id("json-test"));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("worker.json");
        fs::write(
            &path,
            r#"{"segments":[{"start":1.0,"end":2.5,"text":"JSON passage"},{"start_ms":3000,"end_ms":4250,"text":"Timed passage"}]}"#,
        )
        .unwrap();
        let transcript = store.import_transcript(&window.id, &path, "json").unwrap();
        assert_eq!(transcript.turns.len(), 2);
        assert_eq!(transcript.turns[0].start_ms, 1000);
        assert_eq!(transcript.turns[1].end_ms, 4250);
        assert_eq!(store.search("passage", 10).unwrap().len(), 2);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn imports_timed_srt_transcript() {
        let (store, window, _source) = store_with_window();
        let folder = std::env::temp_dir().join(new_id("srt-test"));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("call.srt");
        fs::write(
            &path,
            "1\n00:00:01,000 --> 00:00:02,500\nKeep the archive local.\n\n\
             2\n00:00:03,000 --> 00:00:04,250\nSearch the passages.\n",
        )
        .unwrap();
        let transcript = store.import_transcript(&window.id, &path, "srt").unwrap();
        assert_eq!(transcript.turns.len(), 2);
        assert_eq!(transcript.turns[0].start_ms, 1000);
        assert_eq!(transcript.turns[0].end_ms, 2500);
        assert_eq!(transcript.turns[1].text, "Search the passages.");
        assert_eq!(store.search("passages", 10).unwrap().len(), 1);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn recovery_closes_open_windows_and_queues_work() {
        let (store, window, source) = store_with_window();
        store
            .set_coverage(&window.id, &source.id, CoverageState::Running, 0, None)
            .unwrap();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &source.id,
                seq: 0,
                path: "recover-seg-0.opus",
                start_ms: 0,
                duration_ms: 1000,
                bytes: 10,
                sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            })
            .unwrap();
        let empty = store.create_window("capture", "Empty window").unwrap();
        let empty_source = store
            .add_source(
                &empty.id,
                SourceKind::Microphone,
                "Microphone",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        store
            .set_coverage(&empty.id, &empty_source.id, CoverageState::Running, 0, None)
            .unwrap();

        assert_eq!(store.recover_open_windows().unwrap(), 2);
        assert_eq!(
            store.get_window(&window.id).unwrap().unwrap().state,
            WindowState::Partial
        );
        assert_eq!(
            store.get_window(&empty.id).unwrap().unwrap().state,
            WindowState::Failed
        );
        assert_eq!(
            store.coverage(&window.id).unwrap()[0].state,
            CoverageState::SourceEnded
        );
        assert!(
            store
                .list_jobs(10)
                .unwrap()
                .iter()
                .any(|job| job.key == format!("transcribe:{}", window.id))
        );
        assert_eq!(store.recover_open_windows().unwrap(), 0);
    }

    #[test]
    fn window_lifecycle_and_coverage() {
        let (store, window, source) = store_with_window();
        assert_eq!(window.state, WindowState::Recording);
        store
            .set_coverage(&window.id, &source.id, CoverageState::Running, 0, None)
            .unwrap();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &source.id,
                seq: 0,
                path: "seg-0.opus",
                start_ms: 0,
                duration_ms: 1000,
                bytes: 1200,
                sha256: "abc",
            })
            .unwrap();
        store
            .set_coverage(&window.id, &source.id, CoverageState::Complete, 0, None)
            .unwrap();
        store
            .close_window(&window.id, WindowState::Complete)
            .unwrap();
        let stored = store.get_window(&window.id).unwrap().unwrap();
        assert_eq!(stored.state, WindowState::Complete);
        assert!(stored.ended_at.is_some());
        assert_eq!(
            store.coverage(&window.id).unwrap()[0].state,
            CoverageState::Complete
        );
        assert_eq!(store.list_sources(&window.id).unwrap().len(), 1);
    }

    #[test]
    fn segment_commit_is_idempotent() {
        let (store, window, source) = store_with_window();
        let segment = NewSegment {
            window_id: &window.id,
            source_id: &source.id,
            seq: 0,
            path: "seg-0.opus",
            start_ms: 0,
            duration_ms: 1000,
            bytes: 1200,
            sha256: "abc",
        };
        assert!(store.add_segment(NewSegment { ..segment }).unwrap());
        assert!(!store.add_segment(NewSegment { ..segment }).unwrap());
        assert_eq!(store.usage_bytes().unwrap(), 1200);
    }

    #[test]
    fn queue_leases_and_recovers() {
        let store = Store::open_in_memory().unwrap();
        let job = store
            .enqueue(JobKind::Transcribe, "transcribe:win:src:hash", "{}")
            .unwrap();
        let same = store
            .enqueue(JobKind::Transcribe, "transcribe:win:src:hash", "{}")
            .unwrap();
        assert_eq!(job.id, same.id);
        let leased = store.lease_job(-1).unwrap().unwrap();
        assert_eq!(leased.state, JobState::Running);
        assert_eq!(store.recover_expired().unwrap(), 1);
        let retried = store.lease_job(60_000).unwrap().unwrap();
        assert_eq!(retried.id, job.id);
        store.complete_job(&job.id).unwrap();
        assert_eq!(store.job(&job.id).unwrap().unwrap().state, JobState::Done);
    }

    #[test]
    fn transcript_search_returns_passages() {
        let (store, window, source) = store_with_window();
        let turns = [
            NewTurn {
                source_id: Some(&source.id),
                start_ms: 0,
                end_ms: 1000,
                text: "We should keep the archive search local.",
                confidence: Some(0.9),
                person_id: None,
            },
            NewTurn {
                source_id: Some(&source.id),
                start_ms: 1000,
                end_ms: 2000,
                text: "The privacy story is the product.",
                confidence: Some(0.9),
                person_id: None,
            },
        ];
        store
            .insert_transcript(&window.id, "native", Some("test"), "complete", &turns)
            .unwrap();
        let hits = store.search("privacy", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("<mark>"));
        assert!(store.search("missing", 10).unwrap().is_empty());
    }

    #[test]
    fn person_merge_and_unmerge() {
        let (store, window, source) = store_with_window();
        let turns = [NewTurn {
            source_id: Some(&source.id),
            start_ms: 0,
            end_ms: 1000,
            text: "Hello.",
            confidence: None,
            person_id: None,
        }];
        let transcript = store
            .insert_transcript(&window.id, "native", None, "complete", &turns)
            .unwrap();
        let turn = &transcript.turns[0];
        let from = store
            .create_person("Speaker 1", PersonState::Suggested)
            .unwrap();
        let into = store.create_person("Maya", PersonState::Confirmed).unwrap();
        store
            .add_voice_sample(&from.id, &window.id, &turn.id, &[0.1, 0.2], 0.9)
            .unwrap();
        let suggestion = store
            .suggest_match(&window.id, &turn.id, &from.id, 0.81)
            .unwrap();
        store.decide_suggestion(&suggestion.id, true).unwrap();
        let merge = store.merge_people(&from.id, &into.id).unwrap();
        assert!(store.get_person(&from.id).unwrap().is_none());
        assert_eq!(
            store.get_person(&into.id).unwrap().unwrap().display_name,
            "Maya"
        );
        store.unmerge_people(&merge).unwrap();
        assert!(store.get_person(&from.id).unwrap().is_some());
    }

    #[test]
    fn notes_become_stale_after_a_new_revision() {
        let (store, window, source) = store_with_window();
        let turns = [NewTurn {
            source_id: Some(&source.id),
            start_ms: 0,
            end_ms: 1000,
            text: "Decision: ship it.",
            confidence: None,
            person_id: None,
        }];
        let transcript = store
            .insert_transcript(&window.id, "native", None, "complete", &turns)
            .unwrap();
        let turn = &transcript.turns[0];
        let note = store
            .create_note(
                "Decision",
                "Ship it. [1]",
                &[NewNoteSource {
                    window_id: &window.id,
                    turn_id: &turn.id,
                    start_ms: 0,
                    end_ms: 1000,
                }],
            )
            .unwrap();
        assert_eq!(note.state, NoteState::Current);
        store
            .insert_transcript(&window.id, "native", None, "complete", &turns)
            .unwrap();
        assert_eq!(
            store.get_note(&note.id).unwrap().unwrap().state,
            NoteState::Stale,
            "a new transcript revision must invalidate its cited note in the same transaction"
        );
        assert_eq!(store.mark_notes_stale_for_window(&window.id).unwrap(), 0);
        assert_eq!(
            store.get_note(&note.id).unwrap().unwrap().state,
            NoteState::Stale
        );
        assert_eq!(store.note_sources(&note.id).unwrap().len(), 1);
    }

    #[test]
    fn doctor_finds_a_missing_segment() {
        let (store, window, source) = store_with_window();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &source.id,
                seq: 0,
                path: "definitely-missing.opus",
                start_ms: 0,
                duration_ms: 1000,
                bytes: 1,
                sha256: "abc",
            })
            .unwrap();
        let issues = store.doctor().unwrap();
        assert_eq!(issues[0].kind, "missing_segment");
    }

    #[test]
    fn import_deduplicates_by_hash() {
        let store = Store::open_in_memory().unwrap();
        let path = std::env::temp_dir().join(format!("audio-capture-{}.wav", new_id("import")));
        fs::write(&path, b"not really audio").unwrap();
        let first = store.import_file(&path, "Imported", 1000).unwrap();
        assert!(!first.duplicate);
        let second = store.import_file(&path, "Imported again", 1000).unwrap();
        assert!(second.duplicate);
        assert_eq!(store.list_windows(10).unwrap().len(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn export_round_trip() {
        let (store, window, source) = store_with_window();
        let fixture_id = new_id("export-test");
        let audio = std::env::temp_dir().join(format!("ac-{fixture_id}.wav"));
        fs::write(&audio, b"audio bytes").unwrap();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &source.id,
                seq: 0,
                path: audio.to_str().unwrap(),
                start_ms: 0,
                duration_ms: 1000,
                bytes: 11,
                sha256: "hash",
            })
            .unwrap();
        let turns = [NewTurn {
            source_id: Some(&source.id),
            start_ms: 0,
            end_ms: 1000,
            text: "Export this decision.",
            confidence: None,
            person_id: None,
        }];
        store
            .insert_transcript(&window.id, "test", None, "complete", &turns)
            .unwrap();
        let directory = std::env::temp_dir().join(format!("ac-export-dir-{fixture_id}"));
        let outcome = store.export_window(&window.id, &directory).unwrap();
        assert!(outcome.path.join("manifest.json").exists());
        assert!(outcome.path.join("transcript.txt").exists());
        assert!(outcome.path.join("audio").exists());
        let manifest = fs::read_to_string(outcome.path.join("manifest.json")).unwrap();
        assert!(manifest.contains("Export this decision."));
        let _ = fs::remove_dir_all(&directory);
        let _ = fs::remove_file(&audio);
    }

    #[test]
    fn retention_preserves_legacy_complete_windows() {
        let store = Store::open_in_memory().unwrap();
        let mut paths = Vec::new();
        for index in 0..2 {
            let window = store
                .create_window("capture", &format!("Window {index}"))
                .unwrap();
            let source = store
                .add_source(
                    &window.id,
                    SourceKind::System,
                    "System",
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            let path = std::env::temp_dir().join(format!("ac-retention-{index}-{}.wav", now_ms()));
            fs::write(&path, [0u8; 10]).unwrap();
            store
                .add_segment(NewSegment {
                    window_id: &window.id,
                    source_id: &source.id,
                    seq: 0,
                    path: path.to_str().unwrap(),
                    start_ms: 0,
                    duration_ms: 1000,
                    bytes: 10,
                    sha256: "hash",
                })
                .unwrap();
            store
                .close_window(&window.id, WindowState::Complete)
                .unwrap();
            paths.push((window.id, path));
        }
        let outcome = store.enforce_quota(15).unwrap();
        assert_eq!(outcome.removed_windows, 0);
        assert_eq!(outcome.remaining_managed_bytes, 0);
        assert!(outcome.quota_met);
        for (id, path) in &paths {
            assert!(store.get_window(id).unwrap().is_some());
            assert_eq!(fs::read(path).unwrap(), [0u8; 10]);
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn retention_reclaims_managed_media_and_cleans_index() {
        let directory = std::env::temp_dir().join(new_id("ac-retention-managed"));
        fs::create_dir(&directory).unwrap();
        let first = directory.join("first.wav");
        let second = directory.join("second.wav");
        fs::write(&first, [1; 20]).unwrap();
        fs::write(&second, [2; 10]).unwrap();
        let first_mtime = fs::metadata(&first).unwrap().modified().unwrap();
        let store = Store::open(directory.join("test.db")).unwrap();
        let old = store
            .import_managed_copy(&first, "first", 100)
            .unwrap()
            .window;
        let new = store
            .import_managed_copy(&second, "second", 100)
            .unwrap()
            .window;
        store
            .conn
            .execute("UPDATE windows SET started_at=0 WHERE id=?1", [&old.id])
            .unwrap();
        let old_path = store.list_segments(&old.id).unwrap()[0].path.clone();
        store
            .insert_transcript(
                &old.id,
                "test",
                None,
                "ready",
                &[NewTurn {
                    source_id: None,
                    start_ms: 0,
                    end_ms: 100,
                    text: "reclaimed words",
                    confidence: None,
                    person_id: None,
                }],
            )
            .unwrap();
        assert_eq!(store.search("reclaimed", 10).unwrap().len(), 1);
        let result = store.enforce_quota(10).unwrap();
        assert_eq!(
            (
                result.removed_windows,
                result.removed_bytes,
                result.remaining_managed_bytes
            ),
            (1, 20, 10)
        );
        assert!(result.quota_met && result.failures.is_empty());
        assert!(store.get_window(&old.id).unwrap().is_none());
        assert!(store.get_window(&new.id).unwrap().is_some());
        assert!(!Path::new(&old_path).exists());
        assert!(store.search("reclaimed", 10).unwrap().is_empty());
        assert_eq!(fs::read(&first).unwrap(), [1; 20]);
        assert_eq!(
            fs::metadata(&first).unwrap().modified().unwrap(),
            first_mtime
        );
        assert_eq!(store.enforce_quota(10).unwrap().removed_bytes, 0);
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn import_folder_rejects_non_directory_root_before_importing() {
        let store = Store::open_in_memory().unwrap();
        let parent = std::env::temp_dir().join(new_id("ac-import-invalid-root"));
        fs::create_dir_all(&parent).unwrap();
        let root = parent.join("not-a-directory.wav");
        fs::write(&root, b"synthetic non-directory root").unwrap();

        assert!(store.import_folder(&root, false, 0).is_err());
        assert!(store.list_windows(10).unwrap().is_empty());

        let _ = fs::remove_dir_all(parent);
    }

    #[test]
    fn import_folder_counts_duplicates() {
        let store = Store::open_in_memory().unwrap();
        let directory = std::env::temp_dir().join(format!("ac-import-{}", now_ms()));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("one.wav"), b"one").unwrap();
        fs::write(directory.join("two.wav"), b"two").unwrap();
        let first = store.import_folder(&directory, false, 0).unwrap();
        assert_eq!(first.imported, 2);
        let second = store.import_folder(&directory, false, 0).unwrap();
        assert_eq!(second.duplicates, 2);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn import_folder_handles_sidecars_and_in_progress_files() {
        let store = Store::open_in_memory().unwrap();
        let directory = std::env::temp_dir().join(format!("ac-import-edge-{}", now_ms()));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("meeting.wav"), b"audio").unwrap();
        fs::write(
            directory.join("meeting.srt"),
            b"1\n00:00:00,000 --> 00:00:01,000\nSidecar line.\n",
        )
        .unwrap();
        fs::write(directory.join("live.wav.part"), b"partial").unwrap();

        let outcome = store.import_folder(&directory, false, 0).unwrap();
        assert_eq!(outcome.imported, 1);
        assert_eq!(outcome.skipped, 1);
        let window = store.list_windows(10).unwrap().remove(0);
        let turns = store.turns_for_window(&window.id).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].text, "Sidecar line.");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn import_folder_preserves_nested_paths_duplicates_and_quiet_period() {
        let store = Store::open_in_memory().unwrap();
        let directory = std::env::temp_dir().join(new_id("ac-import-nested"));
        let nested = directory.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(directory.join("top.wav"), b"synthetic top-level audio").unwrap();
        fs::write(nested.join("deep.wav"), b"synthetic nested audio").unwrap();
        fs::write(
            nested.join("deep.srt"),
            b"1\n00:00:00,000 --> 00:00:01,000\nNested sidecar line.\n",
        )
        .unwrap();

        let top_level = store.import_folder(&directory, false, 0).unwrap();
        assert_eq!((top_level.imported, top_level.duplicates), (1, 0));
        let recursive = store.import_folder(&directory, true, 0).unwrap();
        assert_eq!((recursive.imported, recursive.duplicates), (1, 1));
        let duplicate = store.import_folder(&directory, true, 0).unwrap();
        assert_eq!((duplicate.imported, duplicate.duplicates), (0, 2));

        let deep = store
            .list_windows(10)
            .unwrap()
            .into_iter()
            .find(|window| window.title == "deep")
            .unwrap();
        assert_eq!(
            store.turns_for_window(&deep.id).unwrap()[0].text,
            "Nested sidecar line."
        );

        fs::write(
            directory.join("recent.wav"),
            b"synthetic quiet-period audio",
        )
        .unwrap();
        let quiet = store.import_folder(&directory, true, 86_400).unwrap();
        assert_eq!((quiet.imported, quiet.duplicates, quiet.skipped), (0, 0, 3));
        assert_eq!(store.list_windows(10).unwrap().len(), 2);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn recovery_adopts_orphan_part_files() {
        let (store, window, _source) = store_with_window();
        let directory = std::env::temp_dir().join(format!("ac-orphan-{}", now_ms()));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("window.part"), b"partial").unwrap();
        store
            .set_window_folder(&window.id, &directory.to_string_lossy())
            .unwrap();
        assert_eq!(store.recover_open_windows().unwrap(), 1);
        let segments = store.list_segments(&window.id).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].state, "partial");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn duplicate_words_from_restarted_source_are_skipped() {
        let (store, window, source) = store_with_window();
        let cues = vec![(0, 1_000, "overlap".to_string())];
        store
            .import_transcript_cues(&window.id, Some(&source.id), "test", &cues)
            .unwrap();
        store
            .import_transcript_cues(&window.id, Some(&source.id), "test", &cues)
            .unwrap();
        assert_eq!(store.turns_for_window(&window.id).unwrap().len(), 1);
        let overlapping = vec![(500, 1_500, "overlap".to_string())];
        store
            .import_transcript_cues(&window.id, Some(&source.id), "test", &overlapping)
            .unwrap();
        assert_eq!(store.turns_for_window(&window.id).unwrap().len(), 1);
        let later = vec![(2_000, 3_000, "overlap".to_string())];
        store
            .import_transcript_cues(&window.id, Some(&source.id), "test", &later)
            .unwrap();
        let count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM turns WHERE window_id = ?1",
                [&window.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(store.turns_for_window(&window.id).unwrap().len(), 1);
    }

    #[test]
    fn voice_similarity_creates_thresholded_suggestions() {
        let (store, window, source) = store_with_window();
        let person = store.create_person("Maya", PersonState::Confirmed).unwrap();
        let turns = [NewTurn {
            source_id: Some(&source.id),
            start_ms: 0,
            end_ms: 1000,
            text: "Maya owns the archive review.",
            confidence: Some(0.9),
            person_id: None,
        }];
        let transcript = store
            .insert_transcript(&window.id, "test", None, "complete", &turns)
            .unwrap();
        let turn_id = &transcript.turns[0].id;
        store
            .add_voice_sample(&person.id, &window.id, turn_id, &[1.0, 0.0], 0.9)
            .unwrap();
        assert_eq!(
            store
                .auto_suggest_for_source(&window.id, &source.id, 0.8)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .auto_suggest_for_source(&window.id, &source.id, 0.8)
                .unwrap(),
            0
        );
        let matches = store
            .suggest_matches(&window.id, turn_id, &[0.9, 0.1], 0.8)
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].person_id, person.id);
        assert!(
            store
                .suggest_matches(&window.id, turn_id, &[0.0, 1.0], 0.8)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.review_queue().unwrap().len(), 1);
        let accepted = store
            .decide_suggestions(&[matches[0].id.clone()], true)
            .unwrap();
        assert_eq!(accepted, 1);
        assert!(
            store.decide_suggestion(&matches[0].id, false).is_err(),
            "a stale review must not reverse the displayed decision"
        );
        assert_eq!(
            store
                .auto_suggest_for_source(&window.id, &source.id, 0.8)
                .unwrap(),
            0
        );
        assert_eq!(store.list_suggestions(Some("accepted")).unwrap().len(), 1);
        assert!(
            store
                .list_suggestions(Some("suggested"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn text_import_does_not_propagate_the_channel_owners_voice() {
        let (store, window, source) = store_with_window();
        let person = store.create_person("Maya", PersonState::Confirmed).unwrap();
        let turns = [NewTurn {
            source_id: Some(&source.id),
            start_ms: 0,
            end_ms: 1000,
            text: "Maya owns the archive review.",
            confidence: Some(0.9),
            person_id: None,
        }];
        let transcript = store
            .insert_transcript(&window.id, "test", None, "complete", &turns)
            .unwrap();
        store
            .add_voice_sample(
                &person.id,
                &window.id,
                &transcript.turns[0].id,
                &[1.0, 0.0],
                0.9,
            )
            .unwrap();
        store
            .import_transcript_rows(
                &window.id,
                "test",
                &[TranscriptCue {
                    source_id: Some(source.id.clone()),
                    start_ms: 2_000,
                    end_ms: 3_000,
                    text: "A new line from the same source.".into(),
                }],
            )
            .unwrap();
        assert!(store.review_queue().unwrap().is_empty());
        assert!(
            store.turns_for_window(&window.id).unwrap()[0]
                .person_id
                .is_none()
        );
    }

    #[test]
    fn rename_person_marks_cited_note_stale() {
        let (store, window, source) = store_with_window();
        let person = store.create_person("Maya", PersonState::Confirmed).unwrap();
        let turns = [NewTurn {
            source_id: Some(&source.id),
            start_ms: 0,
            end_ms: 1000,
            text: "Maya owns the archive review.",
            confidence: Some(0.9),
            person_id: Some(&person.id),
        }];
        let transcript = store
            .insert_transcript(&window.id, "test", None, "complete", &turns)
            .unwrap();
        let note = store
            .create_note(
                "Owner",
                "Maya owns the review. [1]",
                &[NewNoteSource {
                    window_id: &window.id,
                    turn_id: &transcript.turns[0].id,
                    start_ms: 0,
                    end_ms: 1000,
                }],
            )
            .unwrap();
        assert_eq!(note.state, NoteState::Current);
        store.rename_person(&person.id, "Maya Chen").unwrap();
        assert_eq!(
            store.get_note(&note.id).unwrap().unwrap().state,
            NoteState::Stale
        );
    }

    #[test]
    fn file_store_opens_and_persists() {
        let path = std::env::temp_dir().join(format!(
            "audio-capture-archive-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        let window_id = {
            let store = Store::open(&path).unwrap();
            let window = store.create_window("test", "Persisted window").unwrap();
            window.id
        };
        let store = Store::open(&path).unwrap();
        let window = store.get_window(&window_id).unwrap().unwrap();
        assert_eq!(window.title, "Persisted window");
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
        }
    }
}
