use super::timeline::{Detail, Identity, Output, Timeline};
use super::{
    AudioName, Codec, FileStamp, LoadError, Member, RATE, State, Track, audio_name, json_lines,
    leaf, linked, member, pinned, same_path, track_label, with_source,
};
use crate::catchup::Part;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

pub(super) struct Input<'a> {
    pub stamp: &'a FileStamp,
    pub name: AudioName<'a>,
}

#[derive(Deserialize)]
struct SegmentRow {
    path: String,
    start_frame: u64,
    frames: u64,
}

pub(super) struct Segment {
    pub path: PathBuf,
    start: u64,
    frames: u64,
}

type Segments = BTreeMap<u32, Segment>;

pub(super) fn segments(
    stamp: &FileStamp,
    id: &str,
    state: &mut State<'_>,
) -> Result<Segments, LoadError> {
    let Some(Member::Manifest(base)) = leaf(&stamp.path).and_then(member) else {
        return Err(LoadError::invalid("Invalid recording segment filename"));
    };
    let folder = stamp
        .path
        .parent()
        .ok_or_else(|| LoadError::invalid("Missing recording folder"))?;
    let mut result = BTreeMap::new();
    let mut previous = None;
    json_lines(stamp, false, |row: SegmentRow| {
        let mut path = linked(folder, &row.path)?;
        let reference = Path::new(&row.path);
        // FileOutput logs config.folder.join(leaf). If that setting was
        // relative, it can already name the folder containing this manifest.
        if reference.is_relative()
            && reference
                .parent()
                .is_some_and(|p| !p.as_os_str().is_empty() && folder.ends_with(p))
            && !state.supplied.iter().any(|f| same_path(&f.path, &path))
        {
            path = folder.join(reference.file_name().unwrap());
        }
        let name = leaf(&path)
            .and_then(audio_name)
            .ok_or_else(|| LoadError::invalid("Invalid audio filename in the segment list"))?;
        let number = name.stem.rotation;
        if row.frames == 0
            || name.stem.id != id
            || !name.stem.base.eq_ignore_ascii_case(base.base)
            || name.rollover != 1
            || ((number == 0) != (row.start_frame == 0))
            || previous.is_some_and(|(seq, end, codec)| {
                number <= seq
                    || codec != name.codec
                    || row.start_frame < end
                    || (number == seq + 1 && row.start_frame != end)
            })
        {
            return Err(LoadError::invalid(
                "The recording segment list has conflicting parts or frame positions",
            ));
        }
        let end = row
            .start_frame
            .checked_add(row.frames)
            .ok_or_else(|| LoadError::invalid("The recording segment length is invalid"))?;
        previous = Some((number, end, name.codec));
        state.reference(&path);
        result.insert(
            number,
            Segment {
                path,
                start: row.start_frame,
                frames: row.frames,
            },
        );
        Ok(())
    })?;
    if result.is_empty() {
        return Err(super::unfinished(
            stamp,
            "The recording segment list is empty",
        ));
    }
    Ok(result)
}

pub(super) fn identity(file: &File) -> Result<Identity, LoadError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: This live File owns the handle; Windows initializes info on success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(LoadError::transient(format!(
            "The recording file could not be checked: {}",
            std::io::Error::last_os_error()
        )));
    }
    let info = unsafe { info.assume_init() };
    let pair = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
    Ok(Identity {
        bytes: pair(info.nFileSizeHigh, info.nFileSizeLow),
        modified: pair(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
        volume: info.dwVolumeSerialNumber,
        index: pair(info.nFileIndexHigh, info.nFileIndexLow),
    })
}

#[derive(Clone, Copy)]
struct Wave {
    rate: u32,
    samples: u64,
}

/// The native PCM writer's fixed header lets us recover exact per-channel samples
/// without mistaking the 16 kHz probe's last partial sample for a missing frame.
fn wave(file: &mut File, bytes: u64) -> Result<Option<Wave>, LoadError> {
    if bytes < 44 {
        return Ok(None);
    }
    let mut h = [0u8; 44];
    file.read_exact(&mut h)
        .map_err(|error| LoadError::transient(format!("Audio could not be read: {error}")))?;
    if &h[..4] != b"RIFF"
        || &h[8..16] != b"WAVEfmt "
        || &h[36..40] != b"data"
        || h[16..22] != [16, 0, 0, 0, 1, 0]
    {
        return Ok(None); // The decoder may still support this older WAV layout.
    }
    let rate = u32::from_le_bytes(h[24..28].try_into().unwrap());
    let channels = u16::from_le_bytes(h[22..24].try_into().unwrap());
    let align = u16::from_le_bytes(h[32..34].try_into().unwrap());
    let data = u64::from(u32::from_le_bytes(h[40..44].try_into().unwrap()));
    if rate == 0 || align == 0 || data == 0 || data % u64::from(align) != 0 || 44 + data > bytes {
        return Err(LoadError::invalid(
            "The saved WAV length or sample rate is invalid",
        ));
    }
    if h[34..36] != [16, 0] || !matches!(channels, 1 | 2) || align != channels * 2 {
        return Ok(None);
    }
    Ok(Some(Wave {
        rate,
        samples: data / u64::from(align),
    }))
}

fn scale(n: u64, factor: u64, rate: u64) -> Option<u64> {
    u64::try_from(u128::from(n) * u128::from(factor) / u128::from(rate)).ok()
}

struct Measured<'a> {
    input: &'a FileStamp,
    decoded: u64,
    wave: Option<Wave>,
    hash: String,
}

fn measure<'a>(
    stamp: &'a FileStamp,
    codec: Codec,
    detail: Option<&Detail>,
    rate: Option<u32>,
    probe: &mut impl FnMut(&File, &Path) -> Result<u64, String>,
) -> Result<Measured<'a>, LoadError> {
    let mut file = pinned(stamp)?;
    if let Some(expected) = detail.and_then(|d| d.identity.as_ref())
        && identity(&file)? != *expected
    {
        return Err(LoadError::invalid(
            "The audio file has changed since it was recorded",
        ));
    }
    if stamp.bytes == 0 {
        return Err(LoadError::invalid("The audio file is empty"));
    }
    let decoded = probe(&file, &stamp.path)
        .map_err(|error| LoadError::invalid(format!("The audio could not be decoded: {error}")))?;
    if decoded == 0 {
        return Err(LoadError::invalid(
            "The recording contains no audio samples",
        ));
    }
    let rewind = |f: &mut File| {
        f.rewind()
            .map_err(|error| LoadError::transient(format!("Audio could not be read: {error}")))
    };
    rewind(&mut file)?;
    let wave = if codec == Codec::Wav {
        let wave = wave(&mut file, stamp.bytes)?;
        if let Some(w) = wave
            && (rate.is_some_and(|rate| rate != w.rate)
                || detail
                    .and_then(|d| d.pcm.as_ref())
                    .is_some_and(|p| w.samples != p.samples))
        {
            return Err(LoadError::invalid(
                "The saved WAV differs from the recording timeline",
            ));
        }
        rewind(&mut file)?;
        wave.or_else(|| {
            detail?.pcm.as_ref().map(|p| Wave {
                rate: rate.unwrap(),
                samples: p.samples,
            })
        })
    } else {
        None
    };
    let hash = crate::archive::sha256_reader(file)
        .map_err(|error| LoadError::transient(format!("Audio could not be read: {error}")))?;
    Ok(Measured {
        input: stamp,
        decoded,
        wave,
        hash,
    })
}

type Rolls<'a> = BTreeMap<u32, Measured<'a>>;

fn dense(rolls: &Rolls<'_>) -> bool {
    rolls
        .last_key_value()
        .is_some_and(|(&last, _)| u64::from(last) == rolls.len() as u64)
}

fn agrees(codec: Codec, rolls: &Rolls<'_>, frames: u64) -> bool {
    if rolls.values().all(|r| r.wave.is_some()) {
        let rate = rolls.first_key_value().unwrap().1.wave.unwrap().rate;
        let samples = rolls.values().try_fold(0u64, |sum, part| {
            let w = part.wave?;
            (w.rate == rate).then_some(())?;
            sum.checked_add(w.samples)
        });
        return samples.is_some() && samples == scale(frames, u64::from(rate), RATE);
    }
    let Some(observed) = rolls
        .values()
        .try_fold(0u64, |sum, r| sum.checked_add(r.decoded))
    else {
        return false;
    };
    if codec == Codec::Mp3 {
        // The writer explicitly appends nine MPEG frames before finalization.
        // The decoder may expose that padding and the codec's boundary frame.
        observed >= frames.saturating_sub(2) && observed <= frames.saturating_add(11 * 1152)
    } else {
        observed.abs_diff(frames) <= 2 // rounding to one 16 kHz mono sample
    }
}

/// FileOutput feeds stereo samples to every codec but divides by the configured
/// channel count in the segment log. A mono file therefore has doubled counts.
/// Accept either generation only when the persisted audio or final clock agrees.
fn divisor(
    rows: &Segments,
    media: &BTreeMap<u32, Rolls<'_>>,
    map: Option<&Timeline>,
    codec: Codec,
) -> Option<u64> {
    let last = rows.last_key_value()?.1;
    let total = last.start + last.frames;
    let mut possibilities = [true, true];
    for (index, possible) in possibilities.iter_mut().enumerate() {
        let unit = index as u64 + 1;
        for (&n, row) in rows {
            if row.start % unit != 0
                || row.frames % unit != 0
                || media
                    .get(&n)
                    .is_some_and(|rolls| dense(rolls) && !agrees(codec, rolls, row.frames / unit))
            {
                *possible = false;
                break;
            }
        }
    }
    let clock = map.filter(|m| m.final_end).map(|m| m.saved);
    if let Some(unit) =
        (1..=2).find(|&unit| possibilities[(unit - 1) as usize] && clock == Some(total / unit))
    {
        return Some(unit);
    }
    match possibilities {
        [true, false] => Some(1),
        [false, true] => Some(2),
        _ => None,
    }
}

fn choose<'a, 'f>(
    inputs: &[&'a Input<'f>],
    anchor: &Path,
    expected: &[&Path],
) -> Option<&'a Input<'f>> {
    for path in expected {
        if let Some(input) = inputs
            .iter()
            .find(|input| same_path(&input.stamp.path, path))
        {
            return Some(input);
        }
    }
    let mut local = inputs.iter().copied().filter(|input| {
        input
            .stamp
            .path
            .parent()
            .is_some_and(|p| same_path(p, anchor))
    });
    let first = local.next();
    if first.is_some() && local.next().is_none() {
        return first;
    }
    if expected.is_empty() && inputs.len() == 1 {
        return Some(inputs[0]);
    }
    None
}

fn part_bounds(
    part: &Measured<'_>,
    detail: Option<&Detail>,
    sample_cursor: Option<u64>,
    frame_cursor: Option<u64>,
) -> Option<(u64, u64, Option<u64>)> {
    if let Some(w) = part.wave {
        let first = detail
            .and_then(|d| d.pcm.as_ref())
            .map(|p| p.first_sample)
            .or(sample_cursor)?;
        let end = first.checked_add(w.samples)?;
        let a = scale(first, RATE, u64::from(w.rate))?;
        let b = scale(end, RATE, u64::from(w.rate))?;
        Some((a, b, Some(end)))
    } else {
        let first = frame_cursor?;
        Some((first, first.checked_add(part.decoded)?, None))
    }
}

pub(super) fn build(
    anchor: &Path,
    codec: Codec,
    inputs: &[Input<'_>],
    manifest: Option<&FileStamp>,
    map: Option<&Timeline>,
    out: Option<&Output>,
    state: &mut State<'_>,
    probe: &mut impl FnMut(&File, &Path) -> Result<u64, String>,
) -> Option<Track> {
    let stem = out
        .map(Output::name)
        .or_else(|| inputs.first().map(|input| input.name))?
        .stem;
    let mut uncertain = map.is_none_or(|m| !m.complete);
    let rows = manifest.and_then(|stamp| match segments(stamp, stem.id, state) {
        Ok(rows)
            if rows.values().all(|row| {
                leaf(&row.path)
                    .and_then(audio_name)
                    .is_some_and(|name| name.codec == codec)
            }) =>
        {
            Some(rows)
        }
        Ok(_) => {
            state.note(
                &stamp.path,
                LoadError::invalid("The segment list names a different file format"),
            );
            uncertain = true;
            None
        }
        Err(error) => {
            state.note(&stamp.path, error);
            uncertain = true;
            None
        }
    });
    let mut by_position: BTreeMap<(u32, u32), Vec<&Input<'_>>> = BTreeMap::new();
    for input in inputs {
        by_position
            .entry(input.name.position())
            .or_default()
            .push(input);
    }
    let mut expected: BTreeMap<(u32, u32), Vec<&Path>> = BTreeMap::new();
    if let Some(rows) = &rows {
        for (&seq, row) in rows {
            expected.entry((seq, 1)).or_default().push(&row.path);
        }
    }
    if let (Some(map), Some(out)) = (map, out) {
        expected
            .entry(out.name().position())
            .or_default()
            .push(&out.path);
        for detail in map.details.values() {
            let name = audio_name(leaf(&detail.path).unwrap()).unwrap();
            if name.stem.base.eq_ignore_ascii_case(stem.base) && name.codec == codec {
                expected
                    .entry(name.position())
                    .or_default()
                    .push(&detail.path);
            }
        }
    }
    let mut extra_rolls = BTreeMap::new();
    for &(rotation, roll) in by_position.keys().chain(expected.keys()) {
        if roll > 1 {
            extra_rolls
                .entry(rotation)
                .and_modify(|high: &mut u32| *high = (*high).max(roll - 1))
                .or_insert(roll - 1);
        }
    }
    for (position, paths) in &expected {
        if !by_position.contains_key(position) {
            state.note(
                paths[0],
                LoadError::invalid("This audio part could not be found"),
            );
        }
    }
    let mut measured: BTreeMap<u32, Rolls<'_>> = BTreeMap::new();
    for ((rotation, rollover), options) in by_position {
        let paths = expected
            .get(&(rotation, rollover))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let Some(input) = choose(&options, anchor, paths) else {
            state.note(
                &options[0].stamp.path,
                LoadError::invalid("The location of this recording part is ambiguous"),
            );
            continue;
        };
        let detail = map.and_then(|map| {
            map.details
                .get(&leaf(&input.stamp.path)?.to_ascii_lowercase())
        });
        match measure(
            input.stamp,
            codec,
            detail,
            map.map(|m| m.output_rate),
            probe,
        ) {
            Ok(part) => {
                measured.entry(rotation).or_default().insert(rollover, part);
            }
            Err(error) => state.note(&input.stamp.path, error),
        }
    }
    if measured.is_empty() {
        return None;
    }
    let unit = rows
        .as_ref()
        .and_then(|rows| divisor(rows, &measured, map, codec));
    if rows.is_some() && unit.is_none() {
        state.note(
            &manifest.unwrap().path,
            LoadError::invalid("The segment lengths could not be matched to the saved audio"),
        );
        uncertain = true;
    } else if let (Some(rows), Some(stamp)) = (&rows, manifest)
        && (measured.keys().any(|n| !rows.contains_key(n))
            || rows
                .keys()
                .copied()
                .enumerate()
                .any(|(i, n)| i as u64 != u64::from(n)))
    {
        state.note(
            &stamp.path,
            LoadError::invalid("The recording segment list is missing one or more parts"),
        );
        uncertain = true;
    }
    let one_segment = measured.len() == 1
        && measured.contains_key(&0)
        && rows.as_ref().is_none_or(|rows| rows.len() == 1);
    let mut parts = Vec::new();
    let mut next_rotation = Some((0, 0u64));
    let mut extra_rolls = extra_rolls.into_iter().peekable();
    let mut extra_before = 0u64;
    for (rotation, rolls) in measured {
        while extra_rolls.peek().is_some_and(|&(n, _)| n < rotation) {
            extra_before += u64::from(extra_rolls.next().unwrap().1);
        }
        let declared = rows
            .as_ref()
            .and_then(|rows| rows.get(&rotation))
            .zip(unit)
            .map(|(row, unit)| (row.start / unit, row.frames / unit));
        let origin = declared.map(|(start, _)| start).or_else(|| {
            next_rotation
                .filter(|&(n, _)| n == rotation)
                .map(|(_, first)| first)
        });
        let Some(origin) = origin else {
            state.note(
                &rolls.first_key_value().unwrap().1.input.path,
                LoadError::invalid(
                    "An earlier audio part is missing, so this part's position is unknown",
                ),
            );
            continue;
        };
        let declared_length = declared.map(|(_, len)| len).or_else(|| {
            let map = map.filter(|m| m.final_end && one_segment && dense(&rolls))?;
            agrees(codec, &rolls, map.saved).then_some(map.saved)
        });
        let known_length =
            declared_length.is_some_and(|frames| dense(&rolls) && agrees(codec, &rolls, frames));
        let last_roll = *rolls.last_key_value().unwrap().0;
        let mut prev = 0;
        let mut sample_cursor = Some(0);
        let mut frame_cursor = Some(0);
        for (n, part) in rolls {
            if n != prev + 1 {
                sample_cursor = None;
                frame_cursor = None
            }
            prev = n;
            let path = &part.input.path;
            let detail = map.and_then(|map| map.details.get(&leaf(path)?.to_ascii_lowercase()));
            let Some((start, mut end, samples)) =
                part_bounds(&part, detail, sample_cursor, frame_cursor)
            else {
                state.note(
                    path,
                    LoadError::invalid(
                        "An earlier WAV part is missing, so this part's position is unknown",
                    ),
                );
                continue;
            };
            if n == last_roll && known_length {
                end = declared_length.unwrap()
            }
            if start >= end
                || origin.checked_add(end).is_none()
                || declared_length.is_some_and(|len| end > len)
            {
                state.note(
                    path,
                    LoadError::invalid("This audio part is outside the saved recording"),
                );
                frame_cursor = None;
                sample_cursor = None;
                continue;
            }
            // Keep the original slot when an earlier file is missing or locked.
            let seq = u64::from(rotation) + extra_before + u64::from(n - 1);
            let Ok(seq) = u32::try_from(seq) else {
                state.note(path, LoadError::invalid("Too many recording parts"));
                break;
            };
            parts.push(Part {
                file: part.input.clone(),
                seq,
                saved_start: origin + start,
                frames: end - start,
                sha256: part.hash,
            });
            sample_cursor = samples;
            frame_cursor = Some(end);
        }
        next_rotation = rotation.checked_add(1).zip(
            declared_length
                .or(frame_cursor)
                .and_then(|len| origin.checked_add(len)),
        );
    }
    if parts.is_empty() {
        return None;
    }
    if let (Some(map), Some(output)) = (map, out) {
        if map.final_end
            && (parts[0].saved_start != 0
                || parts
                    .last()
                    .is_some_and(|last| last.saved_start + last.frames != map.saved)
                || parts
                    .windows(2)
                    .any(|p| p[0].saved_start + p[0].frames != p[1].saved_start))
        {
            uncertain = true;
            state.note(
                &output.path,
                LoadError::invalid(
                    "Only part of this recording could be matched to the saved audio",
                ),
            );
        }
        Some(with_source(map, output.source, parts, uncertain))
    } else {
        let (ordinal, label) = track_label(stem);
        Some(Track {
            ordinal,
            label: label.to_owned(),
            parts,
            uncertain: true,
            gap_frames: 0,
            gaps: Vec::new(),
        })
    }
}
