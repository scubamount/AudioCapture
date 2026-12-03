//! Bring recordings and transcripts that earlier versions left on this computer into the library.

mod discovery;
mod import;
pub mod recording;
#[cfg(test)]
mod tests;

pub use import::{Locations, bring_in, profile_locations};
use serde::{Deserialize, Serialize};
use std::fs::{File, Metadata, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

pub const COMMAND: &str = "library-catchup";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    pub done: u32,
    pub total: u32,
    pub recordings: u32,
    pub transcripts: u32,
    pub people: u32,
    pub skipped: u32,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Scanning,
    Recordings,
    Transcripts,
    People,
    Done,
    Failed,
}

impl Progress {
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("progress has only JSON scalar fields")
    }

    pub fn parse(line: &str) -> Option<Self> {
        serde_json::from_str(line).ok()
    }
}

/// Directory enumeration on Windows supplies both identity fields without opening the file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: u64,
}

impl FileStamp {
    pub fn new(path: PathBuf, metadata: &Metadata) -> Self {
        Self {
            path,
            bytes: metadata.len(),
            modified: metadata.last_write_time(),
        }
    }

    pub fn unix_ms(&self) -> i64 {
        (self.modified / 10_000) as i64 - 11_644_473_600_000
    }

    /// Keep the listed version stable for the duration of an import. A writer or replacement
    /// between listing and open is deferred, not indexed under the stale identity.
    pub fn open(&self) -> Result<File, String> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&self.path)
            .map_err(|e| format!("{} could not be opened: {e}", self.path.display()))?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() != self.bytes || meta.last_write_time() != self.modified {
            return Err(format!(
                "{} changed while it was being read.",
                self.path.display()
            ));
        }
        Ok(file)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Recording {
    pub folder: PathBuf,
    pub recording: String,
    pub session: String,
    pub first: u64,
    pub end: u64,
    pub started_at: i64,
    pub ended_at: i64,
    pub title: String,
    pub complete: bool,
    pub tracks: Vec<Track>,
    pub overlaps: Vec<Overlap>,
    pub spans: Vec<Span>,
    pub folders: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Track {
    pub ordinal: Option<u16>,
    pub label: String,
    pub parts: Vec<Part>,
    pub gap_frames: u64,
    pub gaps: Vec<(u64, u64)>,
    pub uncertain: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Part {
    pub file: FileStamp,
    pub seq: u32,
    pub saved_start: u64,
    pub frames: u64,
    pub sha256: String,
}

/// A contiguous portion of capture time actually written to the audio file.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Span {
    pub first: u64,
    pub end: u64,
    pub saved: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Overlap {
    pub interval: String,
    pub first: u64,
    pub end: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LiveJournal {
    pub id: String,
    pub digest: String,
    pub session: String,
    pub interval: String,
    pub first: u64,
    pub end: u64,
    pub ended_at: i64,
    pub complete: bool,
    pub labels: Vec<String>,
    pub turns: Vec<Passage>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Passage {
    pub ordinal: usize,
    pub first: u64,
    pub end: u64,
    pub text: String,
}

/// A bounded sample of passages on an imported recording's own clock. The stamp binds this
/// work to the source inventory and transcript rows against which the examples may be linked.
#[derive(Clone, Debug)]
pub struct VoiceWork {
    pub recording: Recording,
    pub key: String,
    pub window: String,
    pub session: String,
    pub interval: String,
    pub stamp: String,
    pub turns: Vec<VoiceTurn>,
}

#[derive(Clone, Debug)]
pub struct VoiceTurn {
    pub ordinal: Option<u16>,
    pub first: u64,
    pub end: u64,
    pub text: String,
    pub batch: bool,
}

/// Owned only until the normal local People store commits or rejects the observations.
/// Neither the ledger nor progress events contain audio or embeddings.
pub struct VoiceClip {
    pub ordinal: u16,
    pub label: String,
    pub first: u64,
    pub end: u64,
    pub pcm: Vec<i16>,
    pub embedding: Vec<f32>,
    pub quality: f64,
}

fn key(path: &Path) -> String {
    let name = path.to_string_lossy().replace('/', "\\");
    if let Some(unc) = name.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}").to_lowercase()
    } else {
        name.strip_prefix(r"\\?\").unwrap_or(&name).to_lowercase()
    }
}
