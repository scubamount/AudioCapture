use super::{
    ArchiveError, Coverage, Result, Segment, Source, Store, Transcript, Window, new_id, now_ms,
};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportStatus {
    Complete,
    Partial,
    TranscriptOnly,
}

impl ExportStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::TranscriptOnly => "transcript-only",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    pub path: PathBuf,
    pub files: usize,
    /// Total bytes copied from available audio segments.
    pub bytes: u64,
    pub status: ExportStatus,
    pub missing_audio_segments: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportArchiveOutcome {
    pub windows: Vec<ExportOutcome>,
    /// A later hard failure, after preserving the outcomes already completed.
    pub failure: Option<String>,
}

impl ExportArchiveOutcome {
    pub fn is_successful(&self) -> bool {
        self.failure.is_none()
            && self
                .windows
                .iter()
                .all(|window| window.status != ExportStatus::Partial)
    }
}

struct PreparedExport {
    window: Window,
    sources: Vec<Source>,
    coverage: Vec<Coverage>,
    segments: Vec<Segment>,
    transcript: Option<Transcript>,
    people: Vec<Value>,
    notes: Vec<Value>,
}

impl Store {
    /// Export one window without replacing any existing output.
    pub fn export_window(
        &self,
        window_id: &str,
        out_dir: impl AsRef<Path>,
    ) -> Result<ExportOutcome> {
        let prepared = self.prepare_export(window_id)?;
        let parent = out_dir.as_ref();
        fs::create_dir_all(parent)?;
        let directory = window_directory(parent, &prepared.window.id)?;
        ensure_absent(&directory)?;
        reserve_directory(&directory)?;
        write_prepared_export(prepared, directory)
    }

    /// Export every window after preflighting and exclusively reserving all destinations.
    pub fn export_archive(&self, out_dir: impl AsRef<Path>) -> Result<ExportArchiveOutcome> {
        let windows = self.list_windows(usize::MAX)?;
        let prepared = windows
            .iter()
            .map(|window| self.prepare_export(&window.id))
            .collect::<Result<Vec<_>>>()?;
        let parent = out_dir.as_ref();
        fs::create_dir_all(parent)?;
        let directories = prepared
            .iter()
            .map(|export| window_directory(parent, &export.window.id))
            .collect::<Result<Vec<_>>>()?;

        for directory in &directories {
            ensure_absent(directory)?;
        }

        let mut reserved = Vec::with_capacity(directories.len());
        for directory in &directories {
            if let Err(error) = reserve_directory(directory) {
                remove_empty_directories(&reserved);
                return Err(error);
            }
            reserved.push(directory.clone());
        }

        let mut outcomes = Vec::with_capacity(prepared.len());
        for (index, (export, directory)) in prepared
            .into_iter()
            .zip(directories.into_iter())
            .enumerate()
        {
            match write_prepared_export(export, directory) {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    remove_empty_directories(&reserved[index + 1..]);
                    return Ok(ExportArchiveOutcome {
                        windows: outcomes,
                        failure: Some(error.to_string()),
                    });
                }
            }
        }
        Ok(ExportArchiveOutcome {
            windows: outcomes,
            failure: None,
        })
    }

    fn prepare_export(&self, window_id: &str) -> Result<PreparedExport> {
        let window = self
            .get_window(window_id)?
            .ok_or_else(|| ArchiveError::NotFound(window_id.to_string()))?;
        let sources = self.list_sources(window_id)?;
        let coverage = self.coverage(window_id)?;
        let segments = self.list_segments(window_id)?;
        let transcript = self.latest_transcript(window_id)?;
        let people = self
            .conn
            .prepare(
                "SELECT DISTINCT p.id, p.display_name, p.state, p.revision
                 FROM people p JOIN turns t ON t.person_id = p.id
                 WHERE t.window_id = ?1 ORDER BY p.display_name",
            )?
            .query_map([window_id], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "display_name": row.get::<_, String>(1)?,
                    "state": row.get::<_, String>(2)?,
                    "revision": row.get::<_, i64>(3)?,
                }))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let notes = self
            .conn
            .prepare(
                "SELECT DISTINCT n.id, n.title, n.body, n.state, n.revision
                 FROM notes n JOIN note_sources ns ON ns.note_id = n.id
                 WHERE ns.window_id = ?1 ORDER BY n.updated_at DESC",
            )?
            .query_map([window_id], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "title": row.get::<_, String>(1)?,
                    "body": row.get::<_, String>(2)?,
                    "state": row.get::<_, String>(3)?,
                    "revision": row.get::<_, i64>(4)?,
                }))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(PreparedExport {
            window,
            sources,
            coverage,
            segments,
            transcript,
            people,
            notes,
        })
    }
}

fn window_directory(parent: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(ArchiveError::Invalid(
            "window id is not a portable directory name".into(),
        ));
    }
    Ok(parent.join(format!("window-{id}")))
}

fn ensure_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(destination_exists(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn reserve_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(destination_exists(path)),
        Err(error) => Err(error.into()),
    }
}

fn destination_exists(path: &Path) -> ArchiveError {
    ArchiveError::Invalid(format!(
        "export destination already exists: {}",
        path.display()
    ))
}

fn remove_empty_directories(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_dir(path);
    }
}

fn portable_segment_name(index: usize, segment: &Segment) -> String {
    let extension = Path::new(&segment.path)
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 12
                && value
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric())
        });
    match extension {
        Some(extension) => format!("segment-{index:04}.{extension}"),
        None => format!("segment-{index:04}"),
    }
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn write_prepared_export(prepared: PreparedExport, directory: PathBuf) -> Result<ExportOutcome> {
    let audio_directory = directory.join("audio");
    fs::create_dir(&audio_directory)?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut missing_audio_segments = 0usize;
    let mut exported_segments = Vec::with_capacity(prepared.segments.len());

    for (index, segment) in prepared.segments.iter().enumerate() {
        let source = Path::new(&segment.path);
        match File::open(source) {
            Ok(mut source_file) => {
                let name = portable_segment_name(index, segment);
                let target = audio_directory.join(&name);
                let mut target_file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
                let copied = io::copy(&mut source_file, &mut target_file)?;
                target_file.flush()?;
                files += 1;
                bytes = bytes.saturating_add(copied);
                exported_segments.push(json!({
                    "id": segment.id,
                    "source_id": segment.source_id,
                    "seq": segment.seq,
                    "path": format!("audio/{name}"),
                    "status": "available",
                    "start_ms": segment.start_ms,
                    "duration_ms": segment.duration_ms,
                    "bytes": copied,
                    "declared_bytes": segment.bytes,
                    "sha256": segment.sha256,
                }));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing_audio_segments += 1;
                exported_segments.push(json!({
                    "id": segment.id,
                    "source_id": segment.source_id,
                    "seq": segment.seq,
                    "path": Value::Null,
                    "status": "unavailable",
                    "start_ms": segment.start_ms,
                    "duration_ms": segment.duration_ms,
                    "bytes": 0,
                    "declared_bytes": segment.bytes,
                    "sha256": segment.sha256,
                }));
            }
            Err(error) => return Err(error.into()),
        }
    }

    if let Some(transcript) = &prepared.transcript {
        let mut text = String::new();
        for turn in &transcript.turns {
            let seconds = (turn.start_ms.max(0) / 1000) as u64;
            text.push_str(&format!(
                "[{:02}:{:02}:{:02}] {}\n",
                seconds / 3600,
                (seconds / 60) % 60,
                seconds % 60,
                turn.text
            ));
        }
        write_new_file(&directory.join("transcript.txt"), text.as_bytes())?;
        files += 1;
    }
    write_new_file(
        &directory.join("people.json"),
        &serde_json::to_vec_pretty(&prepared.people)
            .map_err(|error| ArchiveError::Invalid(error.to_string()))?,
    )?;
    files += 1;
    write_new_file(
        &directory.join("notes.json"),
        &serde_json::to_vec_pretty(&prepared.notes)
            .map_err(|error| ArchiveError::Invalid(error.to_string()))?,
    )?;
    files += 1;

    let status = if missing_audio_segments > 0 {
        ExportStatus::Partial
    } else if prepared.segments.is_empty() && prepared.transcript.is_some() {
        ExportStatus::TranscriptOnly
    } else {
        ExportStatus::Complete
    };
    let manifest = json!({
        "schema": 1,
        "exported_at": now_ms(),
        "status": status.as_str(),
        "missing_audio_segments": missing_audio_segments,
        "window": {
            "id": prepared.window.id,
            "origin": prepared.window.origin,
            "title": prepared.window.title,
            "started_at": prepared.window.started_at,
            "ended_at": prepared.window.ended_at,
            "state": prepared.window.state.as_str(),
            "revision": prepared.window.revision,
        },
        "sources": prepared.sources.iter().map(|source| json!({
            "id": source.id,
            "kind": source.kind.as_str(),
            "display_name": source.display_name,
            "state": source.state.as_str(),
            "pid": source.pid,
            "endpoint_id": source.endpoint_id,
        })).collect::<Vec<_>>(),
        "coverage": prepared.coverage.iter().map(|item| json!({
            "source_id": item.source_id,
            "state": item.state.as_str(),
            "gap_ms": item.gap_ms,
            "error": item.error,
        })).collect::<Vec<_>>(),
        "segments": exported_segments,
        "transcript": prepared.transcript.as_ref().map(|transcript| json!({
            "id": transcript.id,
            "revision": transcript.revision,
            "engine": transcript.engine,
            "model": transcript.model,
            "state": transcript.state,
            "turns": transcript.turns.iter().map(|turn| json!({
                "id": turn.id,
                "source_id": turn.source_id,
                "start_ms": turn.start_ms,
                "end_ms": turn.end_ms,
                "text": turn.text,
                "confidence": turn.confidence,
                "person_id": turn.person_id,
            })).collect::<Vec<_>>(),
        })),
        "people": prepared.people,
        "notes": prepared.notes,
    });
    let encoded = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| ArchiveError::Invalid(error.to_string()))?;
    publish_manifest(&directory.join("manifest.json"), &encoded)?;
    files += 1;

    Ok(ExportOutcome {
        path: directory,
        files,
        bytes,
        status,
        missing_audio_segments,
    })
}

fn publish_manifest(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| ArchiveError::Invalid("manifest has no parent directory".into()))?;
    let temporary = parent.join(format!(".manifest-{}.part", new_id("export")));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let write_result = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    if let Err(error) = fs::hard_link(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Err(destination_exists(path));
        }
        return Err(error.into());
    }
    let _ = fs::remove_file(&temporary);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{NewSegment, NewTurn, SourceKind};
    use super::*;
    use std::collections::HashSet;
    use std::fs;

    struct FixtureDir(PathBuf);

    impl FixtureDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("archive-export-{}", new_id("fixture")));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store_with_window() -> (Store, Window, Source, Source) {
        let store = Store::open_in_memory().unwrap();
        let window = store.create_window("test", "Export fixture").unwrap();
        let first = store
            .add_source(
                &window.id,
                SourceKind::System,
                "First source",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let second = store
            .add_source(
                &window.id,
                SourceKind::Microphone,
                "Second source",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        (store, window, first, second)
    }

    #[test]
    fn same_basename_segments_export_to_distinct_files_with_original_bytes() {
        let (store, window, first, second) = store_with_window();
        let fixture = FixtureDir::new();
        let first_dir = fixture.path().join("first");
        let second_dir = fixture.path().join("second");
        fs::create_dir(&first_dir).unwrap();
        fs::create_dir(&second_dir).unwrap();
        let first_path = first_dir.join("same.wav");
        let second_path = second_dir.join("same.wav");
        fs::write(&first_path, b"first generated audio").unwrap();
        fs::write(&second_path, b"second generated audio").unwrap();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &first.id,
                seq: 0,
                path: first_path.to_str().unwrap(),
                start_ms: 10,
                duration_ms: 20,
                bytes: 21,
                sha256: "first-hash",
            })
            .unwrap();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &second.id,
                seq: 0,
                path: second_path.to_str().unwrap(),
                start_ms: 30,
                duration_ms: 40,
                bytes: 22,
                sha256: "second-hash",
            })
            .unwrap();

        let output = fixture.path().join("output");
        let result = store.export_window(&window.id, &output).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(result.path.join("manifest.json")).unwrap()).unwrap();
        let segments = manifest["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 2);
        let paths = segments
            .iter()
            .map(|segment| segment["path"].as_str().unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(paths.len(), 2, "same basenames must not collide");
        for segment in segments {
            let path = result.path.join(segment["path"].as_str().unwrap());
            let expected = if segment["source_id"] == first.id {
                b"first generated audio".as_slice()
            } else {
                assert_eq!(segment["source_id"], second.id);
                b"second generated audio".as_slice()
            };
            assert_eq!(fs::read(path).unwrap(), expected);
            assert_eq!(segment["status"], "available");
        }
        assert_eq!(manifest["status"], "complete");
    }

    #[test]
    fn existing_window_file_or_directory_is_never_modified() {
        let (store, window, _, _) = store_with_window();
        let fixture = FixtureDir::new();
        let output = fixture.path().join("output");
        fs::create_dir(&output).unwrap();
        let destination = output.join(format!("window-{}", window.id));
        fs::create_dir(&destination).unwrap();
        let sentinel = destination.join("keep.bin");
        fs::write(&sentinel, b"preserve this output").unwrap();

        let error = store.export_window(&window.id, &output).unwrap_err();
        assert!(error.to_string().contains("already exists"));
        assert_eq!(fs::read(&sentinel).unwrap(), b"preserve this output");
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
    }

    #[test]
    fn missing_segment_is_partial_without_a_playable_path() {
        let (store, window, first, _) = store_with_window();
        let fixture = FixtureDir::new();
        let missing = fixture.path().join("unavailable.wav");
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &first.id,
                seq: 0,
                path: missing.to_str().unwrap(),
                start_ms: 1_250,
                duration_ms: 2_500,
                bytes: 123,
                sha256: "declared-hash",
            })
            .unwrap();
        let turns = [NewTurn {
            source_id: Some(&first.id),
            start_ms: 1_250,
            end_ms: 2_000,
            text: "Preserve this generated transcript.",
            confidence: None,
            person_id: None,
        }];
        store
            .insert_transcript(&window.id, "test", None, "complete", &turns)
            .unwrap();

        let result = store
            .export_window(&window.id, fixture.path().join("output"))
            .unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(result.path.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], "partial");
        assert_eq!(manifest["missing_audio_segments"], 1);
        let segment = &manifest["segments"][0];
        assert_eq!(
            segment["id"],
            store.list_segments(&window.id).unwrap()[0].id
        );
        assert_eq!(segment["source_id"], first.id);
        assert_eq!(segment["start_ms"], 1_250);
        assert_eq!(segment["duration_ms"], 2_500);
        assert_eq!(segment["status"], "unavailable");
        assert!(segment["path"].is_null());
        assert_eq!(result.bytes, 0);
        assert!(
            fs::read_to_string(result.path.join("transcript.txt"))
                .unwrap()
                .contains("Preserve this generated transcript.")
        );
        assert!(
            !serde_json::to_string(&manifest)
                .unwrap()
                .contains(missing.to_str().unwrap())
        );
    }

    #[test]
    fn transcript_only_window_completes_without_missing_media() {
        let (store, window, first, _) = store_with_window();
        let turns = [NewTurn {
            source_id: Some(&first.id),
            start_ms: 500,
            end_ms: 900,
            text: "Text-only generated fixture.",
            confidence: None,
            person_id: None,
        }];
        store
            .insert_transcript(&window.id, "test", None, "complete", &turns)
            .unwrap();

        let fixture = FixtureDir::new();
        let result = store
            .export_window(&window.id, fixture.path().join("output"))
            .unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(result.path.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], "transcript-only");
        assert_eq!(manifest["missing_audio_segments"], 0);
        assert_eq!(manifest["segments"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn hard_copy_failure_does_not_publish_a_manifest() {
        let (store, window, first, _) = store_with_window();
        let fixture = FixtureDir::new();
        let source = fixture.path().join("not-a-file.wav");
        fs::create_dir(&source).unwrap();
        store
            .add_segment(NewSegment {
                window_id: &window.id,
                source_id: &first.id,
                seq: 0,
                path: source.to_str().unwrap(),
                start_ms: 0,
                duration_ms: 1_000,
                bytes: 0,
                sha256: "directory-hash",
            })
            .unwrap();
        let output = fixture.path().join("output");

        assert!(store.export_window(&window.id, &output).is_err());
        let window_dir = output.join(format!("window-{}", window.id));
        assert!(!window_dir.join("manifest.json").exists());
    }
}
