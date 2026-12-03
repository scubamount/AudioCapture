//! Only the durable lane returns journalable results. A local first pass is expendable.
use super::{CancelEvent, hypothesis::Key, ingest::RATE};
use crate::{jobs, local_asr, model_pack, transport};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

pub(super) struct EndpointRecognizer {
    pub endpoint: transport::Endpoint,
    pub model: String,
    pub key: Option<String>,
    pub language: Option<String>,
    pub timestamps: bool,
    pub provider: Option<transport::ProviderProfile>,
    pub cancel: Option<Arc<CancelEvent>>,
}

const WAV_HEADER_BYTES: usize = 44;
pub(super) enum Audio {
    Pcm(Vec<i16>),
    Wav(Vec<u8>),
}
impl Audio {
    pub fn prepare(pcm: Vec<i16>, local: bool) -> Result<(Self, String), String> {
        if local {
            let bytes: Vec<_> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
            let hash = jobs::digest(bytes.as_slice())?;
            Ok((Self::Pcm(pcm), hash))
        } else {
            let wav = wav(pcm);
            let hash = jobs::digest(wav.as_slice())?;
            Ok((Self::Wav(wav), hash))
        }
    }
}

/// The durable recognizer returns this owned buffer only for admitted, timely
/// speech. A first pass never hands PCM back to the caller.
pub(super) struct ConfirmedAudio(Audio);

impl ConfirmedAudio {
    pub fn pcm16(&self, frames: u64, offset: u64, length: u64) -> Option<Vec<i16>> {
        let frames = usize::try_from(frames).ok()?;
        if frames > super::ingest::CHUNK {
            return None;
        }
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(length).ok()?)?;
        if end > frames {
            return None;
        }
        // Each output sample owns three real frames. In contrast to ASR, do
        // not fill a fractional tail or claim it in the evidence clock.
        let average =
            |a: i16, b: i16, c: i16| ((i32::from(a) + i32::from(b) + i32::from(c)) / 3) as i16;
        match &self.0 {
            Audio::Pcm(pcm) if pcm.len() == frames => Some(
                pcm[start..end]
                    .chunks_exact(3)
                    .map(|s| average(s[0], s[1], s[2]))
                    .collect(),
            ),
            Audio::Wav(wav) if wav.len() == WAV_HEADER_BYTES + frames * 2 => Some(
                wav[WAV_HEADER_BYTES + start * 2..WAV_HEADER_BYTES + end * 2]
                    .chunks_exact(6)
                    .map(|s| {
                        average(
                            i16::from_le_bytes([s[0], s[1]]),
                            i16::from_le_bytes([s[2], s[3]]),
                            i16::from_le_bytes([s[4], s[5]]),
                        )
                    })
                    .collect(),
            ),
            _ => None,
        }
    }
}

pub(super) struct Request {
    pub audio: Audio,
    pub deadline: Instant,
    pub retain_for_people: bool,
}
type Chunk = Result<(String, Option<serde_json::Value>), String>;
pub(super) struct Reply {
    pub result: Chunk,
    pub voice: Option<ConfirmedAudio>,
}

pub(super) fn final_reply(request: Request, result: Chunk) -> Reply {
    let voice = (request.retain_for_people
        && Instant::now() < request.deadline
        && result
            .as_ref()
            .is_ok_and(|(text, _)| local_asr::has_spoken_text(text)))
    .then(|| ConfirmedAudio(request.audio));
    Reply { result, voice }
}

pub(super) struct Service {
    pub send: SyncSender<Request>,
    pub recv: Receiver<Reply>,
    pub local: bool,
    pub speculation: Option<Speculation>,
}
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

// A single owner pairs the response with its key. There is no speculative
// queue behind an in-flight job, and no shared lock with the durable decoder.
pub(super) struct Speculation {
    send: SyncSender<(Vec<i16>, Instant)>,
    recv: Receiver<Option<String>>,
    stop: Arc<AtomicBool>,
    in_flight: Option<Key>,
    closed: bool,
}

impl Speculation {
    fn start(
        mut decoder: local_asr::LocalRecognizer,
        cancel: Option<Arc<CancelEvent>>,
    ) -> Option<Self> {
        Self::spawn(cancel, move |pcm, running| {
            let segments = decoder
                .recognize_while(pcm, local_asr::WindowKind::Live, running)
                .ok()?;
            local_chunk(segments, pcm.len() * 3, false)
                .ok()
                .map(|(text, _)| text)
        })
    }

    fn spawn(
        cancel: Option<Arc<CancelEvent>>,
        mut decode: impl FnMut(&[i16], &dyn Fn() -> bool) -> Option<String> + Send + 'static,
    ) -> Option<Self> {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };

        // Dense GEMM, softmax and layer normalization use the current Rayon
        // registry. Lower the actual executor's priority, not just a caller's.
        // Candle also has its own global pool for some large elementwise ops;
        // those are not confined by Rayon. Never change process-wide settings.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .thread_name(|_| "live-first-pass".into())
            .panic_handler(|_| {
                // Rayon otherwise aborts the process on a spawned task panic.
                // Unwinding closes only this mailbox; the durable lane stays up.
                let _ = std::io::Write::write_all(
                    &mut std::io::stderr().lock(),
                    b"Optional first-pass recognition ended unexpectedly.\n",
                );
            })
            .build()
            .ok()?;
        if !pool.install(|| unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) != 0
        }) {
            return None;
        }
        let (send, requests) = sync_channel::<(Vec<i16>, Instant)>(1);
        let (responses, recv) = sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::clone(&stop);
        // The spawned job keeps its registry alive until the input disconnects.
        pool.spawn(move || {
            while let Ok((pcm, deadline)) = requests.recv() {
                let running = || {
                    !interrupted.load(Ordering::Relaxed)
                        && Instant::now() < deadline
                        && !cancel.as_deref().is_some_and(CancelEvent::signaled)
                };
                let text = if running() {
                    decode(&pcm, &running).filter(|_| running())
                } else {
                    None
                };
                if responses.send(text).is_err() {
                    break;
                }
            }
        });
        Some(Self {
            send,
            recv,
            stop,
            in_flight: None,
            closed: false,
        })
    }

    pub fn available(&self) -> bool {
        !self.closed && self.in_flight.is_none()
    }

    pub fn offer(&mut self, key: Key, pcm48: &[i16]) -> bool {
        if !self.available() {
            return false;
        }
        // Downsample straight from the borrowed prefix. Never copy the full
        // source-rate buffer or compute a journal identity for a first pass.
        self.stop.store(false, Ordering::Relaxed);
        match self
            .send
            .try_send((local_pcm(pcm48), Instant::now() + REQUEST_TIMEOUT))
        {
            Ok(()) => {
                self.in_flight = Some(key);
                true
            }
            Err(std::sync::mpsc::TrySendError::Full(_)) => false,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                self.closed = true;
                false
            }
        }
    }

    pub fn interrupt(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn poll(&mut self, is_current: impl FnOnce(Key) -> bool) -> Option<(Key, String)> {
        let key = self.in_flight?;
        let current = is_current(key);
        if !current {
            self.interrupt();
        }
        let text = match self.recv.try_recv() {
            Ok(text) => text,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.closed = true;
                None
            }
        };
        self.in_flight = None;
        // Interruption stops computing, not delivery of a completed reply.
        // Another source may have started a durable job since this was sent.
        // Only the original core's identity decides if it can still be shown.
        text.filter(|text| current && !text.is_empty())
            .map(|text| (key, text))
    }
}

impl Drop for Speculation {
    fn drop(&mut self) {
        // Do not wait for a decoder kernel during Stop or error cleanup.
        self.interrupt();
    }
}

// A single four-second response must fit the per-event journal budget, even when
// control characters expand in JSON and timed segments repeat the raw words.
const MAX_CHUNK_TEXT_BYTES: usize = 128 * 1024;

fn parse_chunk(reply: &transport::Response) -> Chunk {
    let result = jobs::parse_response(reply)?;
    check_text_size(&result.0)?;
    if local_asr::has_spoken_text(&result.0) {
        Ok(result)
    } else {
        // Complete this request with no words, not a gap or a standalone timestamp.
        Ok((String::new(), None))
    }
}

fn check_text_size(text: &str) -> Result<(), String> {
    if text.len() > MAX_CHUNK_TEXT_BYTES {
        Err("Recognition text exceeds the live chunk limit".into())
    } else {
        Ok(())
    }
}

impl Service {
    pub fn endpoint(config: EndpointRecognizer) -> Result<Self, String> {
        Self::start(false, move || {
            let recognize = move |req: &Request| {
                let Audio::Wav(wav) = &req.audio else {
                    return Err("Expected live endpoint WAV".into());
                };
                transport::transcribe_wav(
                    &config.endpoint,
                    &config.model,
                    config.key.as_deref(),
                    config.language.as_deref(),
                    wav,
                    config.timestamps,
                    config.provider,
                    req.deadline,
                    &|| config.cancel.as_deref().is_some_and(CancelEvent::signaled),
                )
                .map_err(|e| {
                    if e.may_have_been_processed {
                        format!("Remote outcome unknown: {e}")
                    } else {
                        e.to_string()
                    }
                })
                .and_then(|reply| parse_chunk(&reply))
            };
            Ok((recognize, None))
        })
    }

    pub fn local(timestamps: bool, cancel: Option<Arc<CancelEvent>>) -> Result<Self, String> {
        Self::start(true, move || {
            let pack = model_pack::verified().map_err(|e| {
                format!("Local live transcription requires a verified Whisper base.en model pack. Set up the model in Local transcription. {e}")
            })?;
            let mut recognizer = local_asr::LocalRecognizer::load(pack.path())?;
            let speculation = Speculation::start(recognizer.fork(), cancel.clone());
            let recognize = move |req: &Request| {
                let Audio::Pcm(pcm) = &req.audio else {
                    return Err("Expected live local PCM".into());
                };
                let _verified_pack = &pack;
                let check = || {
                    if cancel.as_deref().is_some_and(CancelEvent::signaled) {
                        Err("Local recognition was cancelled")
                    } else if Instant::now() >= req.deadline {
                        Err("Local recognition timed out")
                    } else {
                        Ok(())
                    }
                };
                check()?;
                let segments =
                    recognizer.recognize(&local_pcm(pcm), local_asr::WindowKind::Live)?;
                check()?;
                local_chunk(segments, pcm.len(), timestamps)
            };
            Ok((recognize, speculation))
        })
    }

    fn start<R: FnMut(&Request) -> Chunk>(
        local: bool,
        setup: impl FnOnce() -> Result<(R, Option<Speculation>), String> + Send + 'static,
    ) -> Result<Self, String> {
        let (send, requests) = sync_channel::<Request>(1);
        let (responses, recv) = sync_channel(1);
        let (started, ready) = sync_channel(1);
        std::thread::Builder::new()
            .name("live-recognition".into())
            .spawn(move || {
                let (mut recognize, speculation) = match setup() {
                    Ok(lanes) => lanes,
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                if started.send(Ok(speculation)).is_err() {
                    return;
                }
                while let Ok(req) = requests.recv() {
                    let result = recognize(&req);
                    if responses.send(final_reply(req, result)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("Cannot start live recognition: {e}"))?;
        let speculation = ready
            .recv()
            .map_err(|_| "Live recognition initialization ended")??;
        Ok(Self {
            send,
            recv,
            local,
            speculation,
        })
    }
}

fn local_chunk(segments: Vec<local_asr::Segment>, source_frames: usize, timestamps: bool) -> Chunk {
    if segments.is_empty() {
        // Same successful, timestamp-free completion as a no-word endpoint reply.
        return Ok((String::new(), None));
    }
    let text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    check_text_size(&text)?;
    let raw = timestamps.then(|| {
        let source_seconds = source_frames as f64 / RATE as f64;
        let segments: Vec<_> = segments
            .into_iter()
            .map(|s| {
                serde_json::json!({
                    "start": s.start_ms as f64 / 1_000.0,
                    "end": (s.end_ms as f64 / 1_000.0).min(source_seconds),
                    "text": s.text,
                })
            })
            .collect();
        serde_json::json!({"segments": segments})
    });
    Ok((text, raw))
}

fn local_pcm(pcm: &[i16]) -> Vec<i16> {
    // Chunks already stop at source boundaries and gaps. Do not borrow samples
    // across a boundary to finish the last 48 kHz triple.
    pcm.chunks(3)
        .map(|group| {
            (group.iter().copied().map(i32::from).sum::<i32>() / group.len() as i32) as i16
        })
        .collect()
}

fn wav(pcm: Vec<i16>) -> Vec<u8> {
    let bytes = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(WAV_HEADER_BYTES + bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(bytes + 36).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&48000u32.to_le_bytes());
    wav.extend_from_slice(&96000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&bytes.to_le_bytes());
    for sample in pcm {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_first_pass_never_occupies_the_durable_mailbox_or_revives_on_cancel() {
        use rayon::prelude::*;
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let (entered, held_request) = sync_channel(1);
        let (release, held) = sync_channel(1);
        let lane = Speculation::spawn(None, move |pcm, _| {
            let worker = std::thread::current().id();
            let private_worker = (0..32).into_par_iter().all(|_| {
                rayon::current_num_threads() == 1
                    && std::thread::current().id() == worker
                    && unsafe { GetThreadPriority(GetCurrentThread()) }
                        == THREAD_PRIORITY_BELOW_NORMAL
            });
            entered.send((pcm.to_vec(), private_worker)).unwrap();
            held.recv().unwrap();
            Some("obsolete".into())
        })
        .unwrap();
        let mut service = Service::start(true, move || {
            Ok((
                |req: &Request| {
                    let Audio::Pcm(pcm) = &req.audio else {
                        panic!("expected durable PCM")
                    };
                    assert_eq!(pcm.as_slice(), [1, 2, 3, 4, 5, 6]);
                    Ok(("confirmed".to_owned(), None))
                },
                Some(lane),
            ))
        })
        .unwrap();
        let lane = service.speculation.as_mut().unwrap();
        let key = Key {
            source: 1,
            first: 143,
        };
        assert!(lane.offer(key, &[3, 6, 9]));
        assert_eq!(
            held_request.recv_timeout(Duration::from_secs(2)).unwrap(),
            (vec![6], true)
        );
        assert!(!lane.offer(
            Key {
                source: 0,
                first: 143
            },
            &[9]
        ));
        lane.interrupt();
        assert!(
            service
                .send
                .try_send(Request {
                    audio: Audio::Pcm(vec![1, 2, 3, 4, 5, 6]),
                    deadline: Instant::now() + REQUEST_TIMEOUT,
                    retain_for_people: false,
                })
                .is_ok()
        );
        let result = service
            .recv
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .result
            .unwrap();
        assert_eq!(result.0, "confirmed");
        release.send(()).unwrap();
        assert_eq!(
            lane.recv.recv_timeout(Duration::from_secs(2)).unwrap(),
            None
        );
    }

    #[test]
    fn completed_mic_reply_survives_app_dispatch_but_not_its_own_seal() {
        use crate::live::{
            hypothesis::Hypotheses,
            ingest::{CHUNK, Source},
        };

        let key = Key {
            source: 1,
            first: 143,
        };
        for seal_mic in [false, true] {
            let mut tracks = [
                Source::new(0, key.first, false),
                Source::new(1, key.first, false),
            ];
            let mut pieces = Vec::new();
            tracks[1]
                .audio(key.first, &vec![21; CHUNK / 2], &mut pieces)
                .unwrap();
            let (first, pcm) = tracks[1].take_prefix().unwrap();
            assert_eq!(first, key.first);
            let (send, _requests) = sync_channel(1);
            let (reply, recv) = sync_channel(1);
            let mut lane = Speculation {
                send,
                recv,
                stop: Arc::new(AtomicBool::new(false)),
                in_flight: None,
                closed: false,
            };
            assert!(lane.offer(key, pcm));
            let mut hypotheses = Hypotheses::default();
            hypotheses.offered(key);
            reply.send(Some("microphone".into())).unwrap();

            if seal_mic {
                tracks[1].seal(&mut pieces);
            } else {
                tracks[0]
                    .audio(key.first, &vec![12; CHUNK], &mut pieces)
                    .unwrap();
            }
            assert_eq!(pieces[0].source, if seal_mic { 1 } else { 0 });
            lane.interrupt(); // The durable piece dispatches before the next preview poll.
            let delivered = lane.poll(|key| hypotheses.current(key, &tracks));
            assert_eq!(delivered, (!seal_mic).then(|| (key, "microphone".into())));
            assert!(lane.available());
        }
    }

    #[test]
    fn local_pcm_decimates_bounded_chunks_without_dropping_a_short_tail() {
        let chunk = [i16::MAX, i16::MAX, i16::MAX, -12, -6, 0, 3, 7];
        assert_eq!(local_pcm(&chunk), [i16::MAX, -6, 5]);
        assert_eq!(local_pcm(&[i16::MIN]), [i16::MIN]);
        assert_eq!(
            local_pcm(&vec![0; super::super::ingest::CHUNK]).len(),
            64_000
        );
    }

    #[test]
    fn evidence_requires_timely_definitive_words_and_exact_real_frames() {
        let pcm = vec![i16::MIN, i16::MAX, 7, -6, -9, -12, i16::MAX];
        let future = Instant::now() + REQUEST_TIMEOUT;
        let past = Instant::now() - Duration::from_millis(1);
        for (keep, deadline, result) in [
            (false, future, Ok(("yes".into(), None))),
            (true, future, Ok((String::new(), None))),
            (true, future, Ok((" … ".into(), None))),
            (true, future, Err("recognition failed".into())),
            (true, past, Ok(("late result".into(), None))),
        ] {
            let request = Request {
                audio: Audio::Pcm(pcm.clone()),
                deadline,
                retain_for_people: keep,
            };
            assert!(final_reply(request, result).voice.is_none());
        }
        for audio in [Audio::Wav(wav(pcm.clone())), Audio::Pcm(pcm)] {
            let request = Request {
                audio,
                deadline: future,
                retain_for_people: true,
            };
            let voice = final_reply(request, Ok(("yes".into(), None)))
                .voice
                .unwrap();
            assert_eq!(voice.pcm16(7, 0, 7), Some(vec![2, -9]));
            assert_eq!(voice.pcm16(7, 3, 4), Some(vec![-9]));
            assert_eq!(voice.pcm16(7, 4, 4), None);
            assert_eq!(voice.pcm16(6, 0, 6), None);
            assert_eq!(voice.pcm16(8, 0, 8), None);
        }
    }

    #[test]
    fn local_chunk_keeps_text_when_timing_is_off_and_clamps_to_source_frames() {
        let segments = || {
            vec![
                crate::local_asr::Segment {
                    start_ms: 0,
                    end_ms: 20,
                    text: "Hello".into(),
                },
                crate::local_asr::Segment {
                    start_ms: 20,
                    end_ms: 101,
                    text: "world.".into(),
                },
            ]
        };
        let frames = 4_801;
        assert_eq!(
            local_chunk(segments(), frames, false).unwrap(),
            ("Hello world.".into(), None)
        );
        let (text, raw) = local_chunk(segments(), frames, true).unwrap();
        assert_eq!(text, "Hello world.");
        assert_eq!(
            raw.unwrap()["segments"][1]["end"].as_f64(),
            Some(4801.0 / 48000.0)
        );
    }

    #[test]
    fn full_local_people_window_uses_whisper_bounds_without_a_timestamp_switch() {
        use crate::live::{ingest::CHUNK, options, people::SpeechBounds, timed};
        let base = [
            "--local",
            "--confirmed",
            "--source",
            "Application",
            "--output-dir",
            "text",
        ];
        let ordinary = options(base.into_iter().map(Into::into)).unwrap();
        let people = options(
            base.into_iter()
                .chain([
                    "--archive-to",
                    r"C:\selected\library.db",
                    "--remember-people",
                ])
                .map(Into::into),
        )
        .unwrap();
        let first = 53;
        let segments = || {
            vec![local_asr::Segment {
                start_ms: 750,
                end_ms: 2_750,
                text: "Final supported words.".into(),
            }]
        };
        let (plain_text, plain_times) =
            local_chunk(segments(), CHUNK, ordinary.timestamps).unwrap();
        let (text, times) = local_chunk(segments(), CHUNK, people.timestamps).unwrap();
        assert!(plain_times.is_none());
        assert_eq!(plain_text, text);
        let raw = times.unwrap();
        let spans = timed(&raw, &text, first, first + CHUNK as u64, false).unwrap();
        let Some(SpeechBounds::Timed(bounds)) =
            SpeechBounds::from_result(Some(&raw), Some(&spans), people.timestamps)
        else {
            panic!("lost ordinary four-second capture's supported turn bounds");
        };
        assert_eq!(bounds, [(first + 36_000, first + 132_000)]);
        assert_eq!((spans[0].start_frame, spans[0].end_frame), bounds[0]);
    }

    #[test]
    fn unsupported_audio_completes_with_neither_words_nor_timestamps() {
        for timestamps in [true, false] {
            assert_eq!(
                local_chunk(Vec::new(), 48_000, timestamps).unwrap(),
                (String::new(), None)
            );
        }
    }

    #[test]
    fn oversized_text_is_a_chunk_failure_before_journaling() {
        let reply = transport::Response {
            content_type: "text/plain".into(),
            body: vec![b'x'; MAX_CHUNK_TEXT_BYTES + 1],
        };
        assert!(parse_chunk(&reply).is_err());
    }
    #[test]
    fn memory_wav_preserves_every_sample() {
        let audio = wav(vec![-32768, 0, 32767]);
        assert_eq!(audio.len(), 50);
        assert_eq!(&audio[0..4], b"RIFF");
        assert_eq!(&audio[24..28], &48000u32.to_le_bytes());
        assert_eq!(&audio[40..44], &6u32.to_le_bytes());
        assert_eq!(&audio[44..], &[0, 128, 0, 0, 255, 127]);
    }
}
