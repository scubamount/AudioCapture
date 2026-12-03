//! Command-line access to the local audio archive.

use audio_capture::archive::{
    CoverageState, JobKind, NewNoteSource, NewSegment, NewTurn, NoteState, PersonState, SourceKind,
    TranscriptCue, WindowState, default_archive_path,
};
use audio_capture::speech::WorkerSpeechEngine;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "help".into());
    if matches!(command.as_str(), "seed" | "bench") {
        let test_library = audio_capture::library::archive_override()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let own = match &test_library {
            Some(path) => audio_capture::library::is_user_library(path)?,
            None => true,
        };
        if own {
            eprintln!(
                "The {command} command writes test entries and needs AUDIO_CAPTURE_ARCHIVE set to a database path in a test folder, not your own library."
            );
            return Ok(ExitCode::from(2));
        }
    }
    let selected_path = audio_capture::library::bind_archive;
    if matches!(command.as_str(), "help" | "--help" | "-h") {
        let database = match default_archive_path() {
            Ok(path) => path.display().to_string(),
            Err(error) => format!("unavailable: {error}"),
        };
        println!(
            "usage: archive <list|show|search|doctor|jobs|import|import-transcript|transcribe|backup|enqueue|seed|export|retain|import-folder|recover|bench> ...\n\
             import <file> [duration-ms] [--managed-copy]: reference unless explicitly copied\n\
             retain <quota-bytes>: remove eligible managed copies only; nonpositive is a no-op\n\
             environment: AUDIO_CAPTURE_ARCHIVE overrides the database path\n\
             seed and bench require AUDIO_CAPTURE_ARCHIVE to point to a database in a test folder\n\
             database: {database}"
        );
        return Ok(ExitCode::SUCCESS);
    }
    if command == "retain" {
        let quota = args
            .next()
            .ok_or("usage: archive retain <quota-bytes>")?
            .parse::<i64>()
            .map_err(|_| "invalid quota".to_string())?;
        if args.next().is_some() {
            return Err("usage: archive retain <quota-bytes>".into());
        }
        if quota <= 0 {
            println!("0\t0\tquota_skipped=true");
            return Ok(ExitCode::SUCCESS);
        }
        let path = selected_path()?;
        let _maintenance =
            audio_capture::archive::lock_recorder(&path).map_err(|e| e.to_string())?;
        let store = audio_capture::library::open_archive(&path).map_err(|e| e.to_string())?;
        let outcome = store.enforce_quota(quota).map_err(|e| e.to_string())?;
        println!(
            "{}\t{}\tremaining_managed_bytes={}\tprotected_bytes={}\tquota_met={}\tfailures={}",
            outcome.removed_windows,
            outcome.removed_bytes,
            outcome.remaining_managed_bytes,
            outcome.protected_bytes,
            outcome.quota_met,
            outcome.failures.len(),
        );
        for failure in &outcome.failures {
            eprintln!("retention: {failure}");
        }
        if !outcome.quota_met {
            eprintln!("retention: managed quota not met; protected or unverified files were kept");
        }
        return Ok(if outcome.quota_met && outcome.failures.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let path = selected_path()?;
    let _maintenance = if command == "recover" {
        Some(audio_capture::archive::lock_recorder(&path).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let store = audio_capture::library::open_archive(&path).map_err(|error| error.to_string())?;

    match command.as_str() {
        "list" => {
            let limit = args
                .next()
                .map(|value| value.parse().map_err(|_| "invalid limit".to_string()))
                .transpose()?
                .unwrap_or(20);
            for window in store
                .list_windows(limit)
                .map_err(|error| error.to_string())?
            {
                println!(
                    "{}\t{}\t{}\t{}",
                    window.id,
                    window.state.as_str(),
                    window.started_at,
                    window.title
                );
            }
        }
        "show" => {
            let id = args.next().ok_or("usage: archive show <window-id>")?;
            let window = store
                .get_window(&id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("window not found: {id}"))?;
            println!(
                "window {}\nstate {}\norigin {}\ntitle {}\nstarted {}\nended {:?}",
                window.id,
                window.state.as_str(),
                window.origin,
                window.title,
                window.started_at,
                window.ended_at
            );
            println!("sources:");
            for source in store.list_sources(&id).map_err(|error| error.to_string())? {
                println!(
                    "  {} {} {} {}",
                    source.id,
                    source.kind.as_str(),
                    source.state.as_str(),
                    source.display_name
                );
            }
            println!("coverage:");
            for coverage in store.coverage(&id).map_err(|error| error.to_string())? {
                println!(
                    "  {} {} gap={}ms error={:?}",
                    coverage.source_id,
                    coverage.state.as_str(),
                    coverage.gap_ms,
                    coverage.error
                );
            }
            println!("segments:");
            for segment in store
                .list_segments(&id)
                .map_err(|error| error.to_string())?
            {
                println!(
                    "  {} seq={} {}ms {} bytes {}",
                    segment.id, segment.seq, segment.duration_ms, segment.bytes, segment.path
                );
            }
            if let Some(transcript) = store
                .latest_transcript(&id)
                .map_err(|error| error.to_string())?
            {
                println!(
                    "transcript revision {} {} turns",
                    transcript.revision,
                    transcript.turns.len()
                );
                for turn in transcript.turns {
                    println!("  {}..{} {}", turn.start_ms, turn.end_ms, turn.text);
                }
            }
        }
        "search" => {
            let query = args.next().ok_or("usage: archive search <query> [limit]")?;
            let limit = args
                .next()
                .map(|value| value.parse().map_err(|_| "invalid limit".to_string()))
                .transpose()?
                .unwrap_or(20);
            for hit in store
                .search(&query, limit)
                .map_err(|error| error.to_string())?
            {
                println!(
                    "{}\t{}..{}\t{}",
                    hit.window_id, hit.start_ms, hit.end_ms, hit.text
                );
            }
        }
        "doctor" => {
            let issues = store.doctor().map_err(|error| error.to_string())?;
            for issue in &issues {
                println!(
                    "{}\t{}\t{}",
                    issue.kind,
                    issue.window_id.as_deref().unwrap_or("-"),
                    issue.detail
                );
            }
            if !issues.is_empty() {
                return Ok(ExitCode::FAILURE);
            }
        }
        "jobs" => {
            let limit = args
                .next()
                .map(|value| value.parse().map_err(|_| "invalid limit".to_string()))
                .transpose()?
                .unwrap_or(20);
            for job in store.list_jobs(limit).map_err(|error| error.to_string())? {
                println!(
                    "{}\t{}\t{}\tattempts={}\t{}",
                    job.id,
                    job.kind.as_str(),
                    job.state.as_str(),
                    job.attempts,
                    job.last_error.as_deref().unwrap_or("")
                );
            }
        }
        "import" => {
            let usage = "usage: archive import <file> [duration-ms] [--managed-copy]";
            let path = args.next().ok_or(usage)?;
            let mut managed = false;
            let mut duration_ms = None;
            for arg in args {
                match arg.as_str() {
                    "--managed-copy" if !managed => managed = true,
                    value if duration_ms.is_none() && !value.starts_with("--") => {
                        duration_ms = Some(value.parse().map_err(|_| "invalid duration")?);
                    }
                    _ => return Err(usage.into()),
                }
            }
            let duration_ms = duration_ms.unwrap_or(0);
            let title = std::path::Path::new(&path)
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("Imported audio");
            let outcome = if managed {
                store.import_managed_copy(&path, title, duration_ms)
            } else {
                store.import_file(&path, title, duration_ms)
            }
            .map_err(|error| error.to_string())?;
            let mode = match (managed, outcome.duplicate) {
                (true, true) => "\tno managed copy made",
                (true, false) => "\tmanaged copy",
                (false, _) => "",
            };
            println!(
                "{}\t{}\t{}{}",
                outcome.window.id,
                if outcome.duplicate {
                    "duplicate"
                } else {
                    "imported"
                },
                outcome.window.title,
                mode,
            );
        }
        "backup" => {
            let path = args.next().ok_or("usage: archive backup <file>")?;
            store.backup(&path).map_err(|error| error.to_string())?;
            println!("backup written to {path}");
        }
        "enqueue" => {
            let kind = args
                .next()
                .ok_or("usage: archive enqueue <kind> <key> <payload>")?;
            let key = args
                .next()
                .ok_or("usage: archive enqueue <kind> <key> <payload>")?;
            let payload = args.next().unwrap_or_default();
            let kind = match kind.as_str() {
                "transcribe" => JobKind::Transcribe,
                "match" => JobKind::Match,
                "note" => JobKind::Note,
                "import" => JobKind::Import,
                "export" => JobKind::Export,
                "retention" => JobKind::Retention,
                "backup" => JobKind::Backup,
                other => return Err(format!("unknown job kind: {other}")),
            };
            let job = store
                .enqueue(kind, &key, &payload)
                .map_err(|error| error.to_string())?;
            println!("{}\t{}", job.id, job.state.as_str());
        }
        "export" => {
            let out_dir = args
                .next()
                .ok_or("usage: archive export <out-dir> [window-id]")?;
            if let Some(window_id) = args.next() {
                let outcome = store
                    .export_window(&window_id, &out_dir)
                    .map_err(|error| error.to_string())?;
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    outcome.path.display(),
                    outcome.status.as_str(),
                    outcome.files,
                    outcome.bytes,
                    outcome.missing_audio_segments,
                );
                if outcome.status == audio_capture::archive::ExportStatus::Partial {
                    return Ok(ExitCode::FAILURE);
                }
            } else {
                let report = store
                    .export_archive(&out_dir)
                    .map_err(|error| error.to_string())?;
                for outcome in &report.windows {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        outcome.path.display(),
                        outcome.status.as_str(),
                        outcome.files,
                        outcome.bytes,
                        outcome.missing_audio_segments,
                    );
                }
                if let Some(failure) = report.failure.as_deref() {
                    return Err(format!(
                        "archive export stopped after {} completed window(s): {failure}",
                        report.windows.len()
                    ));
                }
                if !report.is_successful() {
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        "import-folder" => {
            let folder = args
                .next()
                .ok_or("usage: archive import-folder <dir> [recursive] [quiet-seconds]")?;
            let recursive = args
                .next()
                .map(|value| value == "recursive" || value == "true")
                .unwrap_or(false);
            let quiet = args
                .next()
                .map(|value| {
                    value
                        .parse()
                        .map_err(|_| "invalid quiet period".to_string())
                })
                .transpose()?
                .unwrap_or(0);
            let outcome = store
                .import_folder(&folder, recursive, quiet)
                .map_err(|error| error.to_string())?;
            println!(
                "{}\t{}\t{}",
                outcome.imported, outcome.duplicates, outcome.skipped
            );
        }
        "transcribe" => {
            let window_id = args.next().ok_or(
                "usage: archive transcribe <window-id> [source-id] --base-url URL --model MODEL",
            )?;
            let mut source_id = None;
            let mut base_url = None;
            let mut model = None;
            let mut api_key_env = None;
            let mut output_dir = None;
            let mut transcribe_path = None;
            while let Some(argument) = args.next() {
                match argument.as_str() {
                    "--base-url" => base_url = args.next(),
                    "--model" => model = args.next(),
                    "--api-key-env" => api_key_env = args.next(),
                    "--output-dir" => output_dir = args.next(),
                    "--transcribe" => transcribe_path = args.next(),
                    value if value.starts_with("--") => {
                        return Err(format!("unknown transcribe option: {value}"));
                    }
                    value => source_id = Some(value.to_string()),
                }
            }
            let base_url = base_url.ok_or("archive transcribe requires --base-url")?;
            let model = model.ok_or("archive transcribe requires --model")?;
            let sources = store
                .list_sources(&window_id)
                .map_err(|error| error.to_string())?;
            let selected = match source_id.as_deref() {
                Some(id) => vec![
                    sources
                        .iter()
                        .find(|source| source.id == id)
                        .ok_or_else(|| format!("unknown source: {id}"))?,
                ],
                None => sources.iter().collect(),
            };
            if selected.is_empty() {
                return Err("window has no sources".into());
            }
            let root = match output_dir {
                Some(dir) => PathBuf::from(dir),
                None => {
                    let millis = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|error| error.to_string())?
                        .as_millis();
                    path.parent()
                        .unwrap_or_else(|| std::path::Path::new("."))
                        .join("transcripts")
                        .join(format!("{window_id}-{millis}"))
                }
            };
            fs::create_dir_all(&root).map_err(|error| error.to_string())?;
            let transcribe_path = transcribe_path.map(PathBuf::from).unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(|dir| dir.join("transcribe.exe")))
                    .unwrap_or_else(|| PathBuf::from("transcribe.exe"))
            });
            let engine = audio_capture::speech::engine_from_env(
                WorkerSpeechEngine::new(transcribe_path, base_url, model, api_key_env.clone()),
                4,
            )
            .map_err(|error| error.to_string())?;
            let mut cues = Vec::new();
            for source in selected {
                let segments = store
                    .list_segments(&window_id)
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .filter(|segment| segment.source_id == source.id)
                    .collect::<Vec<_>>();
                for segment in segments {
                    let segment_dir = root.join(format!("{}-{}", source.id, segment.seq));
                    fs::create_dir_all(&segment_dir).map_err(|error| error.to_string())?;
                    let result = engine
                        .transcribe(std::path::Path::new(&segment.path), &segment_dir)
                        .map_err(|error| error.to_string())?;
                    cues.extend(result.segments.into_iter().map(|cue| TranscriptCue {
                        source_id: Some(source.id.clone()),
                        start_ms: cue.start_ms + segment.start_ms,
                        end_ms: cue.end_ms + segment.start_ms,
                        text: cue.text,
                    }));
                }
            }
            if cues.is_empty() {
                return Err("transcribe produced no transcript text".into());
            }
            cues.sort_by_key(|cue| cue.start_ms);
            let transcript = store
                .import_transcript_rows(&window_id, "transcribe", &cues)
                .map_err(|error| error.to_string())?;
            println!(
                "{}\t{}\t{}\t{}",
                transcript.id,
                transcript.revision,
                transcript.turns.len(),
                root.display()
            );
        }
        "bench" => {
            let windows = args
                .next()
                .map(|value| {
                    value
                        .parse()
                        .map_err(|_| "invalid window count".to_string())
                })
                .transpose()?
                .unwrap_or(1_000);
            let turns_per_window = args
                .next()
                .map(|value| value.parse().map_err(|_| "invalid turn count".to_string()))
                .transpose()?
                .unwrap_or(10);
            let build_start = Instant::now();
            let bench_dir = path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("bench");
            fs::create_dir_all(&bench_dir).map_err(|error| error.to_string())?;
            for index in 0..windows {
                let window = store
                    .create_window("bench", &format!("Bench window {index}"))
                    .map_err(|error| error.to_string())?;
                let source = store
                    .add_source(
                        &window.id,
                        SourceKind::File,
                        "bench.wav",
                        Some("bench.wav"),
                        None,
                        None,
                        None,
                    )
                    .map_err(|error| error.to_string())?;
                let segment_path = bench_dir.join(format!("{index}.wav"));
                fs::write(&segment_path, b"bench").map_err(|error| error.to_string())?;
                let segment_path = segment_path.to_string_lossy();
                store
                    .add_segment(NewSegment {
                        window_id: &window.id,
                        source_id: &source.id,
                        seq: 0,
                        path: &segment_path,
                        start_ms: 0,
                        duration_ms: 60_000,
                        bytes: 5,
                        sha256: "0000000000000000000000000000000000000000000000000000000000000000",
                    })
                    .map_err(|error| error.to_string())?;
                let texts: Vec<String> = (0..turns_per_window)
                    .map(|turn| format!("archive benchmark passage {index} {turn}"))
                    .collect();
                let turns: Vec<NewTurn<'_>> = texts
                    .iter()
                    .enumerate()
                    .map(|(turn, text)| NewTurn {
                        source_id: Some(&source.id),
                        start_ms: turn as i64 * 1000,
                        end_ms: turn as i64 * 1000 + 900,
                        text,
                        confidence: Some(0.9),
                        person_id: None,
                    })
                    .collect();
                let transcript = store
                    .insert_transcript(&window.id, "bench", None, "ready", &turns)
                    .map_err(|error| error.to_string())?;
                let note_sources = transcript
                    .turns
                    .iter()
                    .map(|turn| NewNoteSource {
                        window_id: &window.id,
                        turn_id: &turn.id,
                        start_ms: turn.start_ms,
                        end_ms: turn.end_ms,
                    })
                    .collect::<Vec<_>>();
                store
                    .create_note(
                        &format!("Bench note {index}"),
                        "archive benchmark note",
                        &note_sources,
                    )
                    .map_err(|error| error.to_string())?;
            }
            let build_ms = build_start.elapsed().as_millis();
            let notes_start = Instant::now();
            let notes = store
                .list_notes(windows)
                .map_err(|error| error.to_string())?;
            let mut note_sources = 0;
            for note in &notes {
                note_sources += store
                    .note_sources(&note.id)
                    .map_err(|error| error.to_string())?
                    .len();
            }
            let note_ms = notes_start.elapsed().as_millis();
            let queries = [
                "archive",
                "benchmark",
                "passage",
                "window",
                "local",
                "coverage",
                "search",
                "notes",
                "people",
                "audio",
            ];
            let search_start = Instant::now();
            for query in queries.iter().cycle().take(20) {
                store.search(query, 20).map_err(|error| error.to_string())?;
            }
            let search_ms = search_start.elapsed().as_millis();
            println!(
                "windows={windows} turns={} notes={} note_sources={note_sources} build_ms={build_ms} search_ms={search_ms} note_ms={note_ms}",
                windows * turns_per_window,
                notes.len()
            );
        }
        "import-transcript" => {
            let window_id = args
                .next()
                .ok_or("usage: archive import-transcript <window-id> <file> [parser]")?;
            let path = args
                .next()
                .ok_or("usage: archive import-transcript <window-id> <file> [parser]")?;
            let parser = args.next().unwrap_or_else(|| "text".into());
            let transcript = store
                .import_transcript(&window_id, &path, &parser)
                .map_err(|error| error.to_string())?;
            println!(
                "{}\t{}\t{}",
                transcript.id,
                transcript.revision,
                transcript.turns.len()
            );
        }
        "recover" => {
            let count = store
                .recover_open_windows()
                .map_err(|error| error.to_string())?;
            println!("{count} windows recovered");
        }
        "seed" => {
            let reviewer = store
                .create_person("Speaker C", PersonState::Confirmed)
                .map_err(|error| error.to_string())?;
            store
                .create_person("Speaker B", PersonState::Suggested)
                .map_err(|e| e.to_string())?;
            store
                .create_person("Speaker A", PersonState::Inferred)
                .map_err(|e| e.to_string())?;
            let samples = [
                (
                    "Budget review",
                    "The budget review follows the cost forecast and makes coverage obvious.",
                    "For the budget review, share the cost forecast.",
                ),
                (
                    "Hiring plan",
                    "The hiring plan includes a workshop.",
                    "The hiring plan needs a training calendar and a cost forecast.",
                ),
                (
                    "Design review",
                    "The design review covers the new controls.",
                    "For the design review, compare the sample screens.",
                ),
            ];
            for (index, (title, first, second)) in samples.into_iter().enumerate() {
                let window = store
                    .create_window("seed", title)
                    .map_err(|error| error.to_string())?;
                let source = store
                    .add_source(
                        &window.id,
                        SourceKind::Process,
                        "Microsoft Teams",
                        None,
                        Some(1200 + index as u32),
                        None,
                        None,
                    )
                    .map_err(|error| error.to_string())?;
                store
                    .set_coverage(&window.id, &source.id, CoverageState::Complete, 0, None)
                    .map_err(|error| error.to_string())?;
                let seed_dir = path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("seed");
                std::fs::create_dir_all(&seed_dir).map_err(|error| error.to_string())?;
                for seq in 0..3 {
                    let segment_path = seed_dir.join(format!("{}-{seq}.wav", window.id));
                    std::fs::write(&segment_path, b"seed").map_err(|error| error.to_string())?;
                    let segment_text = segment_path.to_string_lossy().to_string();
                    store
                        .add_segment(NewSegment {
                            window_id: &window.id,
                            source_id: &source.id,
                            seq,
                            path: &segment_text,
                            start_ms: seq * 300_000,
                            duration_ms: 300_000,
                            bytes: 4,
                            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
                        })
                        .map_err(|error| error.to_string())?;
                }
                let system = store
                    .add_source(
                        &window.id,
                        SourceKind::System,
                        "System audio",
                        None,
                        None,
                        None,
                        None,
                    )
                    .map_err(|error| error.to_string())?;
                store
                    .set_coverage(&window.id, &system.id, CoverageState::Complete, 0, None)
                    .map_err(|error| error.to_string())?;
                let system_path = seed_dir.join(format!("{}-system.wav", window.id));
                std::fs::write(&system_path, b"seed").map_err(|error| error.to_string())?;
                let system_text = system_path.to_string_lossy().to_string();
                store
                    .add_segment(NewSegment {
                        window_id: &window.id,
                        source_id: &system.id,
                        seq: 0,
                        path: &system_text,
                        start_ms: 0,
                        duration_ms: 300_000,
                        bytes: 4,
                        sha256: "0000000000000000000000000000000000000000000000000000000000000000",
                    })
                    .map_err(|error| error.to_string())?;
                store
                    .close_window(&window.id, WindowState::Complete)
                    .map_err(|error| error.to_string())?;
                let turns = [
                    NewTurn {
                        source_id: Some(&source.id),
                        start_ms: 1_000,
                        end_ms: 8_000,
                        text: first,
                        confidence: Some(0.94),
                        person_id: Some(&reviewer.id),
                    },
                    NewTurn {
                        source_id: Some(&source.id),
                        start_ms: 12_000,
                        end_ms: 18_000,
                        text: second,
                        confidence: Some(0.91),
                        person_id: None,
                    },
                ];
                let transcript = store
                    .insert_transcript(&window.id, "seed", Some("local"), "ready", &turns)
                    .map_err(|error| error.to_string())?;
                if index == 0 {
                    store
                        .create_note(
                            "",
                            "Keep the cost forecast with the budget review.",
                            &[NewNoteSource {
                                window_id: &window.id,
                                turn_id: &transcript.turns[0].id,
                                start_ms: 1_000,
                                end_ms: 8_000,
                            }],
                        )
                        .map_err(|error| error.to_string())?;
                }
            }
            store.refresh_topics(3).map_err(|error| error.to_string())?;
            println!("Seeded 3 recordings");
        }
        other => return Err(format!("unknown command: {other}")),
    }
    Ok(ExitCode::SUCCESS)
}

#[allow(dead_code)]
fn _type_checks() {
    let _ = (
        CoverageState::Pending,
        SourceKind::Process,
        WindowState::Recording,
        PersonState::Unknown,
        NoteState::Current,
    );
}
