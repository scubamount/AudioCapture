mod replay;

use audio_capture::archive::Store;
use audio_capture::catchup::{self, Phase, Progress};
use audio_capture::voice_models;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn audio_frames(file: &File, _: &Path) -> Result<u64, String> {
    let (mut reader, _) = crate::video::PcmReader::open_local(file)?;
    let bytes = io::copy(&mut reader, &mut io::sink())
        .map_err(|e| format!("The audio could not be decoded: {e}"))?;
    if bytes == 0 || bytes % 2 != 0 {
        return Err("The recording contains no complete audio samples.".into());
    }
    // The saved-file decoder supplies 16 kHz mono PCM16. The recorder clock is 48 kHz.
    (bytes / 2)
        .checked_mul(3)
        .ok_or_else(|| "The recording is too long to index.".into())
}

fn count(n: u32, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn summary(p: &Progress, skipped: u32) -> String {
    if p.recordings == 0 && p.transcripts == 0 && p.people == 0 && skipped == 0 {
        if p.phase == Phase::People && p.done != 0 {
            return format!("Checked voices in {}.", count(p.done, "earlier recording"));
        }
        return "Everything from earlier versions is already here.".into();
    }
    let mut result = if p.recordings == 0 && p.transcripts == 0 && p.people == 0 {
        return format!("Skipped {}.", count(skipped, "item"));
    } else if p.recordings == 0 && p.transcripts == 0 {
        format!("Added {} to People", count(p.people, "voice"))
    } else {
        let mut added = format!(
            "Added {} and {}",
            count(p.recordings, "recording"),
            count(p.transcripts, "transcript")
        );
        if p.people != 0 {
            added.push_str(&format!(" with {} new to People", count(p.people, "voice")));
        }
        added
    };
    if skipped != 0 {
        result.push_str(&format!("; skipped {}", count(skipped, "item")));
    }
    result.push('.');
    result
}

fn people(
    store: &Store,
    p: &mut Progress,
    emit: &mut dyn FnMut(&Progress),
    status: &str,
) -> Result<Option<&'static str>, String> {
    p.phase = Phase::People;
    p.done = 0;
    p.total = 0;
    let unavailable = match status {
        "ready" => None,
        "missing" => Some("People skipped: voice models are not installed."),
        _ => Some("People skipped: the voice models could not be verified."),
    };
    if let Some(reason) = unavailable {
        p.skipped += 1;
        p.message = reason.into();
        emit(p);
        return Ok(Some(reason));
    }
    let work = store.catchup_voice_work().map_err(|e| e.to_string())?;
    p.total = u32::try_from(work.len()).unwrap_or(u32::MAX);
    if work.is_empty() {
        p.message = "No earlier recordings need voice analysis.".into();
        emit(p);
        return Ok(None);
    }
    let Ok(mut analyzer) = voice_models::Analyzer::load() else {
        let reason = "People skipped: the voice models could not be opened.";
        p.skipped += 1;
        p.message = reason.into();
        emit(p);
        return Ok(Some(reason));
    };
    for item in work {
        let record = &item.recording;
        p.message = format!(
            "Checking voices in earlier recordings: {} of {}",
            p.done + 1,
            p.total
        );
        emit(p);
        match replay::analyze(record, &item, &mut analyzer) {
            Ok(clips) => {
                p.people += store
                    .catchup_finish_voices(&item, &clips, "done", "")
                    .map_err(|e| e.to_string())?;
            }
            Err(skip) => {
                store
                    .catchup_finish_voices(
                        &item,
                        &[],
                        if skip.retry { "retry" } else { "skipped" },
                        &skip.message,
                    )
                    .map_err(|e| e.to_string())?;
                p.skipped += 1;
                p.message = format!("People skipped {}: {}", record.title, skip.message);
            }
        }
        p.done += 1;
        emit(p);
    }
    Ok(None)
}

fn run(
    store: &Store,
    locations: catchup::Locations,
    include_people: bool,
    p: &mut Progress,
    emit: &mut dyn FnMut(&Progress),
) -> Result<(), String> {
    catchup::bring_in(
        store,
        locations,
        p,
        emit,
        audio_frames,
        crate::attribution::catchup_journal,
    )
    .map_err(|e| e.to_string())?;
    let reason = if include_people {
        people(store, p, emit, &voice_models::model_status())?
    } else {
        None
    };
    p.message = summary(p, p.skipped - u32::from(reason.is_some()));
    if let Some(reason) = reason {
        if p.recordings == 0 && p.transcripts == 0 && p.skipped == 1 {
            p.message = reason.into();
        } else {
            p.message.push(' ');
            p.message.push_str(reason);
        }
    }
    Ok(())
}

pub(super) fn cli(mut args: impl Iterator<Item = OsString>) -> i32 {
    const USAGE: &str = "Usage: transcribe library-catchup [--json] [--people] [--existing-library ABSOLUTE_DB --archive-id UUID]";
    let (mut json, mut include_people, mut unknown) = (false, false, false);
    let (mut library, mut id) = (None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") if !json => json = true,
            Some("--people") if !include_people => include_people = true,
            Some("--existing-library") if library.is_none() => {
                library = args.next().map(PathBuf::from);
                unknown |= library.as_ref().is_none_or(|path| !path.is_absolute());
            }
            Some("--archive-id") if id.is_none() => {
                id = Some(crate::attribution::parse_archive_id(args.next()));
            }
            _ => unknown = true,
        }
    }
    let mut p = Progress::default();
    let mut stdout = io::stdout().lock();
    let mut output = Ok(());
    let mut emit = |p: &Progress| {
        if json && output.is_ok() {
            output = writeln!(stdout, "{}", p.to_line()).and_then(|()| stdout.flush());
        }
    };
    let result = (|| {
        if unknown {
            return Err(USAGE.into());
        }
        let store = match (library, id) {
            (Some(path), Some(id)) => {
                audio_capture::library::validate_archive_destination(&path)?;
                Store::open_existing_bound(&path, &id?)
            }
            (None, None) => {
                let path = audio_capture::library::bind_archive()?;
                audio_capture::library::open_archive(&path)
            }
            _ => return Err(USAGE.into()),
        }
        .map_err(|e| e.to_string())?;
        run(
            &store,
            catchup::profile_locations()?,
            include_people,
            &mut p,
            &mut emit,
        )
    })();
    let failed = result.is_err();
    if let Err(e) = result {
        p.phase = Phase::Failed;
        p.message = format!(
            "Could not finish bringing in earlier recordings: {}",
            e.replace(['\r', '\n'], " ")
        );
        if json {
            eprintln!("{}", p.message);
        }
    } else {
        p.phase = Phase::Done;
        p.done = p.total;
    }
    emit(&p);
    if !json {
        output = writeln!(stdout, "{}", p.message).and_then(|()| stdout.flush());
    }
    i32::from(failed || output.is_err())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    #[test]
    fn sealed_transcript_without_recording_uses_real_journal_reader() {
        let tmp = std::env::temp_dir().join(format!(
            "catchup-journal-{}-{}",
            std::process::id(),
            audio_capture::archive::now_ms()
        ));
        fs::create_dir(&tmp).unwrap();
        let rows = [
            json!({"type":"begin","sequence":1,"schema":1,"session":"capture","interval":"live-early","sources":["Microphone"],"start_frame":48000}),
            json!({"type":"speech","sequence":2,"id":"one","source":"Microphone","start_frame":72000,"end_frame":96000,"text":"Early words."}),
            json!({"type":"end","sequence":3,"cutoff_frame":120000,"speech_entries":1,"gaps":0,"incomplete":false}),
        ];
        fs::write(
            tmp.join("Transcript-live-early.segments.jsonl"),
            rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        fs::write(tmp.join("Transcript-live-early.txt"), "Early words.").unwrap();
        let db = Store::open_in_memory().unwrap();
        let mut p = Progress::default();
        let mut lines = Vec::new();
        run(
            &db,
            catchup::Locations {
                folders: vec![tmp.clone()],
                receipts: None,
                use_settings: false,
            },
            false,
            &mut p,
            &mut |p| lines.push(p.clone()),
        )
        .unwrap();
        assert_eq!((p.recordings, p.transcripts, p.skipped), (0, 1, 0));
        assert!(
            lines
                .iter()
                .any(|p| p.phase == Phase::Transcripts && p.done == 1)
        );
        assert_eq!(db.voice_usage(None).unwrap(), (0, 0));
        let mut optional = Progress::default();
        let mut messages = Vec::new();
        let before = db.catchup_ledger().unwrap();
        let reason = people(
            &db,
            &mut optional,
            &mut |p| messages.push(p.clone()),
            "missing",
        )
        .unwrap()
        .unwrap();
        assert!(reason.contains("voice models are not installed"));
        assert_eq!(optional.phase, Phase::People);
        assert_eq!((optional.people, optional.skipped), (0, 1));
        assert_eq!(messages.last(), Some(&optional));
        assert_eq!(db.catchup_ledger().unwrap(), before);
        assert_eq!(db.voice_usage(None).unwrap(), (0, 0));
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn receipt_finds_another_folder_and_rechecks_only_changed_inputs() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!(
            "catchup-published-{}-{}",
            std::process::id(),
            audio_capture::archive::now_ms()
        ));
        let receipts = root.join("live-v1");
        let destination = root.join("saved transcripts");
        let owner = receipts.join("interval-live-earlier");
        fs::create_dir_all(&owner).unwrap();
        fs::create_dir_all(&destination).unwrap();
        let index = destination.join("Transcript-live-earlier-1.segments.jsonl");
        let text = destination.join("Transcript-live-earlier-1.txt");
        let receipt = owner.join("published.json");
        fs::write(&index,concat!(
            "{\"type\":\"begin\",\"sequence\":1,\"schema\":1,\"session\":\"capture\",\"interval\":\"live-earlier\",\"start_frame\":0,\"sources\":[\"Microphone\"]}\n",
            "{\"type\":\"speech\",\"sequence\":2,\"id\":\"one\",\"source\":\"Microphone\",\"start_frame\":0,\"end_frame\":48000,\"text\":\"Published words.\"}\n",
            "{\"type\":\"end\",\"sequence\":3,\"cutoff_frame\":48000,\"gaps\":0,\"speech_entries\":1,\"incomplete\":false}\n"
        )).unwrap();
        fs::write(&text, "Published words.").unwrap();
        let save = |text_hash: String| {
            fs::write(&receipt,json!({"interval":"live-earlier","directory":destination,"number":1,
            "text_sha256":text_hash,"journal_sha256":audio_capture::archive::sha256_file(&index).unwrap()}).to_string()).unwrap()
        };
        let locations = || catchup::Locations {
            folders: vec![],
            receipts: Some(receipts.clone()),
            use_settings: false,
        };
        let db = Store::open_in_memory().unwrap();
        save("0".repeat(64));
        let mut p = Progress::default();
        run(&db, locations(), false, &mut p, &mut |_| {}).unwrap();
        assert_eq!((p.transcripts, p.skipped), (0, 1));
        assert!(db.list_windows(1).unwrap().is_empty());
        save(audio_capture::archive::sha256_file(&text).unwrap());
        // Length is part of the receipt's physical identity even on filesystems with coarse clocks.
        fs::OpenOptions::new()
            .append(true)
            .open(&receipt)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        let mut p = Progress::default();
        run(&db, locations(), false, &mut p, &mut |_| {}).unwrap();
        assert_eq!((p.transcripts, p.skipped), (1, 0));
        assert_eq!(db.search("Published", 2).unwrap().len(), 1);
        let locks: Vec<_> = [&receipt, &text, &index]
            .into_iter()
            .map(|p| {
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(p)
                    .unwrap()
            })
            .collect();
        let mut p = Progress::default();
        run(&db, locations(), false, &mut p, &mut |_| {}).unwrap();
        assert_eq!((p.transcripts, p.skipped), (0, 0));
        drop(locks);
        fs::remove_dir_all(root).unwrap();
    }
}
