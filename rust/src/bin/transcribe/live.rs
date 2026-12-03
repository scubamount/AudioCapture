//! Near-live transcription for an explicitly approved capture interval.
pub(crate) mod cache;
mod hypothesis;
mod ingest;
mod people;
pub(crate) use people::analyze_voice_pcm;
mod recognize;
mod speakers;

use crate::{batch_queue, jobs, model_pack, transport};
use audio_capture::live_wire::{Frame, MAX_LIVE_SOURCES, QUALIFIED_LIVE_GATE, read_frame};
use hypothesis::{Hypotheses, Key};
use ingest::{Content, Piece, Source};
use people::LibraryCapture;
use recognize::{Audio, EndpointRecognizer, Request, Service};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, BufReader, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const BACKLOG: usize = 24;
const DRAIN: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(25);

fn status(state: &str, message: &str, path: Option<&Path>, preview: Option<&str>) {
    status_revision(state, message, path, preview, None);
}

enum Revision<'a> {
    Hypothesis(Key, &'a str),
    Resolved(Key),
}

fn status_revision(
    state: &str,
    message: &str,
    path: Option<&Path>,
    preview: Option<&str>,
    revision: Option<Revision<'_>>,
) {
    let mut line = serde_json::json!({"state":state,"message":message});
    if let Some(p) = path {
        line["path"] = serde_json::json!(p.to_string_lossy())
    }
    if let Some(t) = preview {
        line["preview"] = serde_json::json!(t.chars().take(512).collect::<String>())
    }
    match revision {
        Some(Revision::Hypothesis(key, text)) => {
            line["hypothesis"] =
                serde_json::json!({"source":key.source,"first":key.first,"text":text});
        }
        Some(Revision::Resolved(key)) => line["resolved_hypothesis"] = serde_json::json!(key),
        None => {}
    }
    emit_status(&line);
}

fn emit_status(line: &serde_json::Value) {
    let mut out = io::stdout().lock();
    if serde_json::to_writer(&mut out, line).is_ok() {
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

struct Options {
    local: bool,
    endpoint: String,
    model: String,
    output: PathBuf,
    archive: Option<PathBuf>,
    archive_id: Option<String>,
    remember_people: bool,
    key_env: Option<String>,
    language: Option<String>,
    sources: Vec<String>,
    session: Option<String>,
    interval: Option<String>,
    cancel: Option<String>,
    gated: bool,
    timestamps: bool,
    provider: Option<transport::ProviderProfile>,
    speaker_config: Option<PathBuf>,
    evaluate_speakers: bool,
}

impl Options {
    fn validate_start(
        &self,
        session: &str,
        interval: &str,
        sources: &[String],
    ) -> Result<(), String> {
        if self.sources.as_slice() != sources
            || self.session.as_deref().is_some_and(|s| s != session)
            || self.interval.as_deref().is_some_and(|s| s != interval)
            || self.cancel.as_deref().is_some_and(|s| s != interval)
        {
            return Err("Live stream differs from confirmed scope".into());
        }
        Ok(())
    }
}

fn options(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let mut o = Options {
        local: false,
        endpoint: String::new(),
        model: String::new(),
        output: PathBuf::new(),
        archive: None,
        archive_id: None,
        remember_people: false,
        key_env: None,
        language: None,
        sources: Vec::new(),
        session: None,
        interval: None,
        cancel: None,
        gated: false,
        timestamps: false,
        provider: None,
        speaker_config: None,
        evaluate_speakers: false,
    };
    let (mut confirmed, mut evaluate_gate) = (false, false);
    while let Some(arg) = args.next() {
        let arg = arg.to_str().ok_or("Invalid live option")?;
        match arg {
            "--local" => o.local = true,
            "--confirmed" => confirmed = true,
            "--evaluate-gate" => evaluate_gate = true,
            "--speech-gate" => o.gated = true,
            "--timestamps" => o.timestamps = true,
            "--provider-profile" => {
                let name = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .ok_or("Missing provider profile")?;
                o.provider = Some(name.parse()?);
            }
            "--evaluate-speakers" => o.evaluate_speakers = true,
            "--output-dir" => o.output = args.next().ok_or("Missing output folder")?.into(),
            "--archive-to" => {
                let path = PathBuf::from(args.next().ok_or("Missing library archive path")?);
                if !path.is_absolute() || o.archive.is_some() {
                    return Err(
                        "--archive-to requires one absolute path to an initialized library".into(),
                    );
                }
                o.archive = Some(path);
            }
            "--archive-id" => {
                if o.archive_id.is_some() {
                    return Err("Specify only one --archive-id".into());
                }
                o.archive_id = Some(crate::attribution::parse_archive_id(args.next())?);
            }
            "--remember-people" => o.remember_people = true,
            "--speaker-config" => {
                o.speaker_config = Some(args.next().ok_or("Missing speaker configuration")?.into())
            }
            "--base-url" | "--model" | "--source" | "--api-key-env" | "--language"
            | "--session-id" | "--interval-id" | "--cancel-event-id" => {
                let value = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .ok_or_else(|| format!("Missing value for {arg}"))?;
                if value.is_empty() || value.chars().any(char::is_control) || value.len() > 4096 {
                    return Err(format!("Invalid value for {arg}"));
                }
                match arg {
                    "--base-url" => o.endpoint = value,
                    "--model" => o.model = value,
                    "--api-key-env" => o.key_env = Some(value),
                    "--language" => o.language = Some(value),
                    "--session-id" => o.session = Some(value),
                    "--interval-id" => o.interval = Some(value),
                    "--cancel-event-id" => o.cancel = Some(value),
                    "--source" => {
                        if value.len() > 256
                            || o.sources.len() >= MAX_LIVE_SOURCES
                            || o.sources.contains(&value)
                        {
                            return Err(
                                "Live sources must have distinct labels (up to 16 sources)".into(),
                            );
                        }
                        o.sources.push(value)
                    }
                    _ => unreachable!(),
                }
            }
            _ => return Err(format!("Unknown live option {arg}")),
        }
    }
    if o.archive_id.is_some() && o.archive.is_none() {
        return Err("--archive-id requires --archive-to".into());
    }
    if o.remember_people && (o.archive.is_none() || !confirmed) {
        return Err(
            "--remember-people requires --confirmed and --archive-to with an initialized library"
                .into(),
        );
    }
    if o.local {
        if !o.endpoint.is_empty()
            || !o.model.is_empty()
            || o.key_env.is_some()
            || o.language.is_some()
            || o.provider.is_some()
        {
            return Err("--local cannot be combined with endpoint options".into());
        }
        if !confirmed || o.sources.is_empty() || o.output.as_os_str().is_empty() {
            return Err(
                "Local live transcription requires confirmed sources and an output folder".into(),
            );
        }
    } else if !confirmed
        || o.sources.is_empty()
        || o.output.as_os_str().is_empty()
        || o.model.is_empty()
        || o.endpoint.is_empty()
    {
        return Err(
            "Live transcription requires confirmed sources, endpoint, model, and output folder"
                .into(),
        );
    }
    if o.timestamps && o.provider.is_some() {
        return Err("Choose timestamps or a provider profile".into());
    }
    if (evaluate_gate && !o.gated) || (o.gated && !QUALIFIED_LIVE_GATE && !evaluate_gate) {
        return Err("Live speech gating requires the explicit evaluation profile".into());
    }
    if o.evaluate_speakers && o.speaker_config.is_none() {
        return Err("Speaker evaluation requires a local speaker configuration".into());
    }
    // Whisper already recovers supported source-local segment bounds. Keep
    // those bounds in a People interval's final index; there is no need for
    // the operator to enable a separate display option. Never change the
    // request format sent to an explicitly selected server.
    o.timestamps |= o.local && o.remember_people;
    Ok(o)
}

pub(crate) fn run(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let result = run_interval(args);
    if let Err(e) = &result {
        status("error", e, None, None)
    }
    result
}

struct CancelEvent(OwnedHandle);
impl CancelEvent {
    fn open(id: &str) -> Result<Self, String> {
        if id.len() > 128
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return Err("Invalid cancel event ID".into());
        }
        use windows_sys::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
        let name: Vec<_> = format!(r"Local\AudioCapture.Live.Cancel.{id}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let h = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if h.is_null() {
            Err(format!(
                "Cannot open live cancel event: {}",
                io::Error::last_os_error()
            ))
        } else {
            Ok(Self(unsafe { OwnedHandle::from_raw_handle(h) }))
        }
    }
    fn signaled(&self) -> bool {
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(self.0.as_raw_handle(), 0)
                == windows_sys::Win32::Foundation::WAIT_OBJECT_0
        }
    }
}

fn run_interval(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let mut opt = options(args)?;
    let dest = (!opt.local)
        .then(|| transport::endpoint(&opt.endpoint, false))
        .transpose()?;
    let cancel = opt
        .cancel
        .as_deref()
        .map(CancelEvent::open)
        .transpose()?
        .map(Arc::new);
    let is_cancelled = || cancel.as_deref().is_some_and(CancelEvent::signaled);
    if is_cancelled() {
        status("cancelled", "Live start cancelled", None, None);
        return Ok(());
    }
    // A changed/missing GUI-bound library invalidates this Start, not just
    // a later write. Keep the exact connection until the approved interval
    // ends; checking a path here and reopening it after Ready would race.
    let admission = opt
        .archive
        .take()
        .map(|path| people::ArchiveAdmission::bind(path, opt.archive_id.take()))
        .transpose()?;
    let (service, canonical, model, _lease) = if let Some(dest) = dest {
        let canonical = transport::canonical_key(&dest);
        let key = opt
            .key_env
            .as_ref()
            .map(|name| {
                std::env::var(name)
                    .map_err(|_| "Configured bearer token is unavailable".to_string())
            })
            .transpose()?;
        if key
            .as_ref()
            .is_some_and(|s| s.is_empty() || !s.bytes().all(|c| (0x21..=0x7e).contains(&c)))
        {
            return Err("Configured bearer token is invalid".into());
        }
        let Some(lease) = batch_queue::reserve_live(
            &canonical,
            || status("waiting", "Waiting for batch request", None, None),
            is_cancelled,
        )?
        else {
            status(
                "cancelled",
                "Live start cancelled before admission",
                None,
                None,
            );
            return Ok(());
        };
        let service = Service::endpoint(EndpointRecognizer {
            endpoint: dest,
            model: opt.model.clone(),
            key,
            language: opt.language.clone(),
            timestamps: opt.timestamps,
            provider: opt.provider,
            cancel: cancel.clone(),
        })?;
        (service, canonical, opt.model.as_str(), Some(lease))
    } else {
        if is_cancelled() {
            status("cancelled", "Live start cancelled", None, None);
            return Ok(());
        }
        let service = Service::local(opt.timestamps, cancel.clone())?;
        if is_cancelled() {
            status("cancelled", "Live start cancelled", None, None);
            return Ok(());
        }
        (
            service,
            "local-whisper-pcm16k-mono-box3-v1".into(),
            model_pack::REVISION,
            None,
        )
    };
    status("ready", "Ready for confirmed sources", None, None);
    let mut input = BufReader::new(io::stdin());
    let Some(first_frame) = read_frame(&mut input).map_err(|e| e.to_string())? else {
        status("cancelled", "Live start cancelled", None, None);
        return Ok(());
    };
    let Frame::Start {
        session,
        interval,
        first,
        sources,
    } = first_frame
    else {
        return Err("Expected live start metadata".into());
    };
    opt.validate_start(&session, &interval, &sources)?;
    let file =
        cache::LiveCache::create_with_sources(&session, &interval, &opt.output, first, &sources)?;
    status(
        "active",
        "Transcribing selected sources",
        Some(&file.partial_path()),
        None,
    );
    let setting_key = jobs::digest(
        serde_json::to_vec(&(
            1,
            &session,
            &interval,
            &canonical,
            model,
            &opt.language,
            opt.gated,
            opt.timestamps,
            opt.provider,
            if opt.gated {
                "pcm48k-mono-4s-zero-core-pre160-post240-v1"
            } else {
                "pcm48k-mono-4s"
            },
        ))
        .map_err(|e| e.to_string())?
        .as_slice(),
    )?;

    let (events, rx) = mpsc::sync_channel(8);
    std::thread::Builder::new()
        .name("live-input".into())
        .spawn(move || {
            loop {
                let message = read_frame(&mut input).map_err(|e| e.to_string());
                let finished =
                    !matches!(&message,Ok(Some(frame)) if !matches!(frame,Frame::End{..}));
                if events.send(message).is_err() || finished {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let library = admission.map(|archive| {
        LibraryCapture::start(
            archive,
            &session,
            &interval,
            first,
            &sources,
            opt.remember_people,
        )
    });
    let mut engine = Engine::new(
        sources,
        first,
        opt.gated,
        file,
        service,
        setting_key,
        opt.speaker_config,
        opt.evaluate_speakers,
        opt.provider.is_some(),
        opt.timestamps || opt.provider.is_some(),
        library,
    );
    let outcome = drive(&mut engine, first, rx, is_cancelled);
    if outcome.is_err() {
        engine.withdraw_hypotheses("First pass withdrawn; transcription stopped");
    }
    outcome
}

fn drive(
    engine: &mut Engine,
    first: u64,
    rx: mpsc::Receiver<Result<Option<Frame>, String>>,
    is_cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    let mut drain: Option<(u64, Instant)> = None;
    let mut extra = Vec::new();
    loop {
        let cancelled = is_cancelled();
        let expired = drain.is_some_and(|(_, at)| Instant::now() >= at);
        if cancelled || expired {
            engine.abandon(if cancelled {
                "cancelled during finalization"
            } else {
                "live drain deadline expired"
            })?;
            if let Some((end, _)) = drain {
                return engine.publish(end);
            }
            // A cancellation event can beat the input pipe's End. Continue consuming only
            // coverage until the controller's cutoff arrives; do not dispatch recognition.
        }
        let activity = if drain.is_some() { "saving" } else { "active" };
        engine.receive_reply(activity)?;
        engine.poll_speakers(activity)?;
        if let Some(library) = &mut engine.library
            && let Some(message) = library.take_warning(&engine.labels)
        {
            status(activity, &message, None, None);
        }
        engine.dispatch(drain.map(|(_, at)| at))?;
        if let Some((end, _)) = drain {
            if engine.finished() {
                return engine.publish(end);
            }
            std::thread::sleep(TICK);
            continue;
        }
        // Ingest every already-available frame (especially Gap/End) before
        // publishing or starting a first pass. Do not starve durable dispatch.
        let message = match rx.try_recv() {
            Ok(m) => m,
            Err(mpsc::TryRecvError::Disconnected) => Ok(None),
            Err(mpsc::TryRecvError::Empty) => {
                if !is_cancelled() {
                    engine.pump_speculation();
                }
                match rx.recv_timeout(TICK) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
                }
            }
        };
        let seal = match message {
            Ok(Some(Frame::Audio { source, first, pcm })) => {
                let idx = source as usize;
                let track = engine.tracks.get(idx).ok_or("Unconfirmed live source")?;
                let skip = track.next.saturating_sub(first).min(pcm.len() as u64) as usize;
                if !engine.no_more_requests && skip < pcm.len() {
                    engine.feed_speaker(idx, first + skip as u64, &pcm[skip..]);
                }
                engine.tracks[idx].audio(first, &pcm, &mut extra)?;
                if let Some(library) = &mut engine.library {
                    library.advance(idx, engine.tracks[idx].next);
                }
                None
            }
            Ok(Some(Frame::Gap {
                source,
                first,
                end,
                reason,
            })) => {
                let idx = source as usize;
                engine
                    .tracks
                    .get_mut(idx)
                    .ok_or("Unconfirmed live gap source")?
                    .gap(first, end, reason.as_str(), &mut extra);
                if let Some(library) = &mut engine.library {
                    library.advance(idx, engine.tracks[idx].next);
                }
                None
            }
            Ok(Some(Frame::Timing { source, frame })) => {
                let label = engine
                    .labels
                    .get(source as usize)
                    .ok_or("Unconfirmed live source")?;
                engine.file.timing(label, frame)?;
                if let Some(library) = &mut engine.library {
                    library.timing(source as usize, frame);
                }
                None
            }
            Ok(Some(Frame::Speakers { enabled, frame })) => {
                engine.toggle_speakers(enabled, frame);
                None
            }
            Ok(Some(Frame::Recording { id, start, end })) => {
                engine.file.recording(&id, start, end)?;
                None
            }
            Ok(Some(Frame::End { end })) => Some((end, true)),
            Ok(Some(Frame::Start { .. })) => return Err("Duplicate live start".into()),
            Ok(None) | Err(_) => {
                engine.incomplete = true;
                status(
                    "saving",
                    "Input ended before a verified cutoff",
                    Some(&engine.file.partial_path()),
                    None,
                );
                Some((
                    engine.tracks.iter().map(|s| s.next).max().unwrap_or(first),
                    false,
                ))
            }
        };
        if let Some((end, verified)) = seal {
            engine.interrupt_speculation();
            if end < first || engine.tracks.iter().any(|s| s.next > end) {
                return Err("Invalid live cutoff before received audio".into());
            }
            if let Some(library) = &mut engine.library {
                library.seal_input(verified);
            }
            for s in &mut engine.tracks {
                s.gap(s.next, end, "missing source tail", &mut extra);
                s.seal(&mut extra);
            }
            if let Some(speaker) = &mut engine.speakers {
                if let Err(e) = speaker.seal() {
                    status("saving", &e, None, None);
                }
            }
            status(
                "saving",
                "Finalizing transcript",
                Some(&engine.file.partial_path()),
                None,
            );
            drain = Some((end, Instant::now() + DRAIN));
        }
        for p in extra.drain(..) {
            engine.enqueue(p);
        }
    }
}

struct Outstanding {
    id: String,
    source: usize,
    first: u64,
    end: u64,
    submitted: Instant,
    deadline: Instant,
    marked_unknown: bool,
}
struct Engine {
    labels: Vec<String>,
    tracks: Vec<Source>,
    file: cache::LiveCache,
    service: Service,
    key: String,
    queue: VecDeque<Piece>,
    overflow: Vec<Option<(u64, u64)>>,
    active: Option<Outstanding>,
    hypotheses: Hypotheses,
    next_preview_source: usize,
    incomplete: bool,
    no_more_requests: bool,
    speakers: Option<speakers::LiveSpeakers>,
    speaker_config: Option<PathBuf>,
    evaluation: bool,
    epoch: u64,
    speaker_start: u64,
    samplers: Vec<Downsample>,
    provider_labels: bool,
    expect_segments: bool,
    library: Option<LibraryCapture>,
}
impl Engine {
    #[allow(clippy::too_many_arguments)]
    fn new(
        labels: Vec<String>,
        first: u64,
        gate: bool,
        file: cache::LiveCache,
        service: Service,
        key: String,
        speaker_config: Option<PathBuf>,
        evaluation: bool,
        provider_labels: bool,
        expect_segments: bool,
        library: Option<LibraryCapture>,
    ) -> Self {
        let n = labels.len();
        Self {
            labels,
            tracks: (0..n).map(|i| Source::new(i, first, gate)).collect(),
            file,
            service,
            key,
            queue: VecDeque::new(),
            overflow: vec![None; n],
            active: None,
            hypotheses: Hypotheses::default(),
            next_preview_source: 0,
            incomplete: false,
            no_more_requests: false,
            speakers: None,
            speaker_config,
            evaluation,
            epoch: 0,
            speaker_start: first,
            samplers: (0..n).map(|_| Downsample::default()).collect(),
            provider_labels,
            expect_segments,
            library,
        }
    }

    fn interrupt_speculation(&self) {
        if let Some(lane) = &self.service.speculation {
            lane.interrupt();
        }
    }

    fn withdraw_hypotheses(&mut self, message: &str) {
        self.interrupt_speculation();
        for key in self.hypotheses.drain() {
            status_revision("saving", message, None, None, Some(Revision::Resolved(key)));
        }
    }

    fn pump_speculation(&mut self) {
        let Some(lane) = &mut self.service.speculation else {
            return;
        };
        if self.no_more_requests {
            return;
        }
        if let Some((key, text)) = lane.poll(|key| self.hypotheses.current(key, &self.tracks)) {
            status_revision(
                "active",
                "First-pass local words",
                None,
                None,
                Some(Revision::Hypothesis(key, &text)),
            );
        }
        if !lane.available()
            || self.active.is_some()
            || !self.queue.is_empty()
            || self.overflow.iter().any(Option::is_some)
        {
            return;
        }
        let count = self.tracks.len();
        for offset in 0..count {
            let i = (self.next_preview_source + offset) % count;
            let source = i as u16;
            if !self.hypotheses.pending(source)
                && let Some((first, pcm)) = self.tracks[i].take_prefix()
            {
                let key = Key { source, first };
                if lane.offer(key, pcm) {
                    self.hypotheses.offered(key);
                    self.next_preview_source = (i + 1) % count;
                }
                break;
            }
        }
    }

    fn resolve_without_words(&mut self, state: &str, source: usize, first: u64, end: u64) {
        if let Some(key) = self.hypotheses.resolve(source, first, end) {
            status_revision(
                state,
                "First pass withdrawn",
                None,
                None,
                Some(Revision::Resolved(key)),
            );
        }
    }

    fn enqueue(&mut self, p: Piece) {
        let i = p.source;
        if self.queue.len() >= BACKLOG || self.overflow[i].is_some() {
            match &mut self.overflow[i] {
                Some((_, e)) => *e = p.end,
                slot => {
                    *slot = Some((p.first, p.end));
                    status(
                        "active",
                        "Recognition backlog full; missing audio will be marked",
                        None,
                        None,
                    );
                }
            }
            self.incomplete = true;
        } else {
            self.queue.push_back(p)
        }
    }

    fn refill(&mut self) {
        for (source, mark) in self.overflow.iter_mut().enumerate() {
            if self.queue.len() >= BACKLOG {
                break;
            }
            if let Some((first, end)) = mark.take() {
                self.queue.push_back(Piece {
                    source,
                    first,
                    end,
                    content: Content::Gap("recognition backlog full"),
                });
            }
        }
    }

    fn dispatch(&mut self, drain: Option<Instant>) -> Result<(), String> {
        let state = if drain.is_some() || self.no_more_requests {
            "saving"
        } else {
            "active"
        };
        self.refill();
        while self.active.is_none() {
            let Some(p) = self.queue.pop_front() else {
                break;
            };
            self.refill();
            let label = &self.labels[p.source];
            let event_id = format!("range-{}-{}-{}", p.source, p.first, p.end);
            match p.content {
                Content::Quiet => {
                    self.file.skipped(&event_id, label, p.first, p.end)?;
                    self.resolve_without_words(state, p.source, p.first, p.end);
                }
                Content::Gap(reason) => {
                    self.incomplete = true;
                    self.file.gap(&event_id, label, p.first, p.end, reason)?;
                    self.resolve_without_words(state, p.source, p.first, p.end);
                }
                Content::Audio(pcm) => {
                    if self.no_more_requests || drain.is_some_and(|d| Instant::now() >= d) {
                        self.incomplete = true;
                        self.file.gap(
                            &event_id,
                            label,
                            p.first,
                            p.end,
                            "recognition was stopped before submission",
                        )?;
                        self.resolve_without_words(state, p.source, p.first, p.end);
                        continue;
                    }
                    self.interrupt_speculation();
                    let (audio, content_hash) = Audio::prepare(pcm, self.service.local)?;
                    let identity = jobs::digest(
                        serde_json::to_vec(&(
                            &self.key,
                            p.source,
                            label,
                            p.first,
                            p.end,
                            content_hash,
                        ))
                        .map_err(|e| e.to_string())?
                        .as_slice(),
                    )?;
                    self.file.request(&identity, label, p.first, p.end)?;
                    let submitted = Instant::now();
                    let deadline = submitted + recognize::REQUEST_TIMEOUT;
                    let deadline = drain.map_or(deadline, |end| end.min(deadline));
                    let retain_for_people = self
                        .library
                        .as_ref()
                        .is_some_and(|library| library.accepts(p.source, p.first, p.end));
                    self.service
                        .send
                        .send(Request {
                            audio,
                            deadline,
                            retain_for_people,
                        })
                        .map_err(|_| "Recognition service ended")?;
                    self.active = Some(Outstanding {
                        id: identity,
                        source: p.source,
                        first: p.first,
                        end: p.end,
                        submitted,
                        deadline,
                        marked_unknown: false,
                    });
                }
            }
        }
        Ok(())
    }

    fn receive_reply(&mut self, state: &str) -> Result<(), String> {
        let Some(job) = self.active.as_mut() else {
            return Ok(());
        };
        let response = match self.service.recv.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => {
                if Instant::now() >= job.deadline && !job.marked_unknown {
                    self.file.gap(
                        &job.id,
                        &self.labels[job.source],
                        job.first,
                        job.end,
                        if self.service.local {
                            "local recognition timed out"
                        } else {
                            "request timed out; remote outcome unknown"
                        },
                    )?;
                    self.incomplete = true;
                    job.marked_unknown = true;
                    status_revision(
                        state,
                        if self.service.local {
                            "Local recognition timed out"
                        } else {
                            "Request timed out; remote outcome unknown"
                        },
                        None,
                        None,
                        self.hypotheses
                            .resolve(job.source, job.first, job.end)
                            .map(Revision::Resolved),
                    );
                }
                return Ok(());
            }
            Err(mpsc::TryRecvError::Disconnected) => recognize::Reply {
                result: Err(if self.service.local {
                    "Local recognition service ended".into()
                } else {
                    "Recognition service ended; remote outcome unknown".into()
                }),
                voice: None,
            },
        };
        let job = self.active.take().unwrap();
        if job.marked_unknown {
            return Ok(());
        }
        let label = &self.labels[job.source];
        match response.result {
            Ok((text, raw)) => {
                let segments = raw
                    .as_ref()
                    .and_then(|r| timed(r, &text, job.first, job.end, self.provider_labels));
                let voice = response.voice.and_then(|audio| {
                    let bounds = people::SpeechBounds::from_result(
                        raw.as_ref(),
                        segments.as_deref(),
                        self.expect_segments,
                    );
                    if bounds.is_none()
                        && let Some(library) = &self.library
                    {
                        library.unusable_timing();
                    }
                    bounds.map(|bounds| (audio, bounds))
                });
                if let Some(spans) = segments {
                    self.file
                        .speech_timed(&job.id, label, job.first, job.end, &text, spans)?;
                } else {
                    self.file
                        .speech(&job.id, label, job.first, job.end, None, &text)?;
                }
                if let Some((audio, bounds)) = voice
                    && let Some(library) = &mut self.library
                {
                    library.offer(job.source, job.first, job.end, audio, bounds);
                }
                let lag = self.tracks[job.source].next.saturating_sub(job.end) as f64
                    / ingest::RATE as f64;
                let response_seconds = job.submitted.elapsed().as_secs_f64();
                status_revision(
                    state,
                    &format!(
                        "{label}: text {lag:.1}s behind input. Request {response_seconds:.1}s."
                    ),
                    Some(&self.file.partial_path()),
                    self.file.take_preview().as_deref(),
                    self.hypotheses
                        .resolve(job.source, job.first, job.end)
                        .map(Revision::Resolved),
                );
            }
            Err(e) => {
                self.incomplete = true;
                self.file.gap(&job.id, label, job.first, job.end, &e)?;
                status_revision(
                    state,
                    &e,
                    Some(&self.file.partial_path()),
                    None,
                    self.hypotheses
                        .resolve(job.source, job.first, job.end)
                        .map(Revision::Resolved),
                );
            }
        }
        Ok(())
    }

    fn toggle_speakers(&mut self, enabled: bool, frame: u64) {
        if !enabled {
            self.speakers = None;
            self.samplers
                .iter_mut()
                .for_each(|s| *s = Downsample::default());
            status("active", "Local speaker labels off", None, None);
            return;
        }
        if self.no_more_requests || self.speakers.is_some() {
            return;
        }
        let Some(path) = self.speaker_config.as_deref() else {
            status(
                "active",
                "Live speaker labels unavailable: no local configuration",
                None,
                None,
            );
            return;
        };
        self.epoch = self.epoch.saturating_add(1).max(frame);
        let adapter = if self.evaluation {
            speakers::LiveSpeakers::start_evaluation(path, self.epoch)
        } else {
            speakers::LiveSpeakers::start(path, self.epoch)
        };
        match adapter {
            Ok(adapter) => {
                self.speakers = Some(adapter);
                self.speaker_start = frame;
                status("active", "Local speaker labels on", None, None);
            }
            Err(e) => status(
                "active",
                &format!("Local speaker labels unavailable: {e}"),
                None,
                None,
            ),
        }
    }

    fn feed_speaker(&mut self, idx: usize, first: u64, pcm: &[i16]) {
        if let Some(adapter) = &mut self.speakers {
            let trim = self
                .speaker_start
                .saturating_sub(first)
                .min(pcm.len() as u64) as usize;
            if trim == pcm.len() {
                return;
            }
            if let Some((offset, audio)) =
                self.samplers[idx].feed(first + trim as u64, &pcm[trim..])
            {
                if let Err(e) = adapter.submit(idx as u32, offset, &audio) {
                    status("active", &e, None, None);
                }
            }
        }
    }

    fn poll_speakers(&mut self, state: &str) -> Result<(), String> {
        if let Some(adapter) = &mut self.speakers {
            for update in adapter.poll() {
                let src = update.source as usize;
                if src >= self.labels.len() {
                    continue;
                }
                if update.first_frame == update.end_frame
                    && let Some(message) = &update.diagnostic
                {
                    status(state, message, Some(&self.file.partial_path()), None);
                    continue;
                }
                self.file.speaker_revision(
                    &self.labels[src],
                    update.first_frame,
                    update.end_frame,
                    update.revision,
                    &update,
                )?;
                status(
                    state,
                    update
                        .diagnostic
                        .as_deref()
                        .unwrap_or("Provisional local speaker update"),
                    Some(&self.file.partial_path()),
                    self.file.take_preview().as_deref(),
                );
            }
            if adapter.failed() {
                self.speakers = None;
            }
        }
        Ok(())
    }

    fn abandon(&mut self, reason: &str) -> Result<(), String> {
        if !self.no_more_requests {
            self.withdraw_hypotheses(reason);
        }
        self.no_more_requests = true;
        self.speakers = None;
        if let Some(job) = self.active.take() {
            if !job.marked_unknown {
                let remote_reason;
                let reason = if self.service.local {
                    reason
                } else {
                    remote_reason = format!("{reason}; remote outcome unknown");
                    &remote_reason
                };
                self.file.gap(
                    &job.id,
                    &self.labels[job.source],
                    job.first,
                    job.end,
                    reason,
                )?;
            }
            self.incomplete = true;
        }
        self.dispatch(None)
    }

    fn finished(&self) -> bool {
        self.active.is_none()
            && self.queue.is_empty()
            && self.overflow.iter().all(Option::is_none)
            && self.speakers.as_ref().is_none_or(|s| s.pending() == 0)
    }
    fn publish(&mut self, end: u64) -> Result<(), String> {
        let finished = self
            .file
            .finish_publication(end, self.incomplete)
            .map_err(|e| {
                format!(
                    "{e}. Recoverable text: {}",
                    self.file.partial_path().display()
                )
            })?;
        let (state, message) = if self.incomplete {
            ("incomplete", "Transcript saved with incomplete coverage")
        } else {
            ("complete", "Transcript saved")
        };
        if let Some(library) = self.library.take() {
            let (path, index, digest) = finished.into_paths();
            let outcome = library.finish(index, digest, &self.labels);
            let mut line = serde_json::json!({
                "state": state,
                "message": message,
                "path": path.to_string_lossy(),
                "archived": if outcome.archived { "saved" } else { "unconfirmed" }
            });
            if let Some(warning) = outcome.warning {
                line["message"] = serde_json::json!(format!("{message}. {warning}"));
                line["archive_warning"] = serde_json::json!(warning);
            }
            emit_status(&line);
        } else {
            status(state, message, Some(&finished.text), None);
        }
        Ok(())
    }
}

fn timed(
    raw: &serde_json::Value,
    text: &str,
    first: u64,
    end: u64,
    provider_labels: bool,
) -> Option<Vec<cache::TimedSpeech>> {
    let segments = raw.get("segments")?.as_array()?;
    if segments.is_empty() || segments.len() > 4096 {
        return None;
    }
    let mut tail = first;
    use crate::attribution::inputs::match_texts;
    let ranges = match_texts(text, segments, "text", false).or_else(|| {
        if provider_labels {
            match_texts(text, segments, "text", true)
        } else {
            None
        }
    })?;
    let mut result = Vec::new();
    for (segment, [begin, _, finish]) in segments.iter().zip(ranges) {
        let time = |name: &str| -> Option<u64> {
            let sec = segment.get(name)?.as_f64()?;
            if !sec.is_finite() || sec < 0. || sec > (end - first) as f64 / ingest::RATE as f64 {
                return None;
            }
            first.checked_add((sec * ingest::RATE as f64).round() as u64)
        };
        let start = time("start")?;
        let stop = time("end")?;
        if start < tail || stop <= start || stop > end {
            return None;
        }
        tail = stop;
        let speaker = if provider_labels {
            segment
                .get("speaker")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control))
                .map(|id| format!("Provider chunk {first}: {id}"))
        } else {
            None
        };
        result.push(cache::TimedSpeech {
            start_frame: start,
            end_frame: stop,
            text: text.get(begin..finish)?.into(),
            speaker,
        });
    }
    Some(result)
}

/// Average consecutive triples, carrying partial groups across input packets. Speaker times
/// stay on the original timeline even for short packets and source discontinuities.
#[derive(Default)]
struct Downsample {
    next: Option<u64>,
    first: u64,
    sum: i32,
    count: u8,
}
impl Downsample {
    fn feed(&mut self, first: u64, pcm: &[i16]) -> Option<(u64, Vec<i16>)> {
        if self.next != Some(first) {
            self.first = first;
            self.count = 0;
            self.sum = 0;
        }
        let offset = self.first;
        let mut out = Vec::with_capacity(pcm.len().div_ceil(3));
        for &v in pcm {
            self.sum += i32::from(v);
            self.count += 1;
            if self.count == 3 {
                out.push((self.sum / 3) as i16);
                self.first += 3;
                self.count = 0;
                self.sum = 0;
            }
        }
        self.next = Some(first + pcm.len() as u64);
        (!out.is_empty()).then_some((offset, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_live_accepts_confirmed_sources_without_remote_settings() {
        let args = [
            "--local",
            "--confirmed",
            "--source",
            "Discord",
            "--source",
            "USB microphone",
            "--output-dir",
            "transcripts",
            "--session-id",
            "session",
            "--interval-id",
            "interval",
            "--cancel-event-id",
            "interval",
            "--timestamps",
        ];
        let local = options(args.into_iter().map(Into::into)).unwrap();
        assert_eq!(local.sources, ["Discord", "USB microphone"]);
        assert_eq!(local.session.as_deref(), Some("session"));
        assert_eq!(local.interval.as_deref(), Some("interval"));
        assert_eq!(local.cancel.as_deref(), Some("interval"));
        assert!(local.timestamps);
    }

    #[test]
    fn people_requires_an_explicitly_confirmed_archive_scope() {
        fn parse(extra: &[&str]) -> Result<Options, String> {
            options(
                [
                    "--local",
                    "--source",
                    "App",
                    "--source",
                    "Mic",
                    "--output-dir",
                    "transcripts",
                ]
                .into_iter()
                .chain(extra.iter().copied())
                .map(Into::into),
            )
        }
        let target = r"C:\test library\archive.db";
        let id = "95046dd6-740d-4bba-808c-858359909e46";
        for flags in [
            &["--confirmed", "--remember-people"][..],
            &["--confirmed", "--archive-to", "archive.db"],
            &["--archive-to", target, "--remember-people"],
            &[
                "--confirmed",
                "--archive-to",
                target,
                "--archive-to",
                target,
            ],
            &["--confirmed", "--archive-id", id],
            &[
                "--confirmed",
                "--archive-to",
                target,
                "--archive-id",
                "not-an-id",
            ],
            &[
                "--confirmed",
                "--archive-to",
                target,
                "--archive-id",
                id,
                "--archive-id",
                id,
            ],
        ] {
            assert!(parse(flags).is_err(), "{flags:?}");
        }
        let ordinary = parse(&["--confirmed"]).unwrap();
        assert!(ordinary.archive.is_none() && !ordinary.remember_people);
        let text_only = parse(&["--confirmed", "--archive-to", target]).unwrap();
        assert_eq!(text_only.archive.as_deref(), Some(Path::new(target)));
        assert!(!text_only.remember_people);
        assert!(!text_only.timestamps);
        let people = parse(&[
            "--confirmed",
            "--archive-to",
            target,
            "--archive-id",
            id,
            "--remember-people",
            "--session-id",
            "capture",
            "--interval-id",
            "approved",
        ])
        .unwrap();
        assert!(people.remember_people);
        assert_eq!(people.archive_id.as_deref(), Some(id));
        assert!(
            people.timestamps,
            "local People retains final segment clocks without --timestamps"
        );
        assert!(
            people
                .validate_start("capture", "approved", &people.sources)
                .is_ok()
        );
        assert!(
            people
                .validate_start("capture", "other", &people.sources)
                .is_err()
        );
        assert!(
            people
                .validate_start("capture", "approved", &["Mic".into(), "App".into()])
                .is_err()
        );
    }

    #[test]
    fn local_live_rejects_each_remote_setting() {
        for (flag, value) in [
            ("--base-url", "http://localhost:8024"),
            ("--model", "speech-custom"),
            ("--api-key-env", "TEST_KEY"),
            ("--language", "en"),
            ("--provider-profile", "openai-diarized-v1"),
        ] {
            for args in [
                [flag, value, "--local", "--confirmed"],
                ["--local", "--confirmed", flag, value],
            ] {
                let result = options(
                    args.into_iter()
                        .chain(["--source", "Discord", "--output-dir", "transcripts"])
                        .map(Into::into),
                );
                assert_eq!(
                    result.err().as_deref(),
                    Some("--local cannot be combined with endpoint options"),
                    "{flag}",
                );
            }
        }
    }

    #[test]
    fn both_live_modes_require_confirmation() {
        for target in [
            vec!["--local"],
            vec![
                "--base-url",
                "http://localhost:8024",
                "--model",
                "speech-custom",
            ],
        ] {
            assert!(
                options(
                    target
                        .into_iter()
                        .chain(["--source", "Discord", "--output-dir", "transcripts"])
                        .map(Into::into),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn gate_preserves_approved_endpoint_model_and_source_layout() {
        for labels in [vec!["Discord"], vec!["Discord", "USB microphone"]] {
            let mut args: Vec<OsString> = [
                "--confirmed",
                "--base-url",
                "http://localhost:8024/custom/v1",
                "--model",
                "speech-custom",
                "--output-dir",
                "transcripts",
            ]
            .into_iter()
            .map(Into::into)
            .collect();
            for label in &labels {
                args.extend([OsString::from("--source"), OsString::from(label)]);
            }
            let default = options(args.clone().into_iter()).unwrap();
            assert!(!default.gated);
            args.push("--speech-gate".into());
            assert_eq!(
                options(args.clone().into_iter()).is_ok(),
                QUALIFIED_LIVE_GATE
            );
            args.push("--evaluate-gate".into());
            let gated = options(args.into_iter()).unwrap();
            assert!(gated.gated);
            assert_eq!(gated.endpoint, default.endpoint);
            assert_eq!(gated.model, default.model);
            assert_eq!(gated.sources, labels);
        }
    }
    #[test]
    fn decimator_carries_packet_phase_and_resets_after_loss() {
        let mut s = Downsample::default();
        assert!(s.feed(501, &[1, 2]).is_none());
        assert_eq!(s.feed(503, &[3, 6, 9, 12, 15]), Some((501, vec![2, 9])));
        assert_eq!(s.feed(800, &[9, 12, 15]), Some((800, vec![12])));
    }
    #[test]
    fn invalid_or_unmatched_timing_keeps_raw_text_available() {
        let m = serde_json::json!({"segments":[{"start":0,"end":0.5,"text":" One"},{"start":0.5,"end":1,"text":" one"}]});
        let spans = timed(&m, " One one", 48000, 96000, false).unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[1].start_frame, 72000);
        let preserved = timed(&m, "One  one\n", 48000, 96000, false).unwrap();
        assert_eq!(
            preserved
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>(),
            "One  one\n"
        );
        assert!(timed(&m, "One two", 48000, 96000, false).is_none());
        let response = serde_json::json!({"segments":[{"start":0,"end":1,"text":" Hello world.","speaker":"A"}]});
        let spans = timed(&response, "Hello world.", 0, 48000, true).unwrap();
        assert_eq!(spans[0].text, "Hello world.");
        assert_eq!(spans[0].speaker.as_deref(), Some("Provider chunk 0: A"));
        let prefixed = timed(&response, "A: Hello world.", 0, 48000, true).unwrap();
        assert_eq!(prefixed[0].text, "A: Hello world.");
    }
}
