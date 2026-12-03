//! Local model setup only. A model installation is never a capture or enrollment grant.
use crate::model_pack::{self, Need, SetupPlan};
use audio_capture::voice_models::{self, PACK_ASSETS};
use serde_json::json;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const USAGE: &str = "Usage: transcribe local-setup status
       transcribe local-setup install [--downloads none|FILE[,FILE...]] --confirmed
       transcribe local-setup import DIR --confirmed
       transcribe local-setup --help";

fn help() {
    println!(
        "{USAGE}\n\nstatus   Verify the active local model files; no download, inference, or disk changes."
    );
    println!(
        "install  Use verified copies first. Only missing files are downloaded. Pass --downloads none for an offline install, or list the filenames approved for download."
    );
    println!("import   Verify the following fixed files together in DIR; never uses the network:");
    for asset in &PACK_ASSETS {
        println!(
            "  {} ({} bytes; SHA-256 {})",
            asset.filename, asset.bytes, asset.sha256
        );
    }
    println!(
        "  {} ({} bytes; SHA-256 {})",
        model_pack::WHISPER_ZIP_FILENAME,
        model_pack::PACK_BYTES,
        model_pack::PACK_SHA256
    );
    println!(
        "Whisper base.en transcribes English. Alkove Cue detects speech, Timbre recognizes voices and Focus helps isolate a voice for playback. The ZIP is needed only if no verified Whisper copy is available. No command records audio, enrolls voices, uploads audio or grants a server access."
    );
}

fn model(need: &Need, filename: Option<&str>) -> serde_json::Value {
    let download = need.download();
    let source = need.local_copy.as_ref().map(|path| match filename {
        Some(name) => path.join(name),
        None => path.clone(),
    });
    json!({
        "state": need.state,
        "local_copy": source.as_deref().map(Path::to_string_lossy),
        "download_file": download.map(|(file, _)| file),
        "download_bytes": download.map_or(0, |(_, bytes)| bytes),
    })
}

fn report(plan: &SetupPlan, model_dir: Option<&Path>) {
    let ready = plan.whisper_installed.as_ref();
    let mut models = serde_json::Map::new();
    models.insert("whisper".into(), model(&plan.whisper, None));
    let mut people_models = serde_json::Map::new();
    for (asset, need) in PACK_ASSETS.iter().zip(&plan.people) {
        people_models.insert(asset.filename.into(), need.state.into());
        models.insert(asset.filename.into(), model(need, Some(asset.filename)));
    }
    println!(
        "{}",
        json!({
            "whisper": plan.whisper.state,
            "whisper_origin": ready.map(|(origin, _)| origin.as_str()),
            "whisper_dir": ready.map(|(_, path)| path.to_string_lossy()),
            "people": plan.people_state,
            "people_models": people_models,
            "model_dir": model_dir.map(Path::to_string_lossy).unwrap_or_default(),
            "models": models,
            "download_bytes": plan.download_bytes(),
        })
    );
}

fn setup(source: Option<&Path>, approved_downloads: Option<&[&str]>) -> Result<(), String> {
    // Use the existing Whisper import path walk, retaining its handle across
    // every member read (including the optional ZIP). No import contacts a share.
    let selected = source
        .map(|folder| {
            let path = std::path::absolute(folder).map_err(|err| err.to_string())?;
            crate::local_batch::hold_model_source(&path).map_err(|err| format!(
            "Cannot open {}: {err}. Copy the pack into an ordinary local folder and try again.",
            folder.display()
        ))
        })
        .transpose()?;
    let source = selected.as_ref().map(|(_, path)| path.as_path());
    let model_dir = voice_models::pack_dir()?;
    let whisper_dir = model_pack::setup_models(&model_dir, source, approved_downloads)?;
    report(&SetupPlan::installed(whisper_dir), Some(&model_dir));
    Ok(())
}

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let command = args.next().ok_or(USAGE)?;
    if (command == "--help" || command == "-h") && args.next().is_none() {
        help();
        return Ok(());
    }
    let source = match command.to_str() {
        Some("status") if args.next().is_none() => {
            report(
                &SetupPlan::discover(false),
                voice_models::pack_dir().ok().as_deref(),
            );
            return Ok(());
        }
        Some("install") => None,
        Some("import") => Some(PathBuf::from(
            args.next().filter(|arg| !arg.is_empty()).ok_or(USAGE)?,
        )),
        _ => return Err(USAGE.into()),
    };
    let mut confirm = args.next();
    let downloads = if source.is_none() && confirm.as_deref() == Some(OsStr::new("--downloads")) {
        let value = args
            .next()
            .and_then(|v| v.into_string().ok())
            .ok_or(USAGE)?;
        confirm = args.next();
        Some(value)
    } else {
        None
    };
    if confirm.as_deref() != Some(OsStr::new("--confirmed")) || args.next().is_some() {
        return Err(format!(
            "Model setup requires explicit confirmation, with exactly the arguments shown.\n{USAGE}"
        ));
    }
    let downloads = downloads
        .as_deref()
        .map(|value| {
            if value == "none" {
                return Ok(Vec::new());
            }
            let names: Vec<_> = value.split(',').collect();
            if names
                .iter()
                .any(|name| !model_pack::DOWNLOADS.iter().any(|(file, _)| name == file))
            {
                return Err(format!("Unknown model filename for --downloads.\n{USAGE}"));
            }
            Ok(names)
        })
        .transpose()?;
    setup(source.as_deref(), downloads.as_deref())
}
