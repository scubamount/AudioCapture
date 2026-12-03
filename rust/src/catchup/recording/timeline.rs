use super::{
    AudioName, Codec, FileStamp, LoadError, RATE, audio_name, gap_union, json_lines, leaf, linked,
};
use crate::catchup::{Overlap, Span};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct HeaderOutput {
    file: String,
    // Missing is an error. Explicit null is a mix, including a single-source mix.
    source: Value,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Row {
    Recording {
        v: u32,
        recording: String,
        session: String,
        rate: u64,
        sources: Vec<String>,
        outputs: Vec<HeaderOutput>,
        format: String,
        output_rate: u32,
        start: u64,
        mapped_from: u64,
        saved_at_mapped_from: u64,
    },
    Span {
        start: u64,
        end: u64,
        saved: u64,
        kind: SpanKind,
    },
    Transcript {
        interval: String,
        start: u64,
        end: u64,
    },
    SourceGap {
        source: usize,
        start: u64,
        end: u64,
    },
    TimingUncertain {
        source: usize,
        observed_at: u64,
    },
    FileIdentity {
        file: String,
        bytes: u64,
        last_write: u64,
        volume: u32,
        file_index: u64,
    },
    PcmPart {
        file: String,
        first_sample: u64,
        samples: u64,
        rate: u32,
    },
    End {
        end: u64,
        saved_frames: u64,
        complete: bool,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SpanKind {
    Saved,
    Pause,
    Silence,
}

pub(super) struct Output {
    pub path: PathBuf,
    pub source: Option<u16>,
}

impl Output {
    pub fn name(&self) -> AudioName<'_> {
        audio_name(leaf(&self.path).unwrap()).unwrap() // validated at construction
    }
}

#[derive(PartialEq)]
pub(super) struct Identity {
    pub bytes: u64,
    pub modified: u64,
    pub volume: u32,
    pub index: u64,
}

pub(super) struct Pcm {
    pub first_sample: u64,
    pub samples: u64,
}

pub(super) struct Detail {
    pub path: PathBuf,
    pub identity: Option<Identity>,
    pub pcm: Option<Pcm>,
}

pub(super) struct Timeline {
    pub folder: PathBuf,
    pub session: String,
    pub sources: Vec<String>,
    pub first: u64,
    mapped: u64,
    pub end: u64,
    pub saved: u64,
    pub final_end: bool,
    pub complete: bool,
    pub output_rate: u32,
    pub outputs: Vec<Output>,
    pub spans: Vec<Span>,
    pub overlaps: Vec<Overlap>,
    pub gaps: Vec<Vec<(u64, u64)>>,
    pub timing: Vec<bool>,
    // file records are keyed by the actual leaf, not by source alone. A rotated
    // stream can have both segment-level and WAV-size-level part numbers.
    pub details: BTreeMap<String, Detail>,
}

impl Timeline {
    pub fn part_paths(&self) -> impl Iterator<Item = &Path> {
        self.details.values().map(|file| file.path.as_path())
    }

    fn detail(&mut self, filename: &str) -> Result<&mut Detail, LoadError> {
        let key = leaf(Path::new(filename)).ok_or_else(|| {
            LoadError::invalid("Invalid audio filename in the recording timeline")
        })?;
        let name = audio_name(key).ok_or_else(|| {
            LoadError::invalid("Invalid audio filename in the recording timeline")
        })?;
        let out = self
            .outputs
            .iter()
            .find(|out| {
                let base = out.name();
                base.codec == name.codec && base.stem.base.eq_ignore_ascii_case(name.stem.base)
            })
            .ok_or_else(|| {
                LoadError::invalid("A recording timeline entry does not match any output")
            })?;
        let folder = if filename == key {
            out.path.parent().unwrap()
        } else {
            &self.folder
        };
        let path = linked(folder, filename)?;
        let entry = self
            .details
            .entry(key.to_ascii_lowercase())
            .or_insert_with(|| Detail {
                path: path.clone(),
                identity: None,
                pcm: None,
            });
        if !super::same_path(&entry.path, &path) {
            return Err(LoadError::invalid(
                "The timeline lists the same part in two different folders",
            ));
        }
        Ok(entry)
    }
}

fn invalid() -> LoadError {
    LoadError::invalid("The recording timeline has inconsistent frame positions")
}

pub(super) fn read(stamp: &FileStamp, id: &str, partial: bool) -> Result<Timeline, LoadError> {
    let folder = stamp
        .path
        .parent()
        .ok_or_else(|| LoadError::invalid("The recording timeline has no folder"))?;
    let mut map: Option<Timeline> = None;
    let mut furthest_observation = 0;
    // PCM rows are independently ordered within each rotating segment.
    let mut pcm_next: BTreeMap<(String, u32), (u32, u64)> = BTreeMap::new();
    json_lines(stamp, partial, |row| {
        if let Row::Recording {
            v,
            recording,
            session,
            rate,
            sources,
            outputs,
            format,
            output_rate,
            start,
            mapped_from,
            saved_at_mapped_from,
        } = row
        {
            let Some(codec) = Codec::format(&format) else {
                return Err(LoadError::invalid(
                    "Unsupported recording format in the timeline",
                ));
            };
            if map.is_some()
                || v != 1
                || recording != id
                || session.trim().is_empty()
                || rate != RATE
                || output_rate == 0
                || (codec != Codec::Wav && u64::from(output_rate) != RATE)
                || sources.is_empty()
                || sources.iter().any(|source| source.trim().is_empty())
                || outputs.is_empty()
                || mapped_from < start
                || saved_at_mapped_from > mapped_from - start
            {
                return Err(LoadError::invalid(
                    "The recording timeline has an invalid header",
                ));
            }
            let mut keys = BTreeSet::new();
            let mut routes = BTreeSet::new();
            let mut list = Vec::with_capacity(outputs.len());
            for out in outputs {
                let path = linked(folder, &out.file)?;
                let name = leaf(&path).and_then(audio_name).ok_or_else(|| {
                    LoadError::invalid("The recording timeline lists an invalid audio filename")
                })?;
                let ordinal = match out.source {
                    Value::Null => None,
                    value => Some(
                        value
                            .as_u64()
                            .and_then(|i| u16::try_from(i).ok())
                            .filter(|&i| usize::from(i) < sources.len())
                            .ok_or_else(|| {
                                LoadError::invalid("The recording timeline lists an unknown source")
                            })?,
                    ),
                };
                // A map enabled mid-recording may name the rotation then open,
                // not the original base file; it still names the whole stem.
                if name.stem.id != id
                    || name.codec != codec
                    || name.rollover != 1
                    || !keys.insert(name.stem.base.to_ascii_lowercase())
                    || !routes.insert(ordinal)
                {
                    return Err(LoadError::invalid(
                        "The recording timeline lists conflicting outputs",
                    ));
                }
                list.push(Output {
                    path,
                    source: ordinal,
                });
            }
            let gaps = vec![Vec::new(); sources.len()];
            let timing = vec![false; sources.len()];
            map = Some(Timeline {
                folder: folder.to_owned(),
                session,
                sources,
                outputs: list,
                first: start,
                mapped: mapped_from,
                end: mapped_from,
                saved: saved_at_mapped_from,
                final_end: false,
                complete: false,
                output_rate,
                spans: Vec::new(),
                overlaps: Vec::new(),
                gaps,
                timing,
                details: BTreeMap::new(),
            });
            return Ok(());
        }
        let map = map
            .as_mut()
            .ok_or_else(|| LoadError::invalid("The recording timeline is missing its header"))?;
        if map.final_end {
            return Err(LoadError::invalid(
                "Unexpected entry after the recording ended",
            ));
        }
        match row {
            Row::Span {
                start,
                end,
                saved,
                kind,
            } => {
                if start != map.end || saved != map.saved || end <= start {
                    return Err(invalid());
                }
                if matches!(kind, SpanKind::Saved) {
                    if let Some(last) = map.spans.last_mut().filter(|last| last.end == start) {
                        last.end = end;
                    } else {
                        map.spans.push(Span {
                            first: start,
                            end,
                            saved,
                        });
                    }
                    map.saved = saved.checked_add(end - start).ok_or_else(invalid)?;
                }
                map.end = end;
            }
            Row::Transcript {
                interval,
                start,
                end,
            } => {
                if interval.trim().is_empty()
                    || start < map.mapped
                    || start >= end
                    || map.overlaps.last().is_some_and(|prev| prev.end > start)
                    || map.overlaps.iter().any(|prev| prev.interval == interval)
                {
                    return Err(LoadError::invalid(
                        "The recording timeline lists an invalid transcript overlap",
                    ));
                }
                furthest_observation = furthest_observation.max(end);
                map.overlaps.push(Overlap {
                    interval,
                    first: start,
                    end,
                });
            }
            Row::SourceGap { source, start, end } => {
                if start < map.mapped || start >= end {
                    return Err(invalid());
                }
                map.gaps
                    .get_mut(source)
                    .ok_or_else(invalid)?
                    .push((start, end));
                furthest_observation = furthest_observation.max(end);
            }
            Row::TimingUncertain {
                source,
                observed_at,
            } => {
                if observed_at < map.mapped {
                    return Err(invalid());
                }
                *map.timing.get_mut(source).ok_or_else(invalid)? = true;
                furthest_observation =
                    furthest_observation.max(observed_at.checked_add(1).ok_or_else(invalid)?);
            }
            Row::FileIdentity {
                file,
                bytes,
                last_write,
                volume,
                file_index,
            } => {
                let detail = map.detail(&file)?;
                if detail
                    .identity
                    .replace(Identity {
                        bytes,
                        modified: last_write,
                        volume,
                        index: file_index,
                    })
                    .is_some()
                {
                    return Err(LoadError::invalid(
                        "The recording timeline repeats a file identity",
                    ));
                }
            }
            Row::PcmPart {
                file,
                first_sample,
                samples,
                rate,
            } => {
                if rate != map.output_rate {
                    return Err(invalid());
                }
                let detail = map.detail(&file)?;
                let name = audio_name(leaf(&detail.path).unwrap()).unwrap();
                let (next_part, next_sample) = pcm_next
                    .entry((name.stem.base.to_ascii_lowercase(), name.stem.rotation))
                    .or_insert((1, 0));
                if name.codec != Codec::Wav
                    || *next_sample != first_sample
                    || *next_part != name.rollover
                    || detail.pcm.is_some()
                {
                    return Err(LoadError::invalid(
                        "The recording timeline has conflicting WAV part offsets",
                    ));
                }
                *next_sample = first_sample.checked_add(samples).ok_or_else(invalid)?;
                *next_part = next_part.checked_add(1).ok_or_else(invalid)?;
                detail.pcm = Some(Pcm {
                    first_sample,
                    samples,
                });
            }
            Row::End {
                end,
                saved_frames,
                complete,
            } => {
                if end < map.end
                    || furthest_observation > end
                    || saved_frames > end - map.first
                    || (complete && (end != map.end || saved_frames != map.saved))
                {
                    return Err(invalid());
                }
                // A disk failure can leave an admitted mapping longer than the audio
                // actually written. Never expose a saved span beyond persisted frames.
                if saved_frames < map.saved {
                    map.spans.retain_mut(|span| {
                        if span.saved >= saved_frames {
                            return false;
                        }
                        span.end =
                            span.first + (span.end - span.first).min(saved_frames - span.saved);
                        true
                    });
                }
                map.end = end;
                map.saved = saved_frames;
                map.final_end = true;
                map.complete = complete && !partial;
            }
            Row::Recording { .. } => unreachable!(),
        }
        Ok(())
    })?;
    let mut map = map.ok_or_else(|| super::unfinished(stamp, "The recording timeline is empty"))?;
    if !map.final_end {
        if !partial && super::recent(stamp) {
            return Err(LoadError::transient(format!(
                "{} is still being saved",
                stamp.path.display()
            )));
        }
        map.end = map.end.max(furthest_observation);
    }
    for gaps in &mut map.gaps {
        *gaps = gap_union(std::mem::take(gaps));
    }
    Ok(map)
}
