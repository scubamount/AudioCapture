//! Speech-engine boundary for archive transcription.
//!
//! The existing `transcribe.exe` worker is the default engine. A native
//! sherpa-onnx adapter is available behind the `native-speech` feature.

use crate::archive::parse_transcript_json;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechSegment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechWord {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechResult {
    pub segments: Vec<SpeechSegment>,
    pub words: Vec<SpeechWord>,
}

impl SpeechResult {
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechError {
    Io(String),
    Worker(String),
    Empty,
    Unavailable(String),
}

impl fmt::Display for SpeechError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "{message}"),
            Self::Worker(message) => write!(formatter, "transcribe failed: {message}"),
            Self::Empty => write!(formatter, "transcribe produced no transcript text"),
            Self::Unavailable(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for SpeechError {}

pub trait SpeechEngine: Send + Sync {
    fn name(&self) -> &'static str;
    fn transcribe(&self, audio: &Path, output_dir: &Path) -> Result<SpeechResult, SpeechError>;
}

#[derive(Debug, Clone)]
pub struct WorkerSpeechEngine {
    pub worker: PathBuf,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub allow_http: bool,
}

impl WorkerSpeechEngine {
    pub fn new(
        worker: PathBuf,
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key_env: Option<String>,
    ) -> Self {
        let base_url = base_url.into();
        let allow_http = base_url.starts_with("http://");
        Self {
            worker,
            base_url,
            model: model.into(),
            api_key_env,
            allow_http,
        }
    }
}

impl SpeechEngine for WorkerSpeechEngine {
    fn name(&self) -> &'static str {
        "worker"
    }

    fn transcribe(&self, audio: &Path, output_dir: &Path) -> Result<SpeechResult, SpeechError> {
        fs::create_dir_all(output_dir).map_err(|error| SpeechError::Io(error.to_string()))?;
        let mut command = Command::new(&self.worker);
        command
            .arg("--base-url")
            .arg(&self.base_url)
            .arg("--model")
            .arg(&self.model)
            .arg("--output-dir")
            .arg(output_dir)
            .arg("--timestamps");
        if let Some(name) = self.api_key_env.as_deref().filter(|name| !name.is_empty()) {
            command.arg("--api-key-env").arg(name);
        }
        if self.allow_http {
            command.arg("--allow-http");
        }
        command.arg(audio);
        let output = command.output().map_err(|error| {
            SpeechError::Io(format!("cannot run {}: {error}", self.worker.display()))
        })?;
        if !output.status.success() {
            return Err(SpeechError::Worker(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        let mut segments = Vec::new();
        let entries =
            fs::read_dir(output_dir).map_err(|error| SpeechError::Io(error.to_string()))?;
        for entry in entries {
            let entry = entry.map_err(|error| SpeechError::Io(error.to_string()))?;
            if entry.path().extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let text = fs::read_to_string(entry.path())
                .map_err(|error| SpeechError::Io(error.to_string()))?;
            if let Some(parsed) = parse_transcript_json(&text) {
                segments.extend(
                    parsed
                        .into_iter()
                        .map(|(start_ms, end_ms, text)| SpeechSegment {
                            start_ms,
                            end_ms,
                            text,
                        }),
                );
            }
        }
        if segments.is_empty() {
            return Err(SpeechError::Empty);
        }
        segments.sort_by_key(|segment| segment.start_ms);
        Ok(SpeechResult {
            segments,
            words: Vec::new(),
        })
    }
}

/// Select the engine named by `AUDIO_CAPTURE_SPEECH_ENGINE`.
///
/// `worker` is the default. `native` requires the `native-speech` feature and
/// a native model directory in `AUDIO_CAPTURE_SPEECH_MODEL`.
pub fn engine_from_env(
    worker: WorkerSpeechEngine,
    native_threads: i32,
) -> Result<Box<dyn SpeechEngine>, SpeechError> {
    match std::env::var("AUDIO_CAPTURE_SPEECH_ENGINE").as_deref() {
        Ok("native") | Ok("sherpa") => native_from_env(native_threads),
        _ => Ok(Box::new(worker)),
    }
}

#[cfg(feature = "native-speech")]
pub fn native_engine(
    model_dir: PathBuf,
    threads: i32,
) -> Result<Box<dyn SpeechEngine>, SpeechError> {
    Ok(Box::new(native::SherpaWhisperEngine::new(
        model_dir, threads,
    )))
}

#[cfg(feature = "native-speech")]
fn native_from_env(threads: i32) -> Result<Box<dyn SpeechEngine>, SpeechError> {
    let model_dir = std::env::var_os("AUDIO_CAPTURE_SPEECH_MODEL")
        .map(PathBuf::from)
        .ok_or_else(|| {
            SpeechError::Unavailable(
                "AUDIO_CAPTURE_SPEECH_MODEL is required for native speech".into(),
            )
        })?;
    native_engine(model_dir, threads)
}

#[cfg(not(feature = "native-speech"))]
fn native_from_env(_threads: i32) -> Result<Box<dyn SpeechEngine>, SpeechError> {
    Err(SpeechError::Unavailable(
        "native speech was requested but this build has no native-speech feature".into(),
    ))
}

#[cfg(feature = "native-speech")]
mod native {
    use super::{SpeechEngine, SpeechError, SpeechResult, SpeechSegment, SpeechWord};
    use sherpa_onnx::{
        OfflineRecognizer, OfflineRecognizerConfig, OfflineWhisperModelConfig, Wave,
    };
    use std::path::{Path, PathBuf};

    pub struct SherpaWhisperEngine {
        model_dir: PathBuf,
        threads: i32,
    }

    impl SherpaWhisperEngine {
        pub fn new(model_dir: PathBuf, threads: i32) -> Self {
            Self {
                model_dir,
                threads: threads.max(1),
            }
        }

        fn file(&self, name: &str) -> String {
            self.model_dir.join(name).to_string_lossy().to_string()
        }
    }

    impl SpeechEngine for SherpaWhisperEngine {
        fn name(&self) -> &'static str {
            "native"
        }

        fn transcribe(
            &self,
            audio: &Path,
            _output_dir: &Path,
        ) -> Result<SpeechResult, SpeechError> {
            let wave = Wave::read(&audio.to_string_lossy()).ok_or_else(|| {
                SpeechError::Io(format!("cannot read WAV audio: {}", audio.display()))
            })?;
            let mut config = OfflineRecognizerConfig::default();
            config.model_config.whisper = OfflineWhisperModelConfig {
                encoder: Some(self.file("encoder.onnx")),
                decoder: Some(self.file("decoder.onnx")),
                language: Some("en".into()),
                task: Some("transcribe".into()),
                tail_paddings: 0,
                enable_token_timestamps: true,
                enable_segment_timestamps: true,
            };
            config.model_config.tokens = Some(self.file("tokens.txt"));
            config.model_config.num_threads = self.threads;
            let recognizer = OfflineRecognizer::create(&config).ok_or_else(|| {
                SpeechError::Unavailable("cannot create sherpa recognizer".into())
            })?;
            let stream = recognizer.create_stream();
            stream.accept_waveform(wave.sample_rate(), wave.samples());
            recognizer.decode(&stream);
            let result = stream
                .get_result()
                .ok_or_else(|| SpeechError::Unavailable("sherpa returned no result".into()))?;
            if result.text.trim().is_empty() {
                return Err(SpeechError::Empty);
            }
            let mut words = Vec::new();
            if let Some(timestamps) = result.timestamps.as_ref() {
                let mut cursor = 0.0_f32;
                for (index, timestamp) in timestamps.iter().enumerate() {
                    let duration = result
                        .durations
                        .as_ref()
                        .and_then(|values| values.get(index))
                        .copied()
                        .unwrap_or(0.0);
                    let text = result.tokens.get(index).cloned().unwrap_or_default();
                    if text.trim().is_empty() {
                        continue;
                    }
                    words.push(SpeechWord {
                        start_ms: (timestamp.max(0.0) * 1000.0).round() as i64,
                        end_ms: ((timestamp + duration).max(0.0) * 1000.0).round() as i64,
                        text,
                    });
                    cursor = timestamp + duration;
                }
                if words.is_empty() {
                    words.push(SpeechWord {
                        start_ms: 0,
                        end_ms: (cursor * 1000.0).round() as i64,
                        text: result.text.clone(),
                    });
                }
            }
            let start_ms = words.first().map(|word| word.start_ms).unwrap_or(0);
            let end_ms = words.last().map(|word| word.end_ms).unwrap_or(0);
            Ok(SpeechResult {
                segments: vec![SpeechSegment {
                    start_ms,
                    end_ms,
                    text: result.text,
                }],
                words,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_engine_defaults_to_http_permission() {
        let engine = WorkerSpeechEngine::new(
            PathBuf::from("transcribe.exe"),
            "http://127.0.0.1:1",
            "model",
            None,
        );
        assert!(engine.allow_http);
        assert_eq!(engine.name(), "worker");
    }

    #[test]
    fn speech_result_reports_empty() {
        assert!(
            SpeechResult {
                segments: Vec::new(),
                words: Vec::new()
            }
            .is_empty()
        );
    }

    #[cfg(windows)]
    #[test]
    fn worker_failure_is_reported() {
        let worker = PathBuf::from(r"C:\Windows\System32\where.exe");
        let engine = WorkerSpeechEngine::new(worker, "http://127.0.0.1:1", "model", None);
        let folder = std::env::temp_dir().join(format!(
            "capture-speech-failure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&folder).unwrap();
        let audio = folder.join("clip.wav");
        fs::write(&audio, b"not audio").unwrap();
        let error = engine.transcribe(&audio, &folder.join("out")).unwrap_err();
        assert!(matches!(error, SpeechError::Worker(_)));
        let _ = fs::remove_dir_all(folder);
    }
}
