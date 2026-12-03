mod attribution;
mod batch_queue;
mod catchup;
mod chunks;
mod control;
mod guided;
mod jobs;
mod live;
mod local_asr;
mod local_batch;
mod local_setup;
mod model_pack;
mod people_clip;
mod review;
mod transport;
mod video;

use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::PathBuf;

const HELP: &str =
    "Usage: transcribe --base-url URL --model MODEL --output-dir DIR [options] FILE...
       transcribe --guided -- FILE...

Guided mode loads transcription.json beside the executable when present.
Video files use native audio extraction and upload only WAV audio.

Local transcription commands:
  control GROUP ACTION --json [--input -]  Send a noninteractive JSON request
  mcp                                   Serve local tools on redirected stdio
  local-setup          Check, install, or import the pinned local model packs

Live and queued transcription commands:
  live                 Process a confirmed live audio pipe
  recover-live         List, publish, or discard a recoverable transcript
  archive-live INDEX   Import a finished .segments.jsonl into the local archive, without ASR
  library-catchup      Bring earlier recordings and transcripts into the library
  refine-live          Review a finalized live transcript with optional saved audio
  batch-queue          Inspect or control submitted file batches

Speaker and memory commands (use COMMAND --help for details):
  prepare-session      Create a local session manifest with guided prompts
  attribute            Analyze selected finished recordings and transcripts
  people-clip          Play an explicitly selected local People example
  review-session       Inspect a session or apply a review decision
  export-memory        Preview or approve a local memory export
  import-memory        Apply an exported batch to a local reference importer

Options:
  --api-key-env NAME   Read the bearer token from this environment variable
  --language CODE      Request a language supported by the endpoint
  --max-file-mib N     Maximum size per upload in MiB (default 25)
  --allow-http         Permit HTTP for a remote endpoint
  --timestamps         Request verbose_json from the endpoint
  --provider-profile openai-diarized-v1
                       Request diarized_json from a capable endpoint and model
                       Use this option without --timestamps
  --retry-unknown      Explicitly retry requests with unknown completion
  --review PATH        Create an HTML review of the selected transcripts
  --same-session       Treat selected sources as one recording timeline
  --allow-duplicate-sources  Include a combined track and its separate tracks
  --chunk-long         Split oversized audio files into WAV parts using FFmpeg
  --version            Show the installed worker version
  --help               Show this help
";

fn main() {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.len() == 1 && args.peek().is_some_and(|arg| arg == "--version") {
        println!("transcribe {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.next_if(|arg| arg == "control").is_some() {
        std::process::exit(control::cli(args));
    }
    if args.next_if(|arg| arg == "mcp").is_some() {
        std::process::exit(control::serve_mcp(args));
    }
    if args.next_if(|arg| arg == "--local-job").is_some() {
        let job = args.next();
        let result = job
            .as_deref()
            .and_then(std::ffi::OsStr::to_str)
            .filter(|_| args.next().is_none())
            .ok_or_else(|| "Supply one local job ID.".to_owned())
            .and_then(local_batch::run_job);
        if result.is_err() {
            std::process::exit(1);
        }
        return;
    }
    let guided = args.next_if(|arg| arg == "--guided").is_some();
    let result = if guided {
        guided::run(args)
    } else if args.next_if(|arg| arg == "live").is_some() {
        live::run(args)
    } else if args.next_if(|arg| arg == "recover-live").is_some() {
        live::cache::recover_cli(args)
    } else if args.next_if(|arg| arg == "archive-live").is_some() {
        attribution::archive_cli(args)
    } else if args
        .next_if(|arg| arg == audio_capture::catchup::COMMAND)
        .is_some()
    {
        std::process::exit(catchup::cli(args))
    } else if args.next_if(|arg| arg == "batch-queue").is_some() {
        batch_queue::run(args)
    } else if args.next_if(|arg| arg == "local-setup").is_some() {
        local_setup::run(args)
    } else if args.next_if(|arg| arg == "people-clip").is_some() {
        people_clip::run(args)
    } else if let Some(command) = args
        .peek()
        .and_then(|arg| arg.to_str())
        .and_then(attribution::cli::Command::from_name)
    {
        args.next();
        attribution::cli::run(command, args)
    } else {
        run(args)
    };
    if let Err(error) = &result {
        eprintln!("{error}");
    }
    if guided && io::stdin().is_terminal() && io::stdout().is_terminal() {
        println!("Press Enter to close.");
        let _ = guided::read_answer(&mut io::stdin().lock());
    }
    if result.is_err() {
        std::process::exit(1);
    }
}

fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let mut options = jobs::Options::default();
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            print!("{HELP}");
            return Ok(());
        }
        if arg == "--allow-http" {
            options.allow_http = true;
        } else if arg == "--retry-unknown" {
            options.retry_unknown = true;
        } else if arg == "--timestamps" {
            options.timestamps = true;
        } else if arg == "--same-session" {
            options.same_session = true;
        } else if arg == "--allow-duplicate-sources" {
            options.allow_duplicate_sources = true;
        } else if arg == "--chunk-long" {
            options.chunk_long = true;
        } else if arg == "--" {
            options.files.extend(args.map(PathBuf::from));
            break;
        } else if arg.to_string_lossy().starts_with("--") {
            let value = args
                .next()
                .ok_or_else(|| format!("Missing value for {}", arg.to_string_lossy()))?;
            match arg.to_str() {
                Some("--base-url") => options.base_url = value.to_string_lossy().into_owned(),
                Some("--model") => options.model = value.to_string_lossy().into_owned(),
                Some("--output-dir") => options.output_dir = PathBuf::from(value),
                Some("--review") => options.review = Some(PathBuf::from(value)),
                Some("--provider-profile") => {
                    options.provider_profile = Some(
                        value
                            .to_str()
                            .ok_or("The provider profile must be valid Unicode")?
                            .parse::<transport::ProviderProfile>()?,
                    );
                }
                Some("--api-key-env") => {
                    options.key_env = Some(value.to_string_lossy().into_owned())
                }
                Some("--language") => options.language = Some(value.to_string_lossy().into_owned()),
                Some("--max-file-mib") => {
                    options.max_file_mib = value
                        .to_str()
                        .and_then(|v| v.parse::<u64>().ok())
                        .filter(|v| (1..=1024).contains(v))
                        .ok_or("--max-file-mib must be an integer from 1 to 1024")?;
                }
                _ => return Err(format!("Unknown option {}", arg.to_string_lossy())),
            }
        } else {
            options.files.push(PathBuf::from(arg));
        }
    }
    if options.base_url.is_empty()
        || options.model.is_empty()
        || options.output_dir.as_os_str().is_empty()
        || options.files.is_empty()
    {
        return Err(format!(
            "A base URL, model, output directory and at least one file are required.\n{HELP}"
        ));
    }
    jobs::run(options)
}
