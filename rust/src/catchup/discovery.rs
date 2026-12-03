use super::{FileStamp, key, recording};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Receipt {
    pub interval: String,
    pub directory: PathBuf,
    pub number: u32,
    pub text_sha256: String,
    pub journal_sha256: String,
}

impl Receipt {
    pub fn base(&self) -> PathBuf {
        let stem = if self.number == 0 {
            format!("Transcript-{}", self.interval)
        } else {
            format!("Transcript-{}-{}", self.interval, self.number)
        };
        self.directory.join(stem)
    }

    pub fn read(file: fs::File, expected: &str) -> Result<Self, String> {
        let row: Self = serde_json::from_reader(file)
            .map_err(|e| format!("The saved transcript receipt could not be read: {e}"))?;
        let mut components = Path::new(&row.interval).components();
        if row.interval != expected
            || !matches!(components.next(), Some(Component::Normal(_)))
            || components.next().is_some()
            || !row.directory.is_absolute()
            || row.number > 10_000
            || [&row.text_sha256, &row.journal_sha256]
                .iter()
                .any(|hash| hash.len() != 64 || !hash.bytes().all(|v| v.is_ascii_hexdigit()))
        {
            return Err("The saved transcript receipt is not valid.".into());
        }
        Ok(row)
    }
}

pub(super) struct Pair {
    pub base: PathBuf,
    pub live: bool,
    pub source_stem: Option<String>,
    pub index: Option<FileStamp>,
    pub text: Option<FileStamp>,
    pub receipt: Option<Receipt>,
}

impl Pair {
    fn new(base: PathBuf, live: bool, source_stem: Option<String>) -> Self {
        Self {
            base,
            live,
            source_stem,
            index: None,
            text: None,
            receipt: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    pub groups: BTreeMap<String, Vec<FileStamp>>,
    pub transcripts: BTreeMap<String, Pair>,
    // The batch writer sanitizes and truncates the input stem. Ambiguities must not attach
    // transcript text to a different file merely because its first 80 characters matched.
    pub media: BTreeMap<(String, String), Vec<FileStamp>>,
    pub jobs: Vec<FileStamp>,
    dirs: BTreeSet<String>,
}

pub(super) fn batch_source(stem: &str) -> Option<(&str, &str)> {
    let (prefix, tail) = stem.rsplit_once('-')?;
    let hashed = if tail.len() == 16 && tail.bytes().all(|c| c.is_ascii_hexdigit()) {
        stem
    } else if tail.parse::<u32>().ok()? >= 2 {
        prefix
    } else {
        return None;
    };
    let (source, hash) = hashed.rsplit_once('-')?;
    (!source.is_empty() && hash.len() == 16 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
        .then_some((source, hash))
}

pub(super) fn batch_stem(stem: &str) -> String {
    let safe: String = stem
        .chars()
        .take(80)
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = safe.trim_matches([' ', '.']);
    if trimmed.is_empty() {
        "recording".into()
    } else {
        trimmed.to_lowercase()
    }
}

/// Publication directories may contain a journal whose older interval name doesn't start with
/// "live-". Only a matching published receipt selects such a name.
impl Inventory {
    pub fn receipt(&mut self, receipt: Receipt) {
        let base = receipt.base();
        let entry = self
            .transcripts
            .entry(key(&base))
            .or_insert_with(|| Pair::new(base, true, None));
        entry.receipt = Some(receipt);
    }

    pub fn directory(&mut self, directory: &Path, errors: &mut Vec<String>) {
        let directory = match std::path::absolute(directory) {
            Ok(directory) => directory,
            Err(e) => {
                errors.push(format!("{} could not be located: {e}", directory.display()));
                return;
            }
        };
        let directory = directory.as_path();
        if !self.dirs.insert(key(directory)) {
            return;
        }
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => {
                errors.push(format!("{} could not be opened: {e}", directory.display()));
                return;
            }
        };
        let mut job_prefixes = BTreeSet::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    errors.push(format!(
                        "A file in {} could not be listed: {e}",
                        directory.display()
                    ));
                    continue;
                }
            };
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".partial.txt") {
                continue;
            }
            let ext = lower.rsplit_once('.').map_or("", |(_, ext)| ext);
            let group = recording::recording_id(name);
            let media = crate::LOCAL_TRANSCRIPTION_EXTENSIONS.contains(&ext);
            let mut pair = None;
            for (suffix, is_text) in [(".segments.jsonl", false), (".json", false), (".txt", true)]
            {
                if !lower.ends_with(suffix) {
                    continue;
                }
                let stem = &name[..name.len() - suffix.len()];
                let base = directory.join(stem);
                let id = key(&base);
                let live = self.transcripts.get(&id).is_some_and(|v| v.live)
                    || lower.starts_with("transcript-live-");
                let batch = (!live && suffix != ".segments.jsonl")
                    .then(|| batch_source(stem))
                    .flatten();
                if (live && suffix != ".json") || batch.is_some() {
                    let source = batch.map(|(source, hash)| {
                        job_prefixes.insert(hash.to_ascii_lowercase());
                        source.to_lowercase()
                    });
                    pair = Some((id, base, live, source, is_text));
                }
                break;
            }
            if !media && group.is_none() && pair.is_none() {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => continue,
                Err(e) => {
                    errors.push(format!("{} could not be inspected: {e}", path.display()));
                    continue;
                }
            };
            let stamp = FileStamp::new(path, &meta);
            if let Some((id, base, live, source, is_text)) = pair {
                let p = self
                    .transcripts
                    .entry(id)
                    .or_insert_with(|| Pair::new(base, live, source));
                if is_text {
                    p.text = Some(stamp)
                } else {
                    p.index = Some(stamp)
                }
            } else {
                if media && let Some(stem) = stamp.path.file_stem().and_then(|s| s.to_str()) {
                    self.media
                        .entry((key(directory), batch_stem(stem)))
                        .or_default()
                        .push(stamp.clone());
                }
                if let Some(id) = group {
                    self.groups.entry(id).or_default().push(stamp);
                }
            }
        }
        if !job_prefixes.is_empty() {
            // jobs.rs names outputs with the first 16 hex digits of the request ID, not
            // the source digest. Only the matching completed job state can bind its outputs.
            let jobs = directory.join(".audio-capture-jobs");
            let listed = (|| -> std::io::Result<()> {
                for entry in fs::read_dir(&jobs)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                        continue;
                    };
                    if id.len() == 64
                        && id.bytes().all(|b| b.is_ascii_hexdigit())
                        && job_prefixes.contains(&id[..16])
                    {
                        let meta = entry.metadata()?;
                        if meta.is_file() {
                            self.jobs.push(FileStamp::new(entry.path(), &meta));
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = listed
                && e.kind() != ErrorKind::NotFound
            {
                errors.push(format!("{} could not be listed: {e}", jobs.display()));
            }
        }
    }

    pub fn visited(&self, folder: &Path) -> bool {
        self.dirs.contains(&key(folder))
    }
}

pub(super) fn receipts(root: &Path, errors: &mut Vec<String>) -> Vec<(String, FileStamp)> {
    let mut files = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return files,
        Err(e) => {
            errors.push(format!(
                "The saved transcript receipts could not be listed: {e}"
            ));
            return files;
        }
    };
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(e) => {
                errors.push(format!(
                    "A saved transcript folder could not be listed: {e}"
                ));
                continue;
            }
        };
        let name = e.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_prefix("interval-")) else {
            continue;
        };
        let receipt = e.path().join("published.json");
        match fs::metadata(&receipt) {
            Ok(meta) if meta.is_file() => {
                files.push((id.to_owned(), FileStamp::new(receipt, &meta)))
            }
            Ok(_) => errors.push(format!(
                "{} is not a saved transcript receipt.",
                receipt.display()
            )),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => errors.push(format!("{} could not be inspected: {e}", receipt.display())),
        }
    }
    files
}
