//! Measure and compare speech engines on one audio file.

use audio_capture::speech::{SpeechEngine, WorkerSpeechEngine};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let audio = PathBuf::from(args.next().ok_or("usage: speech_bench <audio> [--engine native|worker] [--model-dir DIR] [--worker EXE] [--base-url URL] [--model NAME] [--threads N]")?);
    let mut engine_name = "native".to_string();
    let mut model_dir = None;
    let mut worker = PathBuf::from("transcribe.exe");
    let mut base_url = "http://127.0.0.1:8080/v1".to_string();
    let mut model = "whisper-1".to_string();
    let mut threads = 4;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--engine" => engine_name = args.next().ok_or("missing engine")?,
            "--model-dir" => {
                model_dir = Some(PathBuf::from(args.next().ok_or("missing model dir")?))
            }
            "--worker" => worker = PathBuf::from(args.next().ok_or("missing worker")?),
            "--base-url" => base_url = args.next().ok_or("missing base URL")?,
            "--model" => model = args.next().ok_or("missing model")?,
            "--threads" => {
                threads = args
                    .next()
                    .ok_or("missing threads")?
                    .parse()
                    .map_err(|_| "invalid threads")?
            }
            value => return Err(format!("unknown option: {value}")),
        }
    }
    let model_bytes = model_dir.as_deref().map(model_size).unwrap_or(0);
    let engine: Box<dyn SpeechEngine> = match engine_name.as_str() {
        "worker" => Box::new(WorkerSpeechEngine::new(worker, base_url, model, None)),
        "native" | "sherpa" => {
            let model_dir = model_dir.ok_or("--model-dir is required for native speech")?;
            native_engine(model_dir, threads)?
        }
        value => return Err(format!("unknown engine: {value}")),
    };
    let output = std::env::temp_dir().join(format!("speech-bench-{}", std::process::id()));
    let started = Instant::now();
    let result = engine
        .transcribe(&audio, &output)
        .map_err(|error| error.to_string())?;
    let elapsed = started.elapsed().as_millis();
    println!(
        "engine={} audio={} model_bytes={} elapsed_ms={} segments={} words={}",
        engine.name(),
        audio.display(),
        model_bytes,
        elapsed,
        result.segments.len(),
        result.words.len()
    );
    for segment in &result.segments {
        println!("{}..{}\t{}", segment.start_ms, segment.end_ms, segment.text);
    }
    for word in &result.words {
        println!("word {}..{}\t{}", word.start_ms, word.end_ms, word.text);
    }
    let _ = fs::remove_dir_all(output);
    Ok(())
}

#[cfg(feature = "native-speech")]
fn native_engine(model_dir: PathBuf, threads: i32) -> Result<Box<dyn SpeechEngine>, String> {
    audio_capture::speech::native_engine(model_dir, threads).map_err(|error| error.to_string())
}

#[cfg(not(feature = "native-speech"))]
fn native_engine(_model_dir: PathBuf, _threads: i32) -> Result<Box<dyn SpeechEngine>, String> {
    Err("speech_bench was built without the native-speech feature".into())
}

fn model_size(path: &Path) -> u64 {
    fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.metadata().ok().map(|meta| meta.len()))
                .sum()
        })
        .unwrap_or(0)
}
