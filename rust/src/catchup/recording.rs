//! Discover saved recordings and keep their capture clock separate from their media clock.

mod media;
#[cfg(test)]
mod tests;
mod timeline;

use super::{FileStamp, Recording, Track};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf, Prefix};

const RATE: u64 = crate::record::SAMPLE_RATE;

#[derive(Debug)]
pub struct Loaded {
    pub recording: Recording,
    pub skipped: Vec<String>,
    pub retry: bool,
}

#[derive(Debug)]
pub struct LoadError {
    pub message: String,
    pub retry: bool,
}

impl LoadError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: false,
        }
    }

    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: true,
        }
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LoadError {}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Codec {
    Wav,
    Flac,
    Mp3,
    Opus,
}

impl Codec {
    fn extension(value: &str) -> Option<Self> {
        [
            ("wav", Self::Wav),
            ("flac", Self::Flac),
            ("mp3", Self::Mp3),
            ("opus", Self::Opus),
        ]
        .into_iter()
        .find_map(|(ext, codec)| value.eq_ignore_ascii_case(ext).then_some(codec))
    }

    fn format(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("opus-speech") {
            Some(Self::Opus)
        } else {
            Self::extension(value)
        }
    }
}

#[derive(Clone, Copy)]
struct Stem<'a> {
    base: &'a str,
    label: &'a str,
    id: &'a str,
    rotation: u32,
}

#[derive(Clone, Copy)]
struct AudioName<'a> {
    stem: Stem<'a>,
    codec: Codec,
    rollover: u32,
}

impl AudioName<'_> {
    fn position(self) -> (u32, u32) {
        (self.stem.rotation, self.rollover)
    }
}

#[derive(Clone, Copy)]
enum Member<'a> {
    Audio(AudioName<'a>),
    Manifest(Stem<'a>),
    Timeline { id: &'a str, partial: bool },
    Active(&'a str),
}

impl<'a> Member<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Audio(name) => name.stem.id,
            Self::Manifest(stem) => stem.id,
            Self::Timeline { id, .. } | Self::Active(id) => id,
        }
    }
}

fn valid_leaf(value: &str) -> bool {
    !value.is_empty()
        && !value.ends_with([' ', '.'])
        && !value
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}

fn strip_suffix<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let (head, tail) = value.split_at_checked(value.len().checked_sub(suffix.len())?)?;
    tail.eq_ignore_ascii_case(suffix).then_some(head)
}

fn number<T: std::str::FromStr>(value: &str) -> Option<T> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())?
}

fn part_suffix(value: &str, separator: char) -> Option<(&str, u32)> {
    let (base, part) = value.rsplit_once(separator)?;
    let (prefix, digits) = part.split_at_checked(4)?;
    prefix.eq_ignore_ascii_case("part").then_some(())?;
    Some((base, number(digits)?))
}

fn stem(value: &str) -> Option<Stem<'_>> {
    let (base, rotation) = part_suffix(value, '-').unwrap_or((value, 0));
    if base != value && rotation == 0 {
        return None;
    }
    let (label, id) = base.rsplit_once('-')?;
    (!label.is_empty()).then_some(())?;
    number::<u128>(id)?;
    Some(Stem {
        base,
        label,
        id,
        rotation,
    })
}

fn audio_name(value: &str) -> Option<AudioName<'_>> {
    let (base, ext) = value.rsplit_once('.')?;
    let codec = Codec::extension(ext)?;
    let (name, rollover) = if codec == Codec::Wav {
        part_suffix(base, '_').unwrap_or((base, 1))
    } else {
        (base, 1)
    };
    if name != base && rollover < 2 {
        return None;
    }
    Some(AudioName {
        stem: stem(name)?,
        codec,
        rollover,
    })
}

fn member(name: &str) -> Option<Member<'_>> {
    valid_leaf(name).then_some(())?;
    if let Some(value) = strip_suffix(name, ".part") {
        if let Some(audio) = audio_name(value) {
            return Some(Member::Active(audio.stem.id));
        }
        // The size-limited WAV writer inserts _partN before the last extension,
        // which is still .part when it writes the temporary file.
        let (base, seq) = part_suffix(value, '_')?;
        let audio = audio_name(base)?;
        return (audio.codec == Codec::Wav && seq >= 2).then_some(Member::Active(audio.stem.id));
    }
    for (suffix, partial) in [
        (".timeline.partial.jsonl", true),
        (".timeline.jsonl", false),
    ] {
        if let Some(value) = strip_suffix(name, suffix) {
            let (prefix, id) = value.split_once('-')?;
            prefix.eq_ignore_ascii_case("Recording").then_some(())?;
            number::<u128>(id)?;
            return Some(Member::Timeline { id, partial });
        }
    }
    if let Some(value) = strip_suffix(name, ".segments.jsonl") {
        let stem = stem(value)?;
        // Published live journals may end in a *numeric* sequence or copy number.
        let live = value.split_once('-').is_some_and(|(label, rest)| {
            label.eq_ignore_ascii_case("Transcript")
                && !rest.split_once('-').is_some_and(|(ordinal, id)| {
                    number::<u16>(ordinal).is_some() && number::<u128>(id).is_some()
                })
        });
        return (!live && stem.rotation == 0).then_some(Member::Manifest(stem));
    }
    audio_name(name).map(Member::Audio)
}

/// The writer's recording ID, not the shared capture session ID.
pub fn recording_id(name: &str) -> Option<String> {
    member(name).map(|part| part.id().to_owned())
}

/// Finished audio with a name and format produced by the recording writer.
pub fn is_audio(name: &str) -> bool {
    matches!(member(name), Some(Member::Audio(_)))
}

fn pinned(stamp: &FileStamp) -> Result<File, LoadError> {
    stamp.open().map_err(LoadError::transient)
}

// Only unsealed output needs a settling period. Finalized files can be brought
// in immediately. A deny-write open still detects long-running, idle writers.
fn recent(stamp: &FileStamp) -> bool {
    crate::archive::now_ms().saturating_sub(stamp.unix_ms()) < 30_000
}

fn unfinished(stamp: &FileStamp, detail: &str) -> LoadError {
    if recent(stamp) {
        LoadError::transient(format!("{} is still being saved", stamp.path.display()))
    } else {
        LoadError::invalid(detail)
    }
}

fn json_lines<T: DeserializeOwned>(
    stamp: &FileStamp,
    partial: bool,
    mut visit: impl FnMut(T) -> Result<(), LoadError>,
) -> Result<(), LoadError> {
    let mut reader = BufReader::new(pinned(stamp)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        const LIMIT: u64 = 4 * 1024 * 1024;
        let n = (&mut reader)
            .take(LIMIT + 1)
            .read_until(b'\n', &mut line)
            .map_err(|error| {
                LoadError::transient(format!("Recording details could not be read: {error}"))
            })?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > LIMIT {
            return Err(LoadError::invalid("A recording details entry is too large"));
        }
        if line.last() != Some(&b'\n') {
            return if partial {
                Ok(())
            } else {
                Err(unfinished(
                    stamp,
                    "Recording details end in an unfinished entry",
                ))
            };
        }
        let row = serde_json::from_slice(&line)
            .map_err(|error| LoadError::invalid(format!("Invalid recording details: {error}")))?;
        visit(row)?;
    }
}

fn leaf(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

fn disk(prefix: Prefix<'_>) -> Option<u8> {
    match prefix {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter),
        _ => None,
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    let mut a = left.components();
    let mut b = right.components();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(Component::Prefix(a)), Some(Component::Prefix(b)))
                if a == b
                    || disk(a.kind())
                        .zip(disk(b.kind()))
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(&b)) => {}
            (Some(Component::Normal(a)), Some(Component::Normal(b)))
                if a.eq_ignore_ascii_case(b) => {}
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}

fn linked(folder: &Path, value: &str) -> Result<PathBuf, LoadError> {
    let path = Path::new(value);
    let absolute = path.is_absolute();
    let safe = leaf(path).is_some_and(valid_leaf)
        && path.components().all(|component| match component {
            Component::Prefix(prefix) => {
                absolute
                    && matches!(
                        prefix.kind(),
                        Prefix::Disk(_)
                            | Prefix::VerbatimDisk(_)
                            | Prefix::UNC(_, _)
                            | Prefix::VerbatimUNC(_, _)
                    )
            }
            Component::RootDir => absolute,
            Component::CurDir => true,
            Component::Normal(name) => name.to_str().is_some_and(valid_leaf),
            Component::ParentDir => false,
        });
    if !safe {
        return Err(LoadError::transient(
            "A recording file location could not be opened safely",
        ));
    }
    Ok(if absolute {
        path.to_path_buf()
    } else {
        folder.join(path)
    })
}

struct State<'a> {
    supplied: &'a [FileStamp],
    folders: Vec<PathBuf>,
    skipped: Vec<String>,
    retry: bool,
}

impl State<'_> {
    fn note(&mut self, path: &Path, error: LoadError) {
        self.skipped.push(format!("{}: {error}", path.display()));
        self.retry |= error.retry;
    }

    fn reference(&mut self, path: &Path) {
        if let Some(folder) = path.parent()
            && !self
                .folders
                .iter()
                .any(|existing| same_path(existing, folder))
        {
            self.folders.push(folder.to_owned());
        }
    }

    fn pending_folders(&self) -> bool {
        self.folders.iter().skip(1).any(|folder| {
            !self.supplied.iter().any(|stamp| {
                stamp
                    .path
                    .parent()
                    .is_some_and(|seen| same_path(seen, folder))
            })
        })
    }
}

fn expect_one<'a>(
    files: &[&'a FileStamp],
    folder: &Path,
) -> Result<Option<&'a FileStamp>, LoadError> {
    if files.len() <= 1 {
        return Ok(files.first().copied());
    }
    let mut local = files.iter().copied().filter(|stamp| {
        stamp
            .path
            .parent()
            .is_some_and(|parent| same_path(parent, folder))
    });
    let first = local.next();
    if first.is_some() && local.next().is_none() {
        Ok(first)
    } else {
        Err(LoadError::invalid(
            "More than one copy of the recording details was found",
        ))
    }
}

/// Recover the wall-clock anchor embedded by `record::live::next_id`.
pub fn writer_started_at(id: &str) -> Option<i64> {
    let value = number::<u128>(id)?;
    // Short, unpacked IDs identify older files, but do not anchor the writer clock.
    if value <= u128::from(u64::MAX) {
        return None;
    }
    let nanos = u64::try_from(value >> 32).ok()?;
    Some((nanos / 1_000_000) as i64)
}

fn local_date(ms: i64) -> Option<String> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(file: *const FILETIME, utc: *mut SYSTEMTIME) -> i32;
        fn SystemTimeToTzSpecificLocalTimeEx(
            timezone: *const std::ffi::c_void,
            utc: *const SYSTEMTIME,
            local: *mut SYSTEMTIME,
        ) -> i32;
    }
    let ticks = ms.checked_add(11_644_473_600_000)?.checked_mul(10_000)?;
    let ticks = u64::try_from(ticks).ok()?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: Both Windows structures are plain data. The APIs initialize the output
    // on success. A null timezone selects the machine's local, date-specific rules.
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local = utc;
    if unsafe { FileTimeToSystemTime(&file, &mut utc) } == 0
        || unsafe { SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) } == 0
    {
        return None;
    }
    let SYSTEMTIME {
        wYear,
        wMonth,
        wDay,
        wHour,
        wMinute,
        ..
    } = local;
    Some(format!(
        "{wYear:04}-{wMonth:02}-{wDay:02} {wHour:02}:{wMinute:02}"
    ))
}

pub(super) fn title(labels: &[String], started_at: i64) -> String {
    let mut labels = labels
        .iter()
        .map(|label| label.trim())
        .filter(|label| !label.is_empty());
    let mut name = labels.next().unwrap_or("Recording").to_owned();
    if let Some(second) = labels.next() {
        name.push_str(" + ");
        name.push_str(second);
        if labels.next().is_some() {
            name.push_str(" + more");
        }
    }
    if let Some(date) = local_date(started_at) {
        name.push_str(" — ");
        name.push_str(&date);
    }
    name
}

fn times(id: &str, first: u64, end: u64, saved_at: i64, has_capture_clock: bool) -> (i64, i64) {
    let ms = ((end - first) / (RATE / 1000)) as i64;
    let Some(start) = writer_started_at(id) else {
        return (saved_at.saturating_sub(ms), saved_at);
    };
    let estimated_end = start.saturating_add(ms);
    (
        start,
        if has_capture_clock {
            estimated_end
        } else {
            estimated_end.max(saved_at)
        },
    )
}

pub fn load(
    folder: &Path,
    id: &str,
    files: &[FileStamp],
    probe: &mut impl FnMut(&File, &Path) -> Result<u64, String>,
) -> Result<Loaded, LoadError> {
    let folder = std::path::absolute(folder).map_err(|error| {
        LoadError::transient(format!("The recording folder could not be opened: {error}"))
    })?;
    let mut state = State {
        supplied: files,
        folders: vec![folder.clone()],
        skipped: Vec::new(),
        retry: false,
    };
    let mut groups: BTreeMap<_, Vec<media::Input<'_>>> = BTreeMap::new();
    let mut manifests: BTreeMap<_, Vec<&FileStamp>> = BTreeMap::new();
    let mut published = Vec::new();
    let mut partial = Vec::new();
    let mut seen = BTreeSet::new();
    for stamp in files {
        let Some(item) = leaf(&stamp.path)
            .and_then(member)
            .filter(|item| item.id() == id)
        else {
            continue;
        };
        if !seen.insert(&stamp.path) {
            continue;
        }
        state.reference(&stamp.path);
        match item {
            Member::Audio(name) => {
                groups
                    .entry((name.stem.base.to_ascii_lowercase(), name.codec))
                    .or_default()
                    .push(media::Input { stamp, name });
            }
            Member::Manifest(stem) => manifests
                .entry(stem.base.to_ascii_lowercase())
                .or_default()
                .push(stamp),
            Member::Timeline { partial: false, .. } => published.push(stamp),
            Member::Timeline { partial: true, .. } => {
                if recent(stamp) {
                    return Err(unfinished(stamp, "The recording timeline was not finished"));
                }
                partial.push(stamp);
            }
            Member::Active(_) => {
                // A crash leaves its last temp file behind. Never decode that
                // file, but do not lose already published earlier rotations.
                let _held = pinned(stamp)?;
                let error = unfinished(stamp, "This unfinished audio part was not included");
                if error.retry {
                    return Err(error);
                }
                state.note(&stamp.path, error);
            }
        }
    }

    let unpublished = published.is_empty() && !partial.is_empty();
    let selection = if unpublished { &partial } else { &published };
    let mut timeline = match expect_one(selection, &folder) {
        Ok(Some(stamp)) => match timeline::read(stamp, id, unpublished) {
            Ok(map) => Some(map),
            Err(error) if error.retry => return Err(error),
            Err(error) => {
                state.note(&stamp.path, error);
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            state.note(&folder, error);
            None
        }
    };
    let folder = timeline
        .as_ref()
        .map(|map| map.folder.clone())
        .or_else(|| {
            files
                .iter()
                .find(|stamp| {
                    leaf(&stamp.path)
                        .and_then(member)
                        .is_some_and(|m| matches!(m, Member::Audio(_)) && m.id() == id)
                })
                .and_then(|stamp| stamp.path.parent().map(Path::to_path_buf))
        })
        .unwrap_or(folder);
    if let Some(index) = state
        .folders
        .iter()
        .position(|value| same_path(value, &folder))
    {
        state.folders.swap(0, index);
    }
    if unpublished {
        state.note(
            &partial[0].path,
            LoadError::invalid("This recording did not finish saving"),
        );
    }
    if let Some(map) = &timeline {
        if !unpublished && !map.final_end {
            state.note(
                &folder,
                LoadError::invalid("This recording is missing its ending details"),
            );
        }
        for output in &map.outputs {
            state.reference(&output.path);
            let name = output.name();
            groups
                .entry((name.stem.base.to_ascii_lowercase(), name.codec))
                .or_default();
        }
        for path in map.part_paths() {
            state.reference(path);
        }
    }

    let mut tracks = Vec::new();
    let mut saved_end = 0;
    let mut written_at: Option<i64> = None;
    let mut listed = true;
    for ((stem, codec), inputs) in groups {
        let output = timeline.as_ref().and_then(|map| {
            map.outputs.iter().find(|output| {
                let name = output.name();
                name.codec == codec && name.stem.base.eq_ignore_ascii_case(&stem)
            })
        });
        if timeline.is_some() && output.is_none() {
            for input in inputs {
                state.note(
                    &input.stamp.path,
                    LoadError::invalid("This audio file is not listed in the recording timeline"),
                );
            }
            continue;
        }
        let anchor = output.and_then(|out| out.path.parent()).unwrap_or(&folder);
        let manifest = match expect_one(
            manifests.remove(&stem).as_deref().unwrap_or_default(),
            anchor,
        ) {
            Ok(stamp) => stamp,
            Err(error) => {
                state.note(anchor, error);
                None
            }
        };
        listed &= manifest.is_some();
        let built = media::build(
            anchor,
            codec,
            &inputs,
            manifest,
            timeline.as_ref(),
            output,
            &mut state,
            probe,
        );
        if let Some(track) = built {
            for part in &track.parts {
                written_at = Some(
                    written_at.map_or(part.file.unix_ms(), |last| last.max(part.file.unix_ms())),
                );
                saved_end = saved_end.max(part.saved_start + part.frames);
            }
            tracks.push(track);
        }
    }
    // A sidecar can be here before any outputs, including a segment manifest
    // whose files were written to another folder in the user's recording set.
    for entries in manifests.into_values() {
        match expect_one(&entries, &folder) {
            Ok(Some(stamp)) => match media::segments(stamp, id, &mut state) {
                Ok(rows) => {
                    for row in rows.into_values() {
                        state.note(
                            &row.path,
                            LoadError::invalid("This audio part could not be found"),
                        );
                    }
                }
                Err(error) => state.note(&stamp.path, error),
            },
            Ok(None) => {}
            Err(error) => state.note(&folder, error),
        }
    }

    if state.retry {
        // A locked input or changing metadata can belong to a live writer. Do
        // not publish a partial recording from the other, already closed files.
        return Err(LoadError::transient(state.skipped.join("; ")));
    }
    let pending = tracks.is_empty() && state.pending_folders();
    state.retry |= pending;
    if tracks.is_empty() && !pending {
        let mut message = "No usable audio files were found for this recording".to_owned();
        if !state.skipped.is_empty() {
            message.push_str(": ");
            message.push_str(&state.skipped.join("; "));
        }
        return Err(LoadError {
            message,
            retry: state.retry,
        });
    }

    tracks.sort_by(|left, right| {
        left.ordinal
            .is_none()
            .cmp(&right.ordinal.is_none())
            .then(left.ordinal.cmp(&right.ordinal))
            .then(left.label.cmp(&right.label))
    });
    if tracks
        .windows(2)
        .any(|pair| pair[0].ordinal == pair[1].ordinal)
    {
        return Err(LoadError::invalid(
            "More than one audio output claims the same source in this recording",
        ));
    }
    let (first, end, capture_end) = timeline.as_ref().map_or((0, saved_end, false), |map| {
        let end = if map.final_end {
            map.end
        } else {
            map.end.saturating_add(saved_end.saturating_sub(map.saved))
        };
        (map.first, end, map.final_end)
    });
    let saved_at = written_at
        .or_else(|| selection.first().map(|stamp| stamp.unix_ms()))
        .or_else(|| writer_started_at(id))
        .unwrap_or_default();
    let (started_at, ended_at) = times(id, first, end, saved_at, capture_end);
    let labels = timeline.as_ref().map(|map| map.sources.as_slice());
    let fallback;
    let labels = if let Some(labels) = labels {
        labels
    } else {
        fallback = tracks
            .iter()
            .filter(|track| track.label != "Combined")
            .map(|track| track.label.clone())
            .collect::<Vec<_>>();
        &fallback
    };
    let title = title(labels, started_at);
    let complete = !tracks.is_empty()
        && state.skipped.is_empty()
        && !state.retry
        && timeline.as_ref().map_or(listed, |map| map.complete);
    let (session, overlaps, spans) = timeline.take().map_or_else(
        || (String::new(), Vec::new(), Vec::new()),
        |map| (map.session, map.overlaps, map.spans),
    );
    Ok(Loaded {
        recording: Recording {
            folder,
            recording: id.to_owned(),
            session,
            first,
            end,
            started_at,
            ended_at,
            title,
            complete,
            tracks,
            overlaps,
            spans,
            folders: state.folders,
        },
        skipped: state.skipped,
        retry: state.retry,
    })
}

fn track_label(name: Stem<'_>) -> (Option<u16>, &str) {
    if let Some((label, ordinal)) = name.label.rsplit_once('-')
        && !label.is_empty()
        && let Some(ordinal) = number::<u16>(ordinal).and_then(|ordinal| ordinal.checked_sub(1))
    {
        return (Some(ordinal), label);
    }
    (None, name.label)
}

fn gap_union(mut gaps: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    gaps.sort_unstable();
    let mut len = 0;
    for i in 0..gaps.len() {
        let (first, end) = gaps[i];
        if len > 0 && first <= gaps[len - 1].1 {
            gaps[len - 1].1 = gaps[len - 1].1.max(end);
        } else {
            gaps[len] = (first, end);
            len += 1;
        }
    }
    gaps.truncate(len);
    gaps
}

fn with_source(
    map: &timeline::Timeline,
    ordinal: Option<u16>,
    parts: Vec<super::Part>,
    uncertain: bool,
) -> Track {
    let used = |index| ordinal.is_none_or(|i| usize::from(i) == index);
    let gaps = gap_union(
        map.gaps
            .iter()
            .enumerate()
            .filter(|(i, _)| used(*i))
            .flat_map(|(_, spans)| spans.iter().copied())
            .collect(),
    );
    Track {
        ordinal,
        label: ordinal.map_or_else(
            || "Combined".into(),
            |i| map.sources[usize::from(i)].clone(),
        ),
        gap_frames: gaps.iter().map(|&(first, end)| end - first).sum(),
        gaps,
        parts,
        uncertain: uncertain
            || map
                .timing
                .iter()
                .enumerate()
                .any(|(i, &value)| used(i) && value),
    }
}
