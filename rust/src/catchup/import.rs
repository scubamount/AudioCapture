use super::discovery::{self, Inventory, Pair, Receipt};
use super::{FileStamp, LiveJournal, Part, Phase, Progress, Recording, Track, key, recording};
use crate::archive::{self, ArchiveError, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

pub struct Locations {
    pub folders: Vec<PathBuf>,
    pub receipts: Option<PathBuf>,
    pub use_settings: bool,
}

pub fn profile_locations() -> Result<Locations, String> {
    let transcripts = crate::prefs::default_live_transcript_folder()?;
    let receipts = transcripts.with_file_name("live-v1");
    Ok(Locations {
        folders: vec![transcripts],
        receipts: Some(receipts),
        use_settings: true,
    })
}

type Ledger = BTreeMap<(String, String), (String, String, String)>;
fn encoded<T: Serialize + ?Sized>(value: &T) -> archive::Result<String> {
    serde_json::to_string(value)
        .map_err(|e| ArchiveError::Invalid(format!("An earlier file has an unsupported name: {e}")))
}

// The recognition response is provider-owned. The local job state names the exact
// outputs it published and the SHA-256 of the original input it held during upload.
#[derive(Deserialize, Serialize)]
struct BatchJob {
    version: u8,
    identity: String,
    status: String,
    source_sha256: String,
    text: PathBuf,
    json: Option<PathBuf>,
    chunk_offset_frames: Option<u64>,
    chunk_frames: Option<u64>,
}

struct Run<'a> {
    db: &'a Store,
    ledger: Ledger,
    p: &'a mut Progress,
    emit: &'a mut dyn FnMut(&Progress),
}

impl Run<'_> {
    fn cached(&self, kind: &str, id: &str, stamp: &str) -> Option<(&str, &str)> {
        self.ledger
            .get(&(kind.to_owned(), id.to_owned()))
            .filter(|(s, out, _)| s == stamp && out != "retry")
            .map(|(_, out, detail)| (out.as_str(), detail.as_str()))
    }
    fn mark(
        &self,
        kind: &str,
        id: &str,
        stamp: &str,
        outcome: &str,
        detail: &str,
    ) -> archive::Result<()> {
        self.db.catchup_mark(kind, id, stamp, outcome, detail)
    }
    fn record_failure(
        &self,
        id: &str,
        stamp: &str,
        retry: bool,
        reason: &str,
        prior: Option<&Recording>,
    ) -> archive::Result<()> {
        let detail = if let Some(r) = prior {
            #[derive(Serialize)]
            struct Kept<'a> {
                #[serde(flatten)]
                recording: &'a Recording,
                reason: &'a str,
            }
            encoded(&Kept {
                recording: r,
                reason,
            })?
        } else {
            reason.to_owned()
        };
        self.mark(
            "recording",
            id,
            stamp,
            if retry { "retry" } else { "skipped" },
            &detail,
        )
    }
    fn say(&mut self, message: String) {
        self.p.message = message.replace(['\r', '\n'], " ");
        (self.emit)(self.p);
    }
    fn skip(&mut self, reason: &str) {
        self.p.skipped = self.p.skipped.saturating_add(1);
        self.say(format!("Skipped: {}", reason.trim()));
    }
    fn phase(&mut self, phase: Phase, total: usize) {
        self.p.phase = phase;
        self.p.done = 0;
        self.p.total = u32::try_from(total).unwrap_or(u32::MAX);
    }
    fn step(&mut self) {
        self.p.done = self.p.done.saturating_add(1);
        let kind = if self.p.phase == Phase::Recordings {
            "recordings"
        } else {
            "transcripts"
        };
        self.say(format!(
            "Bringing in earlier {kind}: {} of {}",
            self.p.done, self.p.total
        ));
    }
    fn settings(&mut self, folders: &mut Vec<PathBuf>) -> archive::Result<()> {
        let source = match crate::prefs::settings_source() {
            Ok(Some(s)) => s,
            Ok(None) => {
                folders.push(crate::prefs::Settings::default().folder);
                return Ok(());
            }
            Err(e) => {
                self.skip(&format!("Settings could not be read: {e}"));
                return Ok(());
            }
        };
        let meta = match fs::metadata(&source) {
            Ok(meta) => meta,
            Err(e) => {
                self.skip(&format!("Settings could not be read: {e}"));
                return Ok(());
            }
        };
        let id = key(&source);
        let entry = FileStamp::new(source, &meta);
        let stamp = encoded(&entry)?;
        if let Some((out, detail)) = self.cached("settings", &id, &stamp) {
            if out == "found" {
                folders
                    .extend(serde_json::from_str::<Vec<PathBuf>>(detail).map_err(invalid_cache)?);
            }
            return Ok(());
        }
        let _held = match entry.open() {
            Ok(f) => f,
            Err(e) => {
                self.mark("settings", &id, &stamp, "retry", &e)?;
                self.skip(&e);
                return Ok(());
            }
        };
        match crate::prefs::load() {
            Ok(settings) => {
                let mut found = vec![settings.folder];
                found.extend(settings.transcript_output_folder);
                self.mark("settings", &id, &stamp, "found", &encoded(&found)?)?;
                folders.extend(found);
            }
            Err(e) => {
                self.mark("settings", &id, &stamp, "skipped", &e)?;
                self.skip(&format!("Settings could not be read: {e}"));
            }
        }
        Ok(())
    }
    fn receipts(
        &mut self,
        root: &Path,
        inv: &mut Inventory,
        folders: &mut Vec<PathBuf>,
    ) -> archive::Result<()> {
        let mut errors = Vec::new();
        for (interval, file) in discovery::receipts(root, &mut errors) {
            let id = key(&file.path);
            let stamp = encoded(&file)?;
            let receipt = if let Some((out, detail)) = self.cached("receipt", &id, &stamp) {
                if out != "found" {
                    continue;
                }
                serde_json::from_str::<Receipt>(detail).map_err(invalid_cache)?
            } else {
                let pinned = match file.open() {
                    Ok(f) => f,
                    Err(e) => {
                        self.mark("receipt", &id, &stamp, "retry", &e)?;
                        self.skip(&e);
                        continue;
                    }
                };
                match Receipt::read(pinned, &interval) {
                    Ok(r) => {
                        self.mark("receipt", &id, &stamp, "found", &encoded(&r)?)?;
                        r
                    }
                    Err(e) => {
                        self.mark("receipt", &id, &stamp, "skipped", &e)?;
                        self.skip(&e);
                        continue;
                    }
                }
            };
            folders.push(receipt.directory.clone());
            inv.receipt(receipt);
        }
        for e in errors {
            self.skip(&e);
        }
        Ok(())
    }
    fn batch_jobs(&mut self, files: &[FileStamp]) -> archive::Result<Vec<BatchJob>> {
        let mut jobs = Vec::new();
        for file in files {
            let id = key(&file.path);
            let stamp = encoded(file)?;
            let job = if let Some((out, detail)) = self.cached("batch-job", &id, &stamp) {
                if out != "found" {
                    continue;
                }
                serde_json::from_str(detail).map_err(invalid_cache)?
            } else {
                let held = match file.open() {
                    Ok(f) => f,
                    Err(e) => {
                        self.mark("batch-job", &id, &stamp, "retry", &e)?;
                        self.skip(&e);
                        continue;
                    }
                };
                let parsed: Option<BatchJob> = serde_json::from_reader(held).ok();
                let Some(job) = parsed.filter(|j| {
                    j.version == 1
                        && j.status == "complete"
                        && Some(j.identity.as_str())
                            == file.path.file_stem().and_then(|s| s.to_str())
                        && j.source_sha256.len() == 64
                        && j.source_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                        && j.chunk_offset_frames.is_some() == j.chunk_frames.is_some()
                        && j.text.parent().map(key)
                            == file.path.parent().and_then(Path::parent).map(key)
                        && j.text
                            .extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("txt"))
                        && j.json
                            .as_ref()
                            .is_none_or(|json| key(json) == key(&j.text.with_extension("json")))
                }) else {
                    self.mark("batch-job", &id, &stamp, "skipped", "")?;
                    continue;
                };
                self.mark("batch-job", &id, &stamp, "found", &encoded(&job)?)?;
                job
            };
            jobs.push(job);
        }
        Ok(jobs)
    }
}

fn invalid_cache(e: serde_json::Error) -> ArchiveError {
    ArchiveError::Invalid(format!(
        "The library's saved import information is unreadable: {e}"
    ))
}

/// Filesystem errors are outcomes of individual items. Only failure to read or commit the
/// selected library aborts the run. The two callbacks supply worker-only media and journal readers.
pub fn bring_in(
    db: &Store,
    locations: Locations,
    p: &mut Progress,
    emit: &mut dyn FnMut(&Progress),
    mut probe: impl FnMut(&File, &Path) -> Result<u64, String>,
    mut journal: impl FnMut(&Path, Option<&str>) -> Result<LiveJournal, String>,
) -> archive::Result<()> {
    let mut run = Run {
        db,
        ledger: db.catchup_ledger()?,
        p,
        emit,
    };
    run.phase(Phase::Scanning, 0);
    run.say("Looking for earlier recordings and transcripts.".into());
    let mut folders = locations.folders;
    if locations.use_settings {
        run.settings(&mut folders)?;
    }
    folders.extend(db.catchup_folders()?);
    let mut inv = Inventory::default();
    if let Some(root) = locations.receipts {
        run.receipts(&root, &mut inv, &mut folders)?;
    }
    let mut recordings = BTreeMap::new();
    let mut prior_transcript_dirs = BTreeSet::new();
    for ((kind, id), (_, _, detail)) in &run.ledger {
        if kind == "recording" && detail.starts_with('{') {
            let r: Recording = serde_json::from_str(detail).map_err(invalid_cache)?;
            folders.extend(r.folders.iter().cloned());
            recordings.insert(id.clone(), r);
        } else if matches!(kind.as_str(), "live" | "batch")
            && let Some(dir) = Path::new(id).parent().filter(|p| p.is_absolute())
        {
            prior_transcript_dirs.insert(dir);
        }
    }
    folders.extend(prior_transcript_dirs.into_iter().map(Path::to_owned));
    let mut processed = BTreeMap::new();
    while !folders.is_empty() {
        let mut errors = Vec::new();
        for folder in folders.drain(..) {
            inv.directory(&folder, &mut errors);
        }
        for e in errors {
            run.skip(&e);
        }
        // Ordinary files without a recorder name are recording candidates only when the batch
        // writer left a matching transcript beside them. Don't adopt unrelated audio in a folder.
        for pair in inv.transcripts.values() {
            let Some(stem) = pair.source_stem.as_ref() else {
                continue;
            };
            let Some(dir) = pair.base.parent() else {
                continue;
            };
            if let Some(files) = inv.media.get(&(key(dir), stem.clone()))
                && let [file] = files.as_slice()
                && file
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(recording::recording_id)
                    .is_none()
            {
                inv.groups
                    .entry(format!("file:{}", key(&file.path)))
                    .or_insert_with(|| vec![file.clone()]);
            }
        }
        let mut pending = Vec::new();
        for files in inv.groups.values_mut() {
            files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
        for (id, files) in &inv.groups {
            let stamp = encoded(&files)?;
            if processed.get(id) == Some(&stamp) || run.cached("recording", id, &stamp).is_some() {
                continue;
            }
            processed.insert(id.clone(), stamp.clone());
            pending.push((id, files.as_slice(), stamp));
        }
        if !pending.is_empty() {
            if run.p.phase == Phase::Recordings {
                run.p.total = run
                    .p
                    .total
                    .saturating_add(pending.len().try_into().unwrap_or(u32::MAX));
            } else {
                run.phase(Phase::Recordings, pending.len());
            }
        }
        for (id, files, stamp) in pending {
            let dir = files[0]
                .path
                .parent()
                .expect("directory entry has a parent");
            let result = if id.starts_with("file:") {
                loose(id, &files[0], &mut probe)
            } else {
                recording::load(dir, id, files, &mut probe)
            };
            match result {
                Ok(loaded) => {
                    let r = loaded.recording;
                    let before = folders.len();
                    folders.extend(r.folders.iter().filter(|d| !inv.visited(d)).cloned());
                    if folders.len() != before {
                        // Do not report a missing part until we have listed the folder named
                        // by its writer. The complete group is committed as a single item.
                        processed.remove(id);
                        run.p.total -= 1;
                        continue;
                    }
                    for e in &loaded.skipped {
                        run.skip(e);
                    }
                    if !r.tracks.iter().any(|t| !t.parts.is_empty()) {
                        let reason = loaded
                            .skipped
                            .first()
                            .map_or("No readable audio was found.", String::as_str);
                        if loaded.skipped.is_empty() {
                            run.skip(reason);
                        }
                        run.record_failure(id, &stamp, loaded.retry, reason, recordings.get(id))?;
                    } else {
                        #[derive(Serialize)]
                        struct Saved<'a> {
                            #[serde(flatten)]
                            recording: &'a Recording,
                            skipped: &'a [String],
                        }
                        let detail = encoded(&Saved {
                            recording: &r,
                            skipped: &loaded.skipped,
                        })?;
                        match db.catchup_recording(
                            id,
                            &stamp,
                            &r,
                            if loaded.retry { "retry" } else { "added" },
                            &detail,
                        ) {
                            Ok(added) => {
                                run.p.recordings += u32::from(added);
                                recordings.insert(id.clone(), r);
                            }
                            Err(ArchiveError::Invalid(reason)) => {
                                run.record_failure(id, &stamp, false, &reason, recordings.get(id))?;
                                run.skip(&reason);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) => {
                    run.record_failure(id, &stamp, e.retry, &e.message, recordings.get(id))?;
                    run.skip(&e.message);
                }
            }
            run.step();
        }
    }
    import_transcripts(&mut run, &inv, &recordings, &mut journal)
}

fn loose(
    id: &str,
    file: &FileStamp,
    probe: &mut impl FnMut(&File, &Path) -> Result<u64, String>,
) -> Result<recording::Loaded, recording::LoadError> {
    let error = |message: String, retry| recording::LoadError { message, retry };
    let mut held = file.open().map_err(|e| error(e, true))?;
    let frames = probe(&held, &file.path).map_err(|e| error(e, false))?;
    if frames == 0 {
        return Err(error("The recording contains no audio.".into(), false));
    }
    held.rewind().map_err(|e| error(e.to_string(), true))?;
    let hash = archive::sha256_reader(held).map_err(|e| error(e.to_string(), true))?;
    let end = file.unix_ms();
    let start = end - (frames.div_ceil(48) as i64);
    let label = file
        .path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok(recording::Loaded {
        recording: Recording {
            folder: file.path.parent().unwrap().to_owned(),
            recording: id.into(),
            session: id.into(),
            first: 0,
            end: frames,
            started_at: start,
            ended_at: end,
            title: recording::title(std::slice::from_ref(&label), start),
            complete: true,
            tracks: vec![Track {
                ordinal: None,
                label,
                parts: vec![Part {
                    file: file.clone(),
                    seq: 0,
                    saved_start: 0,
                    frames,
                    sha256: hash,
                }],
                gap_frames: 0,
                gaps: vec![],
                uncertain: true,
            }],
            overlaps: vec![],
            spans: vec![],
            folders: vec![],
        },
        skipped: vec![],
        retry: false,
    })
}

struct BadInput {
    message: String,
    retry: bool,
}
impl BadInput {
    fn invalid(e: impl ToString) -> Self {
        Self {
            message: e.to_string(),
            retry: false,
        }
    }
    fn retry(e: impl ToString) -> Self {
        Self {
            message: e.to_string(),
            retry: true,
        }
    }
}

fn read_text(stamp: &FileStamp) -> Result<String, BadInput> {
    let mut text = String::new();
    stamp
        .open()
        .map_err(BadInput::retry)?
        .read_to_string(&mut text)
        .map_err(BadInput::invalid)?;
    Ok(text)
}

fn load_live(
    pair: &Pair,
    journal: &mut impl FnMut(&Path, Option<&str>) -> Result<LiveJournal, String>,
) -> Result<LiveJournal, BadInput> {
    let index = pair
        .index
        .as_ref()
        .ok_or_else(|| BadInput::invalid("The saved transcript is missing its timing file."))?;
    let _index = index.open().map_err(BadInput::retry)?;
    let _text = match &pair.text {
        Some(text) => Some(text.open().map_err(BadInput::retry)?),
        None => None,
    };
    if let Some(receipt) = &pair.receipt {
        let file = _text.as_ref().ok_or_else(|| {
            BadInput::invalid("The text file named by the transcript receipt is missing.")
        })?;
        if !archive::sha256_reader(file)
            .map_err(BadInput::retry)?
            .eq_ignore_ascii_case(&receipt.text_sha256)
        {
            return Err(BadInput::invalid(
                "The saved transcript text differs from its receipt.",
            ));
        }
    }
    let verified = journal(
        &index.path,
        pair.receipt.as_ref().map(|r| r.journal_sha256.as_str()),
    )
    .map_err(|_| {
        let reason = if pair.receipt.is_some() {
            "could not be verified as the finished transcript named in its receipt."
        } else {
            "does not contain the timing information of a finished transcript."
        };
        BadInput::invalid(format!("{} {reason}", index.path.display()))
    })?;
    if pair
        .receipt
        .as_ref()
        .is_some_and(|r| r.interval != verified.interval)
    {
        return Err(BadInput::invalid(
            "The saved transcript belongs to a different recording than its receipt.",
        ));
    }
    Ok(verified)
}

fn load_batch(pair: &Pair) -> Result<Vec<(i64, i64, String)>, BadInput> {
    let cues = if let Some(index) = &pair.index {
        archive::parse_transcript_json(&read_text(index)?)
    } else if let Some(text) = &pair.text {
        let text = read_text(text)?;
        let text = text.trim();
        (!text.is_empty()).then(|| vec![(0, 0, text.to_owned())])
    } else {
        None
    };
    cues.filter(|rows| {
        !rows.is_empty()
            && rows
                .iter()
                .all(|(a, b, _)| *a >= 0 && b >= a && *b <= i64::MAX / 48)
    })
    .ok_or_else(|| {
        BadInput::invalid("The saved transcript contains no readable text or has invalid times.")
    })
}

fn import_transcripts(
    run: &mut Run<'_>,
    inv: &Inventory,
    records: &BTreeMap<String, Recording>,
    journal: &mut impl FnMut(&Path, Option<&str>) -> Result<LiveJournal, String>,
) -> archive::Result<()> {
    let mut by_batch: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut by_overlap: BTreeMap<&str, Vec<(&str, &Recording)>> = BTreeMap::new();
    if inv.transcripts.is_empty() {
        return Ok(());
    }
    let mut mapping = BTreeMap::new();
    for (id, r) in records {
        // Hash each mapping once, not once per neighbouring transcript. If a recovered
        // timeline changes any mapping, unchanged text must be attached to its new bounds.
        use sha2::Digest;
        let digest = format!("{:x}", sha2::Sha256::digest(encoded(r)?));
        mapping.insert(id.as_str(), digest);
        for track in &r.tracks {
            for part in &track.parts {
                if let (Some(dir), Some(stem)) = (
                    part.file.path.parent(),
                    part.file.path.file_stem().and_then(|s| s.to_str()),
                ) {
                    by_batch
                        .entry((key(dir), discovery::batch_stem(stem)))
                        .or_default()
                        .push((id.as_str(), r, part));
                }
            }
        }
        for overlap in &r.overlaps {
            by_overlap
                .entry(&overlap.interval)
                .or_default()
                .push((id, r));
        }
    }
    let jobs = run.batch_jobs(&inv.jobs)?;
    let mut by_output = BTreeMap::new();
    for job in &jobs {
        for path in Some(&job.text).into_iter().chain(job.json.as_ref()) {
            if let Some((_, hash)) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(discovery::batch_source)
                && job.identity.starts_with(hash)
            {
                by_output
                    .entry(key(path))
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(job));
            }
        }
    }
    let mut pending = Vec::new();
    for (id, pair) in &inv.transcripts {
        let live = pair.live;
        let kind = if live { "live" } else { "batch" };
        let name = pair.base.file_name().and_then(|v| v.to_str()).unwrap_or("");
        let interval = pair
            .receipt
            .as_ref()
            .map(|r| r.interval.as_str())
            .or_else(|| name.strip_prefix("Transcript-"));
        let mut links = Vec::new();
        if live && let Some(interval) = interval {
            if let Some(v) = by_overlap.get(interval) {
                links.extend_from_slice(v);
            }
            if pair.receipt.is_none()
                && let Some((base, n)) = interval.rsplit_once('-')
                && n.parse::<u32>().is_ok()
                && let Some(v) = by_overlap.get(base)
            {
                links.extend_from_slice(v);
            }
        }
        let mut seen = BTreeSet::new();
        links.retain(|(id, _)| seen.insert(*id));
        let matched = pair.source_stem.as_ref().and_then(|stem| {
            let output = pair.index.as_ref().or(pair.text.as_ref())?;
            let job = by_output.get(&key(&output.path)).copied().flatten()?;
            let name = (key(pair.base.parent()?), stem.clone());
            let [known] = by_batch.get(&name)?.as_slice() else {
                return None;
            };
            if !job.source_sha256.eq_ignore_ascii_case(&known.2.sha256) {
                return None;
            }
            let bound = (
                known.0,
                known.1,
                known.2,
                job.chunk_offset_frames.zip(job.chunk_frames),
            );
            // Missing media does not detach its transcript. A different or ambiguous present
            // file, on the other hand, is not proof of which source produced this output.
            match inv.media.get(&name).map(Vec::as_slice) {
                None => Some(bound),
                Some([listed])
                    if listed.modified == known.2.file.modified
                        && listed.bytes == known.2.file.bytes
                        && key(&listed.path) == key(&known.2.file.path) =>
                {
                    Some(bound)
                }
                _ => None,
            }
        });
        let dependencies: Vec<_> = links.iter().map(|(id, _)| (*id, &mapping[id])).collect();
        let attachment = matched.map(|(id, _, p, chunk)| (id, &mapping[id], &p.file.path, chunk));
        if pair.index.is_none()
            && let Some((old, out, _)) = run.ledger.get(&(kind.to_owned(), id.clone()))
            && out == "added"
            && let Ok(previous) = serde_json::from_str::<serde_json::Value>(old)
            && !previous[0].is_null()
            && (live || Some(&previous[4]) == serde_json::to_value(attachment).ok().as_ref())
        {
            // Losing only the timing file leaves its verified projection intact; losing
            // the media binding as well must not keep old words on replacement audio.
            continue;
        }
        let stamp = encoded(&(
            &pair.index,
            &pair.text,
            &pair.receipt,
            dependencies,
            attachment,
        ))?;
        if run.cached(kind, id, &stamp).is_none() {
            pending.push((id, pair, kind, stamp, links, matched));
        }
    }
    if !pending.is_empty() {
        run.phase(Phase::Transcripts, pending.len());
    }
    for (id, pair, kind, stamp, mut links, matched) in pending {
        let result = if kind == "live" {
            load_live(pair, journal).map(|j| {
                links.retain(|(_, r)| {
                    r.session == j.session
                        && r.overlaps
                            .iter()
                            .any(|o| o.interval == j.interval && o.first < j.end && j.first < o.end)
                });
                run.db.catchup_live(id, &stamp, &j, &links)
            })
        } else {
            load_batch(pair).map(|cues| {
                let file = pair
                    .index
                    .as_ref()
                    .or(pair.text.as_ref())
                    .expect("batch has a listed file");
                run.db.catchup_batch_range(
                    id,
                    &stamp,
                    &file.path,
                    file.unix_ms(),
                    matched.map(|(id, r, p, chunk)| (id, r, p.file.path.as_path(), chunk)),
                    &cues,
                )
            })
        };
        match result {
            Ok(Ok(added)) => run.p.transcripts += u32::from(added),
            Ok(Err(ArchiveError::Invalid(e))) => {
                run.mark(kind, id, &stamp, "skipped", &e)?;
                run.skip(&e);
            }
            Ok(Err(e)) => return Err(e),
            Err(e) => {
                run.mark(
                    kind,
                    id,
                    &stamp,
                    if e.retry { "retry" } else { "skipped" },
                    &e.message,
                )?;
                run.skip(&e.message);
            }
        }
        run.step();
    }
    Ok(())
}
