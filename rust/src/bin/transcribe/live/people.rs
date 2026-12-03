//! Optional local work for one validated Start. The input pipe and the durable
//! recognizer never wait for inference, SQLite, or a previous capture's queue.
use super::ingest::{CHUNK, RATE};
use super::recognize::ConfirmedAudio;
use crate::attribution;
use audio_capture::archive::{LiveWriteGuard, Store, voices::NewEvidence};
use audio_capture::voice_models::{Analyzer, VoiceObservation};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

// The native recorder sends Timing *after* sending the affected 480-frame
// block. Never let the head of a live source reach the model until that block's
// control messages have passed. A real End settles the tail; EOF does not.
const RECORDER_BLOCK: u64 = 480;
const QUEUE: usize = 4;
const FINISH_WAIT: Duration = Duration::from_secs(6);

const BUSY: u32 = 1 << 0;
const MODEL: u32 = 1 << 1;
const ANALYSIS: u32 = 1 << 2;
const WRITE: u32 = 1 << 3;
const LIBRARY: u32 = 1 << 4;
const UNSETTLED: u32 = 1 << 5;
const LINK: u32 = 1 << 6;
const DEADLINE: u32 = 1 << 7;
const WORKER: u32 = 1 << 8;
const INVALID_INDEX: u32 = 1 << 9;
const BAD_TIMING: u32 = 1 << 10;
const INDEX_WRITE: u32 = 1 << 11;
const NOT_PINNED: u32 = 1 << 12;

#[derive(Default)]
struct Signals {
    issues: AtomicU32,
    expired: AtomicBool,
    imported: AtomicBool,
    guard: LiveWriteGuard,
    library_id: OnceLock<String>,
}

impl Signals {
    fn note(&self, issue: u32) {
        self.issues.fetch_or(issue, Ordering::Relaxed);
    }

    fn cancel(&self) {
        // Cancel SQLite work as well as model delivery. A transaction already
        // waiting for a write lock must not commit after the caller gives up.
        self.guard.cancel();
        self.expired.store(true, Ordering::Release);
    }
}

/// Untimed ASR owns exactly the submitted chunk. When the recognizer actually
/// supplied segments, don't fall back from invalid/overlapping times to that
/// broader range. Text still has its normal independent fallback.
pub(super) enum SpeechBounds {
    Chunk,
    Timed(Vec<(u64, u64)>),
}

impl SpeechBounds {
    pub fn from_result(
        raw: Option<&serde_json::Value>,
        timed: Option<&[super::cache::TimedSpeech]>,
        expect_segments: bool,
    ) -> Option<Self> {
        let Some(original) = raw.and_then(|r| r.get("segments")) else {
            return (!expect_segments).then_some(Self::Chunk);
        };
        let original = original.as_array()?;
        let segments = timed?;
        if original.len() != segments.len() {
            return None;
        }
        let mut ranges = Vec::new();
        let mut run: Option<(u64, u64, Option<&str>)> = None;
        for (s, part) in segments.iter().zip(original) {
            // timed() validated the ordered segment-to-text mapping. Its
            // display slice may include a provider's "A: " label, which is
            // not itself a spoken word.
            let next = crate::local_asr::has_spoken_text(part.get("text")?.as_str()?).then_some((
                s.start_frame,
                s.end_frame,
                s.speaker.as_deref(),
            ));
            if let (Some(old), Some(new)) = (run.as_mut(), next)
                && old.1 == new.0
                && old.2 == new.2
            {
                old.1 = new.1;
                continue;
            }
            if let Some((a, b, _)) = run.take()
                && b - a >= RATE as u64
            {
                ranges.push((a, b));
            }
            run = next;
        }
        if let Some((a, b, _)) = run
            && b - a >= RATE as u64
        {
            ranges.push((a, b));
        }
        Some(Self::Timed(ranges))
    }
}

struct Observation {
    source: usize,
    first: u64,
    end: u64,
    voice: VoiceObservation,
}

enum Command {
    Example(Observation),
    AnalysisDone,
    Publish(Arc<Publication>, Instant),
}

struct Candidate {
    source: usize,
    first: u64,
    end: u64,
    audio: ConfirmedAudio,
    bounds: SpeechBounds,
}

struct Clock {
    observed: u64,
    uncertain_from: Option<u64>,
    pending: Option<Candidate>,
}

impl Clock {
    fn covers(&self, end: u64) -> bool {
        self.uncertain_from.is_none_or(|first| end <= first)
    }

    fn settled(&self, end: u64, sealed: Option<bool>) -> bool {
        if sealed == Some(true) {
            end <= self.observed
        } else {
            end <= self.observed.saturating_sub(RECORDER_BLOCK)
        }
    }
}

struct Publication {
    index: PathBuf,
    digest: String,
}

pub(super) struct ArchiveAdmission {
    path: PathBuf,
    id: Option<String>,
    bound: Option<Store>,
}

impl ArchiveAdmission {
    pub fn bind(path: PathBuf, id: Option<String>) -> Result<Self, String> {
        let bound = id.as_deref().map(|id| Store::open_existing_bound(&path, id)).transpose()
            .map_err(|e| format!("Cannot confirm the approved library at {}: {e}. Check Settings and approve the current capture scope again. This transcription did not start.", path.display()))?;
        Ok(Self { path, id, bound })
    }
}

pub(super) struct LibraryCapture {
    origin: u64,
    target: Arc<PathBuf>,
    stop_by: Option<Instant>,
    // None for text-only. One pending tail per *approved* source, not an
    // unbounded history of packet clocks, gaps, PCM or embeddings.
    clocks: Option<Vec<Clock>>,
    input_sealed: Option<bool>,
    samples: Option<mpsc::SyncSender<Candidate>>,
    publication: Option<mpsc::SyncSender<Command>>,
    done: mpsc::Receiver<()>,
    signals: Arc<Signals>,
    reported_issues: u32,
    reported_timing: u32,
}

pub(super) struct Outcome {
    pub archived: bool,
    pub warning: Option<String>,
}

impl LibraryCapture {
    pub fn start(
        admission: ArchiveAdmission,
        session: &str,
        interval: &str,
        origin: u64,
        labels: &[String],
        remember: bool,
    ) -> Self {
        let ArchiveAdmission { path, id, bound } = admission;
        let target = Arc::new(path);
        let worker_target = Arc::clone(&target);
        // Exactly one outstanding analysis message (its writer ACK gates the
        // next). The other slot always admits the one publication, even if the
        // library is busy and the sample queue is full.
        let (commands, receive) = mpsc::sync_channel(2);
        let (finished, done) = mpsc::sync_channel(1);
        let signals = Arc::new(Signals::default());
        if let Some(id) = id {
            let _ = signals.library_id.set(id);
        }
        let worker_signals = Arc::clone(&signals);
        let (samples, analysis) = if remember {
            let (tx, rx) = mpsc::sync_channel(QUEUE);
            (Some(tx), Some((labels.to_vec(), rx, commands.clone())))
        } else {
            (None, None)
        };
        let clocks = remember.then(|| {
            labels
                .iter()
                .map(|_| Clock {
                    observed: origin,
                    uncertain_from: None,
                    pending: None,
                })
                .collect()
        });
        let (session, interval) = (session.to_owned(), interval.to_owned());
        let started = std::thread::Builder::new()
            .name("live-library".into())
            .spawn(move || {
                // GUI admission already owns its validated open handle. A
                // path-only CLI selection opens an existing target here, never
                // writes on failure, and pins its observed ID for a safe retry.
                let open = if let Some(store) = bound {
                    Ok(store)
                } else {
                    Store::open_existing(worker_target.as_path()).and_then(|store| {
                        let _ = worker_signals.library_id.set(store.library_id()?);
                        Ok(store)
                    })
                };
                match open {
                    Ok(mut store) => {
                        store.set_live_write_guard(worker_signals.guard.clone());
                        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                        let mut drained = true;
                        let labels = if let Some((labels, samples, events)) = analysis {
                            let state = Arc::clone(&worker_signals);
                            drained = std::thread::Builder::new()
                                .name("live-voice-analysis".into())
                                .spawn(move || {
                                    analyze_samples(samples, &events, ack_rx, &state);
                                    let _ = events.send(Command::AnalysisDone);
                                })
                                .is_err();
                            if drained {
                                worker_signals.note(WORKER);
                            }
                            labels
                        } else {
                            Vec::new()
                        };
                        Writer {
                            store: &store,
                            session: &session,
                            interval: &interval,
                            labels: &labels,
                            signals: &worker_signals,
                        }
                        .run(receive, ack_tx, drained);
                    }
                    Err(_) => worker_signals.note(LIBRARY),
                }
                let _ = finished.send(());
            });
        if started.is_err() {
            signals.note(WORKER);
        }
        Self {
            origin,
            target,
            stop_by: None,
            clocks,
            input_sealed: None,
            samples,
            publication: Some(commands),
            done,
            signals,
            reported_issues: 0,
            reported_timing: 0,
        }
    }

    pub fn accepts(&self, source: usize, first: u64, end: u64) -> bool {
        let eligible = first >= self.origin
            && end
                .checked_sub(first)
                .is_some_and(|len| (RATE as u64..=CHUNK as u64).contains(&len))
            && self.signals.issues.load(Ordering::Relaxed) & (MODEL | LIBRARY | WORKER) == 0
            && self
                .clocks
                .as_ref()
                .and_then(|v| v.get(source))
                .is_some_and(|c| c.covers(end));
        if eligible && self.signals.library_id.get().is_none() {
            self.signals.note(NOT_PINNED);
            return false;
        }
        eligible
    }

    pub fn unusable_timing(&self) {
        self.signals.note(BAD_TIMING);
    }

    pub fn offer(
        &mut self,
        source: usize,
        first: u64,
        end: u64,
        audio: ConfirmedAudio,
        bounds: SpeechBounds,
    ) {
        if !self.accepts(source, first, end) {
            return;
        }
        if matches!(&bounds, SpeechBounds::Timed(v) if v.is_empty()) {
            return;
        }
        let candidate = Candidate {
            source,
            first,
            end,
            audio,
            bounds,
        };
        let clock = &mut self.clocks.as_mut().expect("approved source")[source];
        if clock.settled(end, self.input_sealed) {
            self.send(candidate);
        } else if self.input_sealed.is_none() {
            if clock.pending.replace(candidate).is_some() {
                self.signals.note(BUSY);
            }
        } else {
            self.signals.note(UNSETTLED);
        }
    }

    fn send(&self, candidate: Candidate) {
        if let Some(queue) = &self.samples {
            match queue.try_send(candidate) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => self.signals.note(BUSY),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    if self.signals.issues.load(Ordering::Relaxed) & (MODEL | LIBRARY) == 0 {
                        self.signals.note(WORKER);
                    }
                }
            }
        }
    }

    pub fn advance(&mut self, source: usize, observed: u64) {
        let Some(clocks) = self.clocks.as_mut() else {
            return;
        };
        clocks[source].observed = observed;
        self.release(source);
    }

    pub fn timing(&mut self, source: usize, frame: u64) {
        let Some(clocks) = self.clocks.as_mut() else {
            return;
        };
        let clock = &mut clocks[source];
        // This wire has no clock-restored event: position after uncertainty is
        // not proof that the source has resynchronized. Other sources continue.
        let first = frame - frame % RECORDER_BLOCK;
        clock.uncertain_from = Some(clock.uncertain_from.map_or(first, |old| old.min(first)));
        self.release(source);
    }

    pub fn seal_input(&mut self, verified: bool) {
        self.input_sealed = Some(verified);
        self.bound_stop(super::DRAIN + FINISH_WAIT);
        for source in 0..self.clocks.as_ref().map_or(0, Vec::len) {
            self.release(source);
        }
    }

    fn release(&mut self, source: usize) {
        let clock = &mut self.clocks.as_mut().expect("approved source")[source];
        let Some(end) = clock.pending.as_ref().map(|c| c.end) else {
            return;
        };
        if !clock.covers(end) {
            clock.pending.take();
        } else if clock.settled(end, self.input_sealed) {
            let candidate = clock.pending.take().unwrap();
            self.send(candidate);
        } else if self.input_sealed.is_some() {
            clock.pending.take();
            self.signals.note(UNSETTLED);
        }
    }

    fn timing_mask(&self) -> u32 {
        self.clocks.as_ref().map_or(0, |clocks| {
            clocks.iter().enumerate().fold(0, |bits, (i, c)| {
                if c.uncertain_from.is_some() {
                    bits | (1 << i)
                } else {
                    bits
                }
            })
        })
    }

    pub fn take_warning(&mut self, labels: &[String]) -> Option<String> {
        let issues = self.signals.issues.load(Ordering::Acquire);
        let timing = self.timing_mask();
        let result = warnings(
            issues & !self.reported_issues,
            timing & !self.reported_timing,
            labels,
        );
        self.reported_issues = issues;
        self.reported_timing = timing;
        result
    }

    pub fn finish(self, index: PathBuf, digest: String, labels: &[String]) -> Outcome {
        self.finish_within(Publication { index, digest }, labels, FINISH_WAIT)
    }

    fn bound_stop(&mut self, budget: Duration) -> (Instant, Instant) {
        let now = Instant::now();
        let limit = now + budget;
        let finish = self.stop_by.map_or(limit, |old| old.min(limit));
        self.stop_by = Some(finish);
        let remaining = finish.saturating_duration_since(now);
        // A busy sample must yield before the import reserve, and the import
        // before the link reserve. Tighten synchronously, including any write
        // already blocked in SQLite, before notifying the library thread.
        let base = now.min(finish);
        let examples = base + remaining.saturating_sub(Duration::from_secs(3));
        let import = base + remaining.saturating_sub(Duration::from_secs(1));
        self.signals.guard.set_deadlines(examples, import, finish);
        (examples, finish)
    }

    fn finish_within(
        mut self,
        publication: Publication,
        labels: &[String],
        wait: Duration,
    ) -> Outcome {
        // The index can be committed independently of a stalled model. Leave
        // part of the bounded Stop budget for linking the actual database turns.
        let (examples_until, finish) = self.bound_stop(wait);
        let publication = Arc::new(publication);
        self.samples.take();
        if let Some(tx) = self.publication.take() {
            let _ = tx.try_send(Command::Publish(Arc::clone(&publication), examples_until));
        }
        match self
            .done
            .recv_timeout(finish.saturating_duration_since(Instant::now()))
        {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.signals.cancel();
                self.signals.note(DEADLINE);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => self.signals.note(WORKER),
        }
        let archived = self.signals.imported.load(Ordering::Acquire);
        let mut warning = warnings(
            self.signals.issues.load(Ordering::Acquire),
            self.timing_mask(),
            labels,
        );
        if !archived {
            let retry = retry_hint(
                &publication.index,
                &self.target,
                self.signals.library_id.get().map(String::as_str),
                &publication.digest,
            );
            warning = Some(match warning {
                Some(note) => format!("{retry}\r\n{note}"),
                None => retry,
            });
        }
        Outcome { archived, warning }
    }
}

impl Drop for LibraryCapture {
    fn drop(&mut self) {
        // Error/abandon without a published index never initiates an import.
        self.signals.cancel();
    }
}

fn retry_hint(
    index: &Path,
    library: &Path,
    library_id: Option<&str>,
    index_sha256: &str,
) -> String {
    // These are literal PowerShell arguments, never shell code derived from
    // a folder name. Single quotes inside literal arguments are doubled.
    let literal = |path: &Path| {
        let mut value = String::from("'");
        for c in path.to_string_lossy().chars() {
            value.push(c);
            // PowerShell treats typographic single quotes as delimiters too.
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                value.push(c);
            }
        }
        value.push('\'');
        value
    };
    let mut command = String::from("Library import not confirmed. ");
    if library_id.is_none() {
        command.push_str(
            "No library ID was available; verify the original database before retrying. ",
        );
    }
    command.push_str(&format!(
        "Retry the saved index in PowerShell:\r\ntranscribe archive-live {} --existing-library {}",
        literal(index),
        literal(library)
    ));
    if let Some(id) = library_id {
        command.push_str(" --archive-id ");
        command.push_str(id);
    }
    command.push_str(" --index-sha256 ");
    command.push_str(index_sha256);
    command
}

struct Writer<'a> {
    store: &'a Store,
    session: &'a str,
    interval: &'a str,
    // Nonempty only for an approved People grant.
    labels: &'a [String],
    signals: &'a Signals,
}

impl Writer<'_> {
    fn run(&self, receive: mpsc::Receiver<Command>, ack: mpsc::SyncSender<()>, mut drained: bool) {
        let mut imported = None;
        let mut stop_at: Option<Instant> = None;
        while !self.signals.expired.load(Ordering::Acquire) {
            let command = match stop_at {
                Some(_) if drained => break,
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.signals.note(DEADLINE);
                        break;
                    }
                    match receive.recv_timeout(left) {
                        Ok(command) => command,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            self.signals.note(DEADLINE);
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            self.signals.note(WORKER);
                            break;
                        }
                    }
                }
                None => match receive.recv() {
                    Ok(command) => command,
                    Err(_) => break,
                },
            };
            match command {
                Command::Example(o) => {
                    if self
                        .store
                        .remember_voice(NewEvidence {
                            session: self.session,
                            interval: self.interval,
                            source: o.source as u16,
                            label: &self.labels[o.source],
                            first: o.first,
                            end: o.end,
                            pcm: &o.voice.pcm,
                            embedding: &o.voice.embedding,
                            quality: o.voice.quality,
                        })
                        .is_err()
                    {
                        self.signals.note(WRITE);
                    }
                    let _ = ack.try_send(());
                }
                Command::AnalysisDone => drained = true,
                Command::Publish(p, deadline) => {
                    // Commit the transcript independently of model readiness.
                    match attribution::archive_verified_into(&p.index, self.store, &p.digest) {
                        Ok(index) => {
                            self.signals.imported.store(true, Ordering::Release);
                            imported = Some(index);
                        }
                        Err(attribution::PublishedIndexError::Unverified) => {
                            self.signals.note(INVALID_INDEX)
                        }
                        Err(attribution::PublishedIndexError::NotArchived) => {
                            self.signals.note(INDEX_WRITE)
                        }
                    }
                    stop_at = Some(deadline);
                }
            }
        }
        // This thread alone writes the DB. No late analysis can undo, race, or
        // be mistaken for a successfully linked result once we leave the loop.
        if !self.labels.is_empty()
            && !self.signals.expired.load(Ordering::Acquire)
            && let Some(index) = imported
            && self
                .store
                .link_live_voices(self.session, self.interval, &index.window, index.origin)
                .is_err()
        {
            self.signals.note(LINK);
        }
    }
}

fn warnings(issues: u32, timing: u32, labels: &[String]) -> Option<String> {
    if issues == 0 && timing == 0 {
        return None;
    }
    let mut notes = Vec::new();
    for (bit, message) in [
        (
            LIBRARY,
            "Selected library could not be opened. Check its location in Settings; no replacement was created.",
        ),
        (
            NOT_PINNED,
            "People skipped ranges received before the selected library was verified. The transcript was not interrupted.",
        ),
        (
            MODEL,
            "People unavailable: install or repair the local voice models in Settings. No voice examples were saved.",
        ),
        (
            ANALYSIS,
            "Some People examples could not be analyzed. Check the local voice models in Settings.",
        ),
        (
            BAD_TIMING,
            "People skipped speech with conflicting or unusable segment times. The confirmed text was kept.",
        ),
        (
            WRITE,
            "Some People examples could not be saved. Check library access and free space.",
        ),
        (
            BUSY,
            "People was busy; some examples were skipped. Transcription continued.",
        ),
        (
            UNSETTLED,
            "People skipped the unsettled tail: no verified input cutoff arrived.",
        ),
        (
            WORKER,
            "The optional library worker was unavailable. Check the library and local models before the next capture.",
        ),
        (
            INVALID_INDEX,
            "The published index could not be verified. Use the original, unchanged .segments.jsonl file.",
        ),
        (
            INDEX_WRITE,
            "The verified index could not be added. Check library access, free space, and whether this interval has a conflicting index.",
        ),
        (
            LINK,
            "Text was indexed, but People links could not be completed. Review the examples in People.",
        ),
        (
            DEADLINE,
            "Library or People work did not finish before the Stop deadline. Check the library before retrying; some examples or links may be missing.",
        ),
    ] {
        if issues & bit != 0 {
            notes.push(message.to_owned());
        }
    }
    if timing != 0 {
        let sources = labels
            .iter()
            .enumerate()
            .filter(|(i, _)| timing & (1 << i) != 0)
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(format!(
            "People paused for {sources}: source clock uncertain; next capture can resume."
        ));
    }
    Some(notes.join(" "))
}

fn analyze_samples(
    samples: mpsc::Receiver<Candidate>,
    events: &mpsc::SyncSender<Command>,
    ack: mpsc::Receiver<()>,
    signals: &Signals,
) {
    let Ok(mut analyzer) = Analyzer::load() else {
        signals.note(MODEL);
        return;
    };
    for candidate in samples {
        let chunk = (candidate.first, candidate.end);
        let spans = match &candidate.bounds {
            SpeechBounds::Chunk => std::slice::from_ref(&chunk),
            SpeechBounds::Timed(spans) => spans,
        };
        for &(a, b) in spans {
            if signals.expired.load(Ordering::Acquire) {
                return;
            }
            let Some(pcm) = candidate.audio.pcm16(chunk.1 - chunk.0, a - chunk.0, b - a) else {
                signals.note(ANALYSIS);
                continue;
            };
            let (first, end, voice) = match analyze_voice_pcm(&mut analyzer, &pcm, a) {
                Ok(Some(result)) => result,
                Ok(None) => continue, // mixed/ambiguous/insufficient: never guess an identity
                Err(_) => {
                    signals.note(ANALYSIS);
                    continue;
                }
            };
            if signals.expired.load(Ordering::Acquire) {
                return;
            }
            let result = Observation {
                source: candidate.source,
                first,
                end,
                voice,
            };
            if events.send(Command::Example(result)).is_err() || ack.recv().is_err() {
                return;
            }
        }
    }
}

/// Live capture and saved-file replay must validate and retain precisely the same raw
/// excerpt. Neither an abstention nor an invalid model range is a voice observation.
pub(crate) fn analyze_voice_pcm(
    analyzer: &mut Analyzer,
    pcm: &[i16],
    origin: u64,
) -> Result<Option<(u64, u64, VoiceObservation)>, String> {
    let Some(voice) = analyzer.analyze(pcm)? else {
        return Ok(None);
    };
    let (first, end) = observed_range(origin, pcm, &voice)
        .ok_or("The voice example does not match the original audio.")?;
    Ok(Some((first, end, voice)))
}

fn observed_range(
    origin: u64,
    input: &[i16],
    observation: &VoiceObservation,
) -> Option<(u64, u64)> {
    // Assert the model returned the promised raw excerpt, not synthesized,
    // enhanced, padded, or another window's PCM. Never log either waveform.
    let stop = observation.offset.checked_add(observation.pcm.len())?;
    if input.get(observation.offset..stop)? != observation.pcm.as_slice()
        || observation.pcm.is_empty()
    {
        return None;
    }
    Some((
        origin.checked_add(observation.offset as u64 * 3)?,
        origin.checked_add(stop as u64 * 3)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{
        cache::TimedSpeech,
        recognize::{Audio, Request, final_reply},
    };

    struct Harness {
        capture: LibraryCapture,
        samples: mpsc::Receiver<Candidate>,
        commands: mpsc::Receiver<Command>,
        _done: mpsc::SyncSender<()>,
    }

    fn harness(n: usize, origin: u64) -> Harness {
        let (tx, samples) = mpsc::sync_channel(QUEUE);
        let (publish, commands) = mpsc::sync_channel(2);
        let (_done, done) = mpsc::sync_channel(1);
        let signals = Arc::new(Signals::default());
        signals
            .library_id
            .set("95046dd6-740d-4bba-808c-858359909e46".into())
            .unwrap();
        Harness {
            capture: LibraryCapture {
                origin,
                target: Arc::new(PathBuf::from(r"C:\approved user's library\archive.db")),
                stop_by: None,
                clocks: Some(
                    (0..n)
                        .map(|_| Clock {
                            observed: origin,
                            uncertain_from: None,
                            pending: None,
                        })
                        .collect(),
                ),
                input_sealed: None,
                samples: Some(tx),
                publication: Some(publish),
                done,
                signals,
                reported_issues: 0,
                reported_timing: 0,
            },
            samples,
            commands,
            _done,
        }
    }

    fn speech(value: i16) -> ConfirmedAudio {
        final_reply(
            Request {
                audio: Audio::Pcm(vec![value; RATE]),
                deadline: Instant::now() + Duration::from_secs(2),
                retain_for_people: true,
            },
            Ok(("fixture speech".into(), None)),
        )
        .voice
        .unwrap()
    }

    #[test]
    fn late_clock_marker_discards_only_its_source_and_verified_stop_releases_other_tail() {
        let origin = 101;
        let second = RATE as u64;
        let first_end = origin + second;
        let last = first_end + second;
        let labels = vec!["Application".to_owned(), "Microphone".to_owned()];
        let Harness {
            mut capture,
            samples,
            ..
        } = harness(2, origin);
        capture.advance(0, first_end);
        capture.offer(0, origin, first_end, speech(12), SpeechBounds::Chunk);
        assert!(samples.try_recv().is_err());
        capture.advance(0, first_end + RECORDER_BLOCK);
        let old = samples.try_recv().unwrap();
        assert_eq!((old.source, old.first, old.end), (0, origin, first_end));
        capture.advance(0, last);
        capture.advance(1, last);
        capture.offer(0, first_end, last, speech(16), SpeechBounds::Chunk);
        capture.offer(1, first_end, last, speech(-32), SpeechBounds::Chunk);
        capture.timing(0, last - 10);
        let warning = capture.take_warning(&labels).unwrap();
        assert!(warning.contains("Application") && !warning.contains("Microphone"));
        assert!(capture.take_warning(&labels).is_none());
        capture.advance(0, last + second);
        assert!(!capture.accepts(0, last, last + second)); // no implicit clock resync
        assert!(samples.try_recv().is_err());
        capture.seal_input(true);
        let mic = samples.try_recv().unwrap();
        assert_eq!((mic.source, mic.first, mic.end), (1, first_end, last));
        assert!(
            mic.audio
                .pcm16(second, 0, second)
                .unwrap()
                .iter()
                .all(|&n| n == -32)
        );
        assert!(samples.try_recv().is_err());
    }

    #[test]
    fn unverified_eof_never_promotes_already_pending_or_late_final_pcm() {
        let Harness {
            mut capture,
            samples,
            ..
        } = harness(1, 0);
        let end = RATE as u64;
        capture.advance(0, end);
        capture.offer(0, 0, end, speech(7), SpeechBounds::Chunk);
        capture.seal_input(false);
        capture.offer(0, 0, end, speech(7), SpeechBounds::Chunk);
        assert!(samples.try_recv().is_err());
        assert_ne!(
            capture.signals.issues.load(Ordering::Relaxed) & UNSETTLED,
            0
        );
    }

    #[test]
    fn full_queue_drops_only_new_examples_and_has_a_separate_stop_slot() {
        let Harness {
            mut capture,
            samples,
            commands,
            _done,
        } = harness(1, 0);
        let second = RATE as u64;
        capture.advance(0, second * 8);
        for i in 0..QUEUE as u64 + 1 {
            capture.offer(
                0,
                i * second,
                (i + 1) * second,
                speech(i as i16),
                SpeechBounds::Chunk,
            );
        }
        let digest = crate::jobs::digest(b"original sealed index".as_slice()).unwrap();
        let result = capture.finish_within(
            Publication {
                index: "only-for-this-test".into(),
                digest: digest.clone(),
            },
            &["App".into()],
            Duration::ZERO,
        );
        assert!(!result.archived);
        let warning = result.warning.unwrap();
        assert!(
            warning.contains("some examples were skipped") && warning.contains("Stop deadline")
        );
        assert!(warning.contains("--existing-library 'C:\\approved user''s library\\archive.db' --archive-id 95046dd6-740d-4bba-808c-858359909e46"));
        assert!(warning.contains(&format!("--index-sha256 {digest}")));
        assert!(matches!(commands.try_recv(), Ok(Command::Publish(_, _))));
        assert_eq!(
            samples.try_iter().map(|c| c.first).collect::<Vec<_>>(),
            (0..QUEUE as u64).map(|i| i * second).collect::<Vec<_>>()
        );
    }

    #[test]
    fn rejects_unmatched_times_and_keeps_gaps_and_distinct_speakers_out_of_examples() {
        let raw = serde_json::json!({"segments":[
            {"text":"One"},{"text":"two."},{"text":"Three"},{"text":"Four"},{"text":" ..."}
        ]});
        let span = |a, b, name: &str, text: &str| TimedSpeech {
            start_frame: a,
            end_frame: b,
            speaker: Some(name.into()),
            text: text.into(),
        };
        let timed = [
            span(101, 24_101, "a", "One"),
            span(24_101, 48_101, "a", "two."),
            span(50_101, 99_101, "a", "Three"),
            span(99_101, 149_101, "b", "Four"),
            span(149_101, 198_101, "b", "b: ..."),
        ];
        assert!(SpeechBounds::from_result(Some(&raw), None, true).is_none());
        assert!(matches!(
            SpeechBounds::from_result(None, None, false),
            Some(SpeechBounds::Chunk)
        ));
        let Some(SpeechBounds::Timed(bounds)) =
            SpeechBounds::from_result(Some(&raw), Some(&timed), true)
        else {
            panic!("lost final times")
        };
        assert_eq!(bounds, [(101, 48_101), (50_101, 99_101), (99_101, 149_101)]);
    }

    #[test]
    fn punctuation_with_a_provider_name_is_not_a_confirmed_voice() {
        let raw =
            serde_json::json!({"segments":[{"start":0.0,"end":2.0,"text":" ...","speaker":"A"}]});
        let spans = crate::live::timed(&raw, "A: ...", 48000, 240000, true).unwrap();
        assert_eq!(spans[0].text, "A: ...");
        let Some(SpeechBounds::Timed(eligible)) =
            SpeechBounds::from_result(Some(&raw), Some(&spans), true)
        else {
            panic!("valid display timing unexpectedly rejected");
        };
        assert!(eligible.is_empty());
        let stripped = serde_json::json!({"text":"A: ..."});
        assert!(SpeechBounds::from_result(Some(&stripped), None, true).is_none());
        assert!(SpeechBounds::from_result(None, None, true).is_none());
    }

    #[test]
    fn stored_bounds_are_original_source_frames_and_pcm_must_match() {
        let input = [3, -5, 8, 10, 11];
        let mut voice = VoiceObservation {
            offset: 1,
            pcm: vec![-5, 8, 10],
            embedding: Vec::new(),
            quality: 1.0,
        };
        assert_eq!(observed_range(101, &input, &voice), Some((104, 113)));
        voice.offset = 2;
        assert!(observed_range(101, &input, &voice).is_none());
        voice.offset = usize::MAX;
        assert!(observed_range(101, &input, &voice).is_none());
    }

    #[test]
    fn stalled_model_cannot_block_index_commit_or_claim_unfinished_voice_work() {
        use std::io::Write;
        let index = std::env::temp_dir().join(format!(
            "{}.segments.jsonl",
            crate::attribution::model::new_id("people_writer_test").unwrap()
        ));
        let mut file = std::fs::File::create_new(&index).unwrap();
        for row in [
            serde_json::json!({"type":"begin","sequence":1,"schema":1,"session":"capture","interval":"optin","sources":["Mic"],"start_frame":100}),
            serde_json::json!({"type":"request","sequence":2,"id":"r","source":"Mic","start_frame":100,"end_frame":48100}),
            serde_json::json!({"type":"speech","sequence":3,"id":"r","source":"Mic","start_frame":100,"end_frame":48100,"text":"confirmed"}),
            serde_json::json!({"type":"end","sequence":4,"cutoff_frame":48100,"speech_entries":1,"gaps":0,"incomplete":false}),
        ] {
            writeln!(file, "{row}").unwrap();
        }
        drop(file);
        let digest = crate::jobs::digest(std::fs::File::open(&index).unwrap()).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let signals = Signals::default();
        store.set_live_write_guard(signals.guard.clone());
        let now = Instant::now();
        signals.guard.set_deadlines(
            now,
            now + Duration::from_secs(2),
            now + Duration::from_secs(3),
        );
        let (tx, commands) = mpsc::sync_channel(2);
        let (ack, _) = mpsc::sync_channel(1);
        tx.try_send(Command::Publish(
            Arc::new(Publication {
                index: index.clone(),
                digest,
            }),
            Instant::now(),
        ))
        .ok()
        .unwrap();
        Writer {
            store: &store,
            session: "capture",
            interval: "optin",
            labels: &["Mic".into()],
            signals: &signals,
        }
        .run(commands, ack, false);
        assert!(signals.imported.load(Ordering::Acquire));
        assert_ne!(signals.issues.load(Ordering::Acquire) & DEADLINE, 0);
        let window = crate::attribution::model::stable_id("live", &["capture", "optin"]);
        let saved = store.latest_transcript(&window).unwrap().unwrap();
        assert_eq!(saved.turns[0].text, "confirmed");
        assert_eq!(saved.turns[0].person_id, None);
        std::fs::remove_file(index).unwrap();
    }
}
