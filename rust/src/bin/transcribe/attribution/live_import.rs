//! Import a completed live interval without replaying recognition.
#[cfg(test)]
mod tests;
mod timeline;
use super::model::{Manifest, SCHEMA_MAJOR, Session, Source, Speaker, Turn, stable_id};
use super::{export, store};
use crate::jobs;
use audio_capture::archive::{
    CoverageState, LiveIndexProvenance, LiveIndexSource, LiveIndexWindow, NewTurn, SourceKind,
    Store,
};
use audio_capture::catchup::{LiveJournal, Passage};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

type Result<T> = std::result::Result<T, String>;
type Media = (PathBuf, PathBuf, PathBuf);
type Range = (u64, u64);
fn pinned(path: &Path) -> Result<File> {
    export::local_destination(path)?;
    pin_file(path)
}

fn pin_file(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| format!("Cannot open selected file: {e}"))?;
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Select a regular file.".into());
    }
    Ok(f)
}
fn hash(file: &mut File) -> Result<String> {
    let value = jobs::digest(&mut *file)?;
    file.rewind().map_err(|e| e.to_string())?;
    Ok(value)
}

fn journal_ended_at(file: &File) -> Result<i64> {
    // Version 1 has no wall clock. File finalization is an estimate, not a recording timestamp.
    let end = file
        .metadata()
        .and_then(|m| m.modified())
        .map_err(|e| e.to_string())?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    i64::try_from(end).map_err(|_| "Invalid index date.".into())
}

fn lines(file: &File, mut consume: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader)
            .take(4 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut buf)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if n > 4 * 1024 * 1024 || buf.last() != Some(&b'\n') {
            return Err("Oversized or unfinished index record.".into());
        }
        consume(serde_json::from_slice(&buf).map_err(|e| format!("Invalid index record: {e}"))?)?;
    }
    Ok(())
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| format!("Missing text field {key}"))
}
fn number(v: &Value, key: &str) -> Result<u64> {
    v[key]
        .as_u64()
        .ok_or_else(|| format!("Missing integer field {key}"))
}
fn range(v: &Value, a: &str, b: &str) -> Result<Range> {
    let pair = (number(v, a)?, number(v, b)?);
    if pair.1 < pair.0 {
        return Err("Reversed frame range.".into());
    }
    Ok(pair)
}
#[derive(Default)]
struct Index {
    session: Session,
    capture: String,
    interval: String,
    start: u64,
    cutoff: u64,
    labels: Vec<String>,
    recordings: BTreeMap<String, Range>,
    bounds: BTreeMap<String, Range>,
}
fn speaker(session: &mut Session, known: &mut BTreeSet<String>, id: String) -> String {
    if known.insert(id.clone()) {
        session.speakers.push(Speaker {
            speaker_id: id.clone(),
            name_status: "anonymous".into(),
            ..Default::default()
        })
    }
    id
}
fn parse(file: &File, digest: &str) -> Result<Index> {
    let mut index = Index::default();
    let mut sequence = 0;
    let mut sealed = false;
    let mut turn_indices = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut max_frame = 0;
    let mut counts = (0u64, 0u64);
    let mut source_lookup = BTreeMap::new();
    lines(file, |v| {
        sequence += 1;
        let kind = string(&v, "type")?;
        if sealed || number(&v, "sequence")? != sequence || (sequence == 1) != (kind == "begin") {
            return Err("Invalid order in live segment index.".into());
        }
        if kind == "begin" {
            if number(&v, "schema")? != 1 {
                return Err("Unsupported live index version.".into());
            }
            index.capture = string(&v, "session")?.to_owned();
            index.interval = string(&v, "interval")?.to_owned();
            index.start = number(&v, "start_frame")?;
            max_frame = index.start;
            let id = stable_id("live", &[&index.capture, &index.interval]);
            index.session = Session {
                schema_major: SCHEMA_MAJOR,
                session_id: id.clone(),
                shared_clock: true,
                revision: 1,
                analysis_id: digest.to_owned(),
                ..Default::default()
            };
            index.labels = serde_json::from_value(v["sources"].clone())
                .map_err(|_| "Index needs ordered source labels.")?;
            if index.labels.is_empty() || index.labels.len() > 128 {
                return Err("Invalid live source count.".into());
            }
            for (i, label) in index.labels.iter().enumerate() {
                if label.is_empty() || source_lookup.insert(label.clone(), i).is_some() {
                    return Err("Live source labels must be unique.".into());
                }
                let source_id = stable_id("src", &[&id, &i.to_string()]);
                index.session.sources.push(Source {
                    artifact_id: stable_id("artifact", &[&source_id, digest]),
                    source_id,
                    role: "other".into(),
                    sha256: digest.to_owned(),
                    status: "silent".into(),
                    provenance: json!({
                        "time_basis": "capture_session",
                        "source_label": label,
                        "start_frame": index.start,
                        "refinements": []
                    }),
                    ..Default::default()
                });
            }
            return Ok(());
        }
        if kind == "end" {
            let cutoff = number(&v, "cutoff_frame")?;
            if cutoff < max_frame || (number(&v, "speech_entries")?, number(&v, "gaps")?) != counts
            {
                return Err("Final count or cutoff differs from the index.".into());
            }
            index.cutoff = cutoff;
            index.session.complete = !v["incomplete"]
                .as_bool()
                .ok_or("Missing completion state.")?;
            for s in &mut index.session.sources {
                s.provenance["recording_overlaps_frames"] = json!(index.recordings);
                s.duration_ms = Some((cutoff - index.start).div_ceil(48));
                s.provenance["cutoff_frame"] = json!(cutoff);
                if !s.gaps.is_empty() || !index.session.complete {
                    s.status = "partial".into()
                }
            }
            sealed = true;
            return Ok(());
        }
        if kind == "recording" {
            let bound = range(&v, "start_frame", "end_frame")?;
            if bound.0 < index.start
                || index
                    .recordings
                    .insert(string(&v, "id")?.into(), bound)
                    .is_some()
            {
                return Err("Invalid recording overlap.".into());
            }
            max_frame = max_frame.max(bound.1);
            return Ok(());
        }
        let src = *source_lookup
            .get(string(&v, "source")?)
            .ok_or("Unknown source in live index.")?;
        let source = &mut index.session.sources[src];
        if kind == "timing" {
            let f = number(&v, "frame")?;
            max_frame = max_frame.max(f);
            source
                .gaps
                .push(json!({"kind":"timing","start_ms":f/48,"frame":f}));
            return Ok(());
        }
        let (a, b) = range(&v, "start_frame", "end_frame")?;
        if a < index.start {
            return Err("Live record precedes interval.".into());
        }
        max_frame = max_frame.max(b);
        match kind {
            "request" => {}
            "speaker_revision" => {}
            "gap" | "skipped" => {
                counts.1 += u64::from(kind == "gap");
                source.gaps.push(json!({
                    "kind": if kind=="gap" {"recognition"} else {"coverage"},
                    "event": kind,
                    "reason": v["reason"].as_str(),
                    "start_ms": a / 48,
                    "end_ms": b.div_ceil(48),
                    "start_frame": a,
                    "end_frame": b
                }));
            }
            "speech" => {
                let raw = string(&v, "text")?;
                counts.0 += u64::from(!raw.trim().is_empty());
                if raw.is_empty() {
                    return Ok(());
                }
                let offset = source.raw_text.len();
                source.raw_text.push_str(raw);
                source.status = "success".into();
                let sid = source.source_id.clone();
                let artifact = source.artifact_id.clone();
                let parts = v["segments"].as_array().filter(|s| !s.is_empty());
                let mut pos = 0;
                let mut last = a;
                for (i, part) in parts
                    .map_or(std::slice::from_ref(&v), Vec::as_slice)
                    .iter()
                    .enumerate()
                {
                    let (x, y) = range(part, "start_frame", "end_frame")?;
                    let text = string(part, "text")?;
                    if x < last || y > b || !raw[pos..].starts_with(text) {
                        return Err("Timed speech differs from its original chunk.".into());
                    }
                    last = y;
                    let key = stable_id("turn", &[&sid, string(&v, "id")?, &i.to_string()]);
                    if index.bounds.insert(key.clone(), (x, y)).is_some() {
                        return Err("Duplicate live turn.".into());
                    }
                    let ids = part["speaker"]
                        .as_str()
                        .filter(|s| parts.is_some() && !s.is_empty())
                        .map(|l| {
                            speaker(
                                &mut index.session,
                                &mut seen,
                                stable_id("spk", &[&sid, "live", l]),
                            )
                        })
                        .into_iter()
                        .collect::<Vec<_>>();
                    turn_indices.insert(key.clone(), index.session.turns.len());
                    index.session.turns.push(Turn {
                        turn_id: key,
                        source_id: sid.clone(),
                        artifact_id: artifact.clone(),
                        raw_text: text.into(),
                        attribution: if ids.is_empty() {
                            "unresolved"
                        } else {
                            "provisional"
                        }
                        .into(),
                        timing_method: if parts.is_some() {
                            "provider_segment"
                        } else {
                            "chunk"
                        }
                        .into(),
                        span_bytes: [offset + pos, offset + pos + text.len()],
                        start_ms: Some(x / 48),
                        end_ms: Some(y.div_ceil(48)),
                        speaker_ids: ids,
                        ..Default::default()
                    });
                    pos += text.len();
                }
                if pos != raw.len() {
                    return Err("Timed speech omits original text.".into());
                }
            }
            _ => return Err("Unknown live index record.".into()),
        }
        if let Some(assignments) = v["assignments"].as_array() {
            let sid = &index.session.sources[src].source_id;
            let sid = sid.clone();
            for row in assignments {
                let id = stable_id(
                    "turn",
                    &[
                        &sid,
                        string(row, "id")?,
                        &number(row, "ordinal")?.to_string(),
                    ],
                );
                if index.bounds.get(&id) != Some(&range(row, "start_frame", "end_frame")?) {
                    return Err("Speaker revision refers to a different speech span.".into());
                }
                let i = turn_indices[&id];
                if index.session.turns[i].timing_method == "chunk" {
                    return Err("Speaker revision requires timed speech.".into());
                }
                let epoch = number(row, "epoch")?.to_string();
                let ids = row["speaker"]
                    .as_str()
                    .map(|s| {
                        speaker(
                            &mut index.session,
                            &mut seen,
                            stable_id("spk", &[&sid, "local-live", &epoch, s]),
                        )
                    })
                    .into_iter()
                    .collect::<Vec<_>>();
                let t = &mut index.session.turns[i];
                t.attribution = if ids.is_empty() {
                    "unresolved"
                } else {
                    "provisional"
                }
                .into();
                t.speaker_ids = ids;
            }
        }
        Ok(())
    })?;
    if !sealed {
        return Err("Select a finalized live transcript index.".into());
    }
    super::verify_spans(&index.session)?;
    super::order_turns(&mut index.session);
    Ok(index)
}
enum IndexChoice<'a> {
    Manual,
    Discovered,
    Published(&'a str),
}

fn read_index<'a>(path: &'a Path, choice: IndexChoice<'_>) -> Result<PinnedIndex<'a>> {
    if !path
        .file_name()
        .and_then(|f| f.to_str())
        .is_some_and(|l| l.ends_with(".segments.jsonl"))
    {
        return Err("Select the completed .segments.jsonl index.".into());
    }
    // Publication receipts and catchup discovery can select files on a share;
    // the legacy manual picker remains restricted to local destinations.
    let mut file = match choice {
        IndexChoice::Manual => pinned(path)?,
        IndexChoice::Discovered | IndexChoice::Published(_) => pin_file(path)?,
    };
    let digest = hash(&mut file)?;
    if matches!(choice, IndexChoice::Published(expected) if expected != digest) {
        return Err("The index differs from the verified transcript publication.".into());
    }
    let index = parse(&file, &digest)?;
    Ok(PinnedIndex {
        path,
        index,
        digest,
        file,
    })
}

fn live_coverage(source: &Source) -> CoverageState {
    match source.status.as_str() {
        "silent" => CoverageState::Silent,
        "success" => CoverageState::Complete,
        _ => CoverageState::Partial,
    }
}

pub(crate) fn catchup_journal(path: &Path, expected_digest: Option<&str>) -> Result<LiveJournal> {
    let choice = expected_digest.map_or(IndexChoice::Discovered, IndexChoice::Published);
    let PinnedIndex {
        index,
        digest,
        file,
        ..
    } = read_index(path, choice)?;
    // The sealed parser proves that the cutoff bounds every retained frame.
    i64::try_from(index.cutoff).map_err(|_| "Live index frame is outside the supported range.")?;
    let ended_at = journal_ended_at(&file)?;
    let complete = index.session.complete
        && index
            .session
            .sources
            .iter()
            .all(|s| live_coverage(s) != CoverageState::Partial);
    let ordinals: BTreeMap<_, _> = index
        .session
        .sources
        .iter()
        .enumerate()
        .map(|(ordinal, source)| (source.source_id.as_str(), ordinal))
        .collect();
    let mut turns = Vec::with_capacity(index.session.turns.len());
    for turn in index.session.turns {
        let &(first, end) = index
            .bounds
            .get(&turn.turn_id)
            .ok_or("Missing source timing.")?;
        turns.push(Passage {
            ordinal: ordinals[turn.source_id.as_str()],
            first,
            end,
            text: turn.raw_text,
        });
    }
    Ok(LiveJournal {
        id: index.session.session_id,
        digest,
        session: index.capture,
        interval: index.interval,
        first: index.start,
        end: index.cutoff,
        ended_at,
        complete,
        labels: index.labels,
        turns,
    })
}

pub(crate) struct ArchivedIndex {
    pub window: String,
    pub origin: u64,
    sources: usize,
    turns: usize,
    already_archived: bool,
}

// Keep the validated file pinned through the transaction. The GUI supplies
// the digest from its own verified receipt; manual import explicitly selects
// the index. Neither route opens a recording, a PCM sidecar, or even the TXT.
struct PinnedIndex<'a> {
    path: &'a Path,
    index: Index,
    digest: String,
    file: File,
}

#[derive(Debug)]
pub(crate) enum PublishedIndexError {
    Unverified,
    NotArchived,
}

pub(crate) fn archive_verified_into(
    path: &Path,
    store: &Store,
    expected_digest: &str,
) -> std::result::Result<ArchivedIndex, PublishedIndexError> {
    let verified = read_index(path, IndexChoice::Published(expected_digest))
        .map_err(|_| PublishedIndexError::Unverified)?;
    archive_into(verified, store).map_err(|_| PublishedIndexError::NotArchived)
}

pub(crate) fn parse_archive_id(value: Option<std::ffi::OsString>) -> Result<String> {
    value
        .and_then(|s| s.into_string().ok())
        .filter(|id| audio_capture::archive::valid_library_id(id))
        .ok_or_else(|| "--archive-id requires the original library's canonical UUID".into())
}

fn open_existing_library(path: &Path, id: Option<&str>) -> audio_capture::archive::Result<Store> {
    match id {
        Some(id) => Store::open_existing_bound(path, id),
        None => Store::open_existing(path),
    }
}

pub(crate) fn archive_cli(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
    const USAGE: &str = "Usage: transcribe archive-live INDEX.segments.jsonl [--existing-library ABSOLUTE_DB [--archive-id UUID] --index-sha256 SHA256]";
    let path = args.next().map(PathBuf::from).ok_or(USAGE)?;
    let mut existing: Option<PathBuf> = None;
    let mut id = None;
    let mut index_sha256 = None;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--existing-library") if existing.is_none() => {
                let path = PathBuf::from(args.next().ok_or(USAGE)?);
                if !path.is_absolute() {
                    return Err(USAGE.into());
                }
                existing = Some(path);
            }
            Some("--archive-id") if id.is_none() => id = Some(parse_archive_id(args.next())?),
            Some("--index-sha256") if index_sha256.is_none() => {
                let digest = args.next().and_then(|s| s.into_string().ok())
                    .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                    .ok_or("--index-sha256 requires the original publication's 64 lowercase hexadecimal SHA-256 digits")?;
                index_sha256 = Some(digest);
            }
            _ => return Err(USAGE.into()),
        }
    }
    match (&existing, &index_sha256) {
        (Some(_), Some(_)) => {}
        (None, None) if id.is_none() => {}
        // The guided command ends with the digest; a cut or edited copy of it must
        // not import some other valid index into the original library.
        (Some(_), None) => {
            return Err("--existing-library requires the --index-sha256 value from the original warning. Copy the whole command.".into());
        }
        _ => return Err(USAGE.into()),
    }
    let choice = match index_sha256.as_deref() {
        Some(digest) => IndexChoice::Published(digest),
        None => IndexChoice::Manual,
    };
    let index = read_index(&path, choice)?;
    let store = if let Some(path) = existing {
        open_existing_library(&path, id.as_deref())
            .map_err(|e| format!("Cannot open the original existing library: {e}"))?
    } else {
        let library = audio_capture::library::bind_archive()?;
        audio_capture::library::open_archive(&library).map_err(|e| e.to_string())?
    };
    let result = archive_into(index, &store)?;
    println!(
        "{} {}: {} sources, {} turns. No audio was accessed.",
        if result.already_archived {
            "Transcript was already in the library:"
        } else {
            "Archived"
        },
        result.window,
        result.sources,
        result.turns
    );
    Ok(())
}

fn archive_into(input: PinnedIndex<'_>, store: &Store) -> Result<ArchivedIndex> {
    let PinnedIndex {
        path,
        index,
        digest,
        file,
    } = input;
    let mut sources = Vec::new();
    for (source, label) in index.session.sources.iter().zip(&index.labels) {
        let mut spans: Vec<_> = source
            .gaps
            .iter()
            .filter(|g| g["event"] == "gap")
            .map(|g| range(g, "start_frame", "end_frame"))
            .collect::<Result<_>>()?;
        spans.sort_unstable();
        let (mut total, mut last) = (0u64, index.start);
        for (a, b) in spans {
            total += b.saturating_sub(a.max(last));
            last = last.max(b);
        }
        sources.push(LiveIndexSource {
            id: &source.source_id,
            label,
            kind: match label.as_str() {
                "Microphone" => SourceKind::Microphone,
                "System audio" => SourceKind::System,
                _ => SourceKind::Unknown,
            },
            coverage: live_coverage(source),
            gap_ms: total.div_ceil(48) as i64,
        });
    }
    let mut turns = Vec::with_capacity(index.session.turns.len());
    let mut turn_frames = Vec::with_capacity(index.session.turns.len());
    for t in &index.session.turns {
        let &(a, b) = index
            .bounds
            .get(&t.turn_id)
            .ok_or("Missing source timing.")?;
        turn_frames.push((a, b));
        turns.push(NewTurn {
            source_id: Some(&t.source_id),
            start_ms: ((a - index.start) / 48) as i64,
            end_ms: (b - index.start).div_ceil(48) as i64,
            text: &t.raw_text,
            confidence: None,
            person_id: None,
        });
    }
    let ended_at = journal_ended_at(&file)?;
    let duration = index
        .session
        .sources
        .first()
        .and_then(|s| s.duration_ms)
        .ok_or("Missing interval duration.")? as i64;
    let title = format!(
        "{} (live index)",
        path.file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(".segments.jsonl"))
            .unwrap_or("Transcript")
    );
    let outcome = store
        .import_live_rows(
            &LiveIndexWindow {
                id: &index.session.session_id,
                digest: &digest,
                title: &title,
                started_at: ended_at - duration,
                ended_at,
                complete: index.session.complete
                    && sources.iter().all(|s| s.coverage != CoverageState::Partial),
                sources: &sources,
                turns: &turns,
            },
            Some(&LiveIndexProvenance {
                session: &index.capture,
                interval: &index.interval,
                origin: index.start,
                cutoff: index.cutoff,
                turn_frames: &turn_frames,
            }),
        )
        .map_err(|e| e.to_string())?;
    Ok(ArchivedIndex {
        window: outcome.window,
        already_archived: outcome.already_archived,
        origin: index.start,
        sources: sources.len(),
        turns: turns.len(),
    })
}

#[cfg(test)]
#[test]
fn published_index_only_import_anchors_exact_scope_and_retries_without_new_turns() {
    use std::io::Write;
    let index_path = std::env::temp_dir().join(format!(
        "{}.segments.jsonl",
        super::model::new_id("archive_only_test").unwrap()
    ));
    let mut file = File::create_new(&index_path).unwrap();
    for row in [
        json!({"type":"begin","sequence":1,"schema":1,"session":"session","interval":"interval","sources":["Mic","App"],"start_frame":101}),
        json!({"type":"request","sequence":2,"source":"App","id":"line","start_frame":104,"end_frame":305}),
        json!({"type":"speech","sequence":3,"source":"App","id":"line","start_frame":104,"end_frame":305,"text":"from app"}),
        json!({"type":"recording","sequence":4,"id":"absent-recording","start_frame":101,"end_frame":305}),
        json!({"type":"end","sequence":5,"cutoff_frame":305,"speech_entries":1,"gaps":0,"incomplete":false}),
    ] {
        writeln!(file, "{row}").unwrap();
    }
    drop(file);
    let digest = hash(&mut pinned(&index_path).unwrap()).unwrap();
    let store = Store::open_in_memory().unwrap();
    let window = stable_id("live", &["session", "interval"]);
    assert!(archive_verified_into(&index_path, &store, "not the published digest").is_err());
    assert!(store.latest_transcript(&window).unwrap().is_none());
    let first = archive_verified_into(&index_path, &store, &digest).unwrap();
    assert_eq!(
        (
            first.window.as_str(),
            first.origin,
            first.sources,
            first.turns
        ),
        (window.as_str(), 101, 2, 1)
    );
    let original = store.latest_transcript(&window).unwrap().unwrap();
    assert_eq!(
        original.turns[0].source_id.as_ref(),
        Some(&stable_id("src", &[&window, "1"]))
    );
    assert_eq!(
        (original.turns[0].start_ms, original.turns[0].end_ms),
        (0, 5)
    );
    archive_verified_into(&index_path, &store, &digest).unwrap();
    assert_eq!(store.latest_transcript(&window).unwrap().unwrap(), original);

    // Strict recovery must not initialize a missing file, nor add any rows
    // to a different, otherwise valid library found at the same path.
    let db = index_path.with_extension("db");
    let retry = |id: &str| {
        archive_cli(
            [
                index_path.clone().into_os_string(),
                "--existing-library".into(),
                db.clone().into_os_string(),
                "--archive-id".into(),
                id.into(),
                "--index-sha256".into(),
                digest.as_str().into(),
            ]
            .into_iter(),
        )
    };
    let wrong = Store::open_in_memory().unwrap().library_id().unwrap();
    assert!(retry(&wrong).is_err());
    assert!(!db.exists());
    let target = Store::open(&db).unwrap();
    let original_id = target.library_id().unwrap();
    assert!(retry(&wrong).is_err());
    assert!(target.latest_transcript(&window).unwrap().is_none());

    // A blocked Stop import must not turn into a late success once the other
    // connection releases its lock. A deliberate retry uses a fresh grant.
    {
        use std::time::{Duration, Instant};
        let mut writer = Store::open_existing_bound(&db, &original_id).unwrap();
        let budget = audio_capture::archive::LiveWriteGuard::default();
        writer.set_live_write_guard(budget.clone());
        let other = rusqlite::Connection::open(&db).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let before = Instant::now();
        let limit = before + Duration::from_millis(100);
        budget.set_deadlines(before, limit, limit);
        assert!(matches!(
            archive_verified_into(&index_path, &writer, &digest),
            Err(PublishedIndexError::NotArchived)
        ));
        assert!(
            before.elapsed() < Duration::from_secs(2),
            "live import ignored its deadline"
        );
        other.execute_batch("ROLLBACK").unwrap();
        assert!(matches!(
            archive_verified_into(&index_path, &writer, &digest),
            Err(PublishedIndexError::NotArchived)
        ));
        assert!(target.latest_transcript(&window).unwrap().is_none());
    }
    // This replacement is a different valid, sealed index for the *same*
    // session and interval. Source/window/ordinal checks cannot detect it.
    let original_bytes = std::fs::read_to_string(&index_path).unwrap();
    let replacement = original_bytes.replacen("from app", "from another publication", 1);
    assert_ne!(replacement, original_bytes);
    std::fs::write(&index_path, replacement).unwrap();
    let other = Store::open_in_memory().unwrap();
    archive_into(
        read_index(&index_path, IndexChoice::Manual).unwrap(),
        &other,
    )
    .unwrap();
    assert_eq!(
        other.latest_transcript(&window).unwrap().unwrap().turns[0].text,
        "from another publication"
    );
    assert!(retry(&original_id).is_err());
    assert!(target.latest_transcript(&window).unwrap().is_none());
    // A display that cut the trailing digest must not leave a runnable, unverified prefix.
    let truncated = archive_cli(
        [
            index_path.clone().into_os_string(),
            "--existing-library".into(),
            db.clone().into_os_string(),
            "--archive-id".into(),
            original_id.as_str().into(),
        ]
        .into_iter(),
    );
    assert!(truncated.unwrap_err().contains("--index-sha256"));
    assert!(target.latest_transcript(&window).unwrap().is_none());
    std::fs::write(&index_path, original_bytes).unwrap();
    retry(&original_id).unwrap();
    assert_eq!(
        target.latest_transcript(&window).unwrap().unwrap().turns[0].text,
        "from app"
    );
    drop(target);
    std::fs::remove_file(db).unwrap();
    std::fs::remove_file(index_path).unwrap();
}

#[cfg(test)]
#[test]
fn archive_live_reuses_catchup_window_for_followup_people_linking() {
    use audio_capture::archive::voices::NewEvidence;
    use audio_capture::catchup::{FileStamp, Overlap, Part, Recording, Track};
    let dir = std::env::temp_dir().join(super::model::new_id("routed-live").unwrap());
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("Transcript-live-routed.segments.jsonl");
    std::fs::write(&path, concat!(
        "{\"type\":\"begin\",\"sequence\":1,\"schema\":1,\"session\":\"s\",\"interval\":\"live-routed\",\"start_frame\":12,\"sources\":[\"Microphone\"]}\n",
        "{\"type\":\"speech\",\"sequence\":2,\"source\":\"Microphone\",\"id\":\"one\",\"start_frame\":12,\"end_frame\":48012,\"text\":\"Copper routing\"}\n",
        "{\"type\":\"end\",\"sequence\":3,\"cutoff_frame\":48012,\"speech_entries\":1,\"gaps\":0,\"incomplete\":false}\n"
    )).unwrap();
    let j = catchup_journal(&path, None).unwrap();
    let db = dir.join("private.db");
    let store = Store::open(&db).unwrap();
    let r = Recording {
        folder: dir.clone(),
        recording: "r".into(),
        session: j.session.clone(),
        first: j.first,
        end: j.end,
        started_at: 0,
        ended_at: 1000,
        title: "Recorded audio".into(),
        complete: true,
        tracks: vec![Track {
            ordinal: Some(0),
            label: "Microphone".into(),
            parts: vec![Part {
                file: FileStamp {
                    path: dir.join("mic.wav"),
                    bytes: 96044,
                    modified: 1,
                },
                seq: 0,
                saved_start: 0,
                frames: 48000,
                sha256: "01".repeat(32),
            }],
            gaps: vec![],
            gap_frames: 0,
            uncertain: false,
        }],
        overlaps: vec![Overlap {
            interval: j.interval.clone(),
            first: j.first,
            end: j.end,
        }],
        spans: vec![],
        folders: vec![],
    };
    store
        .catchup_recording(
            "r",
            "physical",
            &r,
            "added",
            &serde_json::to_string(&r).unwrap(),
        )
        .unwrap();
    let actual = store.catchup_recording_id("r").unwrap().unwrap();
    store
        .catchup_live("journal", "sealed", &j, &[("r", &r)])
        .unwrap();
    let original = store.latest_transcript(&actual).unwrap().unwrap();
    archive_cli(
        [
            path.clone().into_os_string(),
            "--existing-library".into(),
            db.clone().into_os_string(),
            "--index-sha256".into(),
            j.digest.as_str().into(),
        ]
        .into_iter(),
    )
    .unwrap();
    let published = archive_verified_into(&path, &store, &j.digest).unwrap();
    assert!(published.already_archived);
    assert_eq!(published.window, actual);
    let mut embedding = [0.0; 192];
    embedding[0] = 1.0;
    store
        .remember_voice(NewEvidence {
            session: &j.session,
            interval: &j.interval,
            source: 0,
            label: "Microphone",
            first: j.first,
            end: j.end,
            pcm: &[1; 16000],
            embedding: &embedding,
            quality: 0.95,
        })
        .unwrap();
    store
        .link_live_voices(&j.session, &j.interval, &published.window, published.origin)
        .unwrap();
    let example = store.voice_examples(None).unwrap().remove(0);
    assert_eq!(example.window_id.as_ref(), Some(&actual));
    assert_eq!(example.turn_id.as_ref(), Some(&original.turns[0].id));
    assert_eq!(store.list_windows(10).unwrap().len(), 1);
    assert_eq!(
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("SELECT count(*) FROM transcripts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) fn run(path: &Path, target: &Path, media: Option<&Media>) -> Result<Session> {
    export::local_destination(target)?;
    let PinnedIndex {
        mut index,
        digest,
        file: _file,
        ..
    } = read_index(path, IndexChoice::Manual)?;
    let refinement = media
        .map(|choice| timeline::prepare(&index, choice))
        .transpose()?;
    let manifest = Manifest {
        session_id: index.session.session_id.clone(),
        representation: "live".into(),
        shared_clock: true,
        ..Default::default()
    };
    let data = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
    match jobs::stage_and_publish_new(target, &data) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("Cannot publish live manifest: {e}")),
    }
    let existing = store::manifest(target)?;
    if existing.session_id != manifest.session_id || existing.representation != "live" {
        return Err("Manifest belongs to another session.".into());
    }
    let (context, naming_key) =
        super::name_context(target.parent().unwrap_or(Path::new(".")), &existing)?;
    index.session.naming_key = naming_key.clone();
    let baseline = store::update(target, &existing, |old| match old {
        Some(s) if s.analysis_id != digest => {
            Err("The original live index changed. Select its immutable version.".into())
        }
        Some(s) => Ok(s.clone()),
        None => Ok(index.session),
    })?;
    let Some(refinement) = refinement else {
        return Ok(baseline);
    };
    drop(baseline);
    store::update(target, &existing, |old| {
        let old = old.ok_or("Missing original live session.")?;
        let mut session = refinement.apply(old, &index.bounds)?;
        if session.revision != old.revision {
            super::naming::infer(&mut session, &context, existing.automatic_names)?;
            session.naming_key = naming_key;
        }
        Ok(session)
    })
}
