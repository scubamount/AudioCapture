use super::archive::Segment;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT,
};
use windows::core::PCWSTR;

#[derive(Clone)]
pub(super) struct Clip {
    pub path: PathBuf,
    pub offset: i64,
}

pub(super) fn locate(
    segments: &[Segment],
    source: Option<&str>,
    moment: i64,
) -> Result<Clip, String> {
    let mut rows = segments.iter().filter(|s| {
        source.is_none_or(|id| id == s.source_id)
            && s.start_ms <= moment
            && moment < s.start_ms.saturating_add(s.duration_ms)
    });
    let first = rows
        .next()
        .ok_or("No playable segment covers this passage. A transcript-only import has no audio.")?;
    if rows.any(|s| s.path != first.path || s.start_ms != first.start_ms) {
        return Err("Choose a source or a passage before opening the player.".into());
    }
    let path = Path::new(&first.path);
    fn disk(path: &Path) -> bool {
        matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))
            && path.is_absolute()
    }
    if !disk(path) {
        return Err("Playback requires a local audio file.".into());
    }
    let resolved = std::fs::canonicalize(path)
        .map_err(|_| "No playable file exists at the recorded location.")?;
    if !disk(&resolved) {
        return Err("Playback requires a local audio file.".into());
    }
    let mut header = [0u8; 12];
    let mut f = File::open(&resolved).map_err(|e| e.to_string())?;
    if !f.metadata().is_ok_and(|m| m.is_file())
        || f.read_exact(&mut header).is_err()
        || !(header.starts_with(b"RIFF") && &header[8..] == b"WAVE"
            || header.starts_with(b"OggS")
            || header.starts_with(b"fLaC")
            || header.starts_with(b"ID3")
            || header[0] == 0xff && header[1] & 0xe0 == 0xe0
            || &header[4..8] == b"ftyp")
    {
        return Err("No playable audio in this segment. Sample rows contain metadata only.".into());
    }
    Ok(Clip {
        path: path.to_owned(),
        offset: moment - first.start_ms,
    })
}

pub(super) struct Playback {
    _stop: Sender<()>,
    pub updates: Receiver<String>,
}
impl Clip {
    pub fn play(&self) -> Result<Playback, String> {
        let clip = self.clone();
        let (stop, closing) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("archive-player".into())
            .spawn(move || {
                if let Err(e) = clip.run(closing, &tx) {
                    let _ = tx.send(format!("Playback unavailable: {e}"));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Playback {
            _stop: stop,
            updates: rx,
        })
    }
    fn run(&self, stop: Receiver<()>, status: &Sender<String>) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() }
            }
        }
        struct Media;
        impl Drop for Media {
            fn drop(&mut self) {
                let _ = unsafe { MFShutdown() };
            }
        }
        struct Engine(IMFPMediaPlayer);
        impl Drop for Engine {
            fn drop(&mut self) {
                let _ = unsafe { self.0.Shutdown() };
            }
        }
        let path: Vec<_> = self.path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| e.to_string())?;
            let _com = Com;
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| e.to_string())?;
            let _mf = Media;
            let mut player = None;
            MFPCreateMediaPlayer(
                PCWSTR::null(),
                false,
                MFP_OPTION_NONE,
                None,
                None,
                Some(&mut player),
            )
            .map_err(|e| e.to_string())?;
            let engine = Engine(player.ok_or("Media player unavailable")?);
            let mut item = None;
            engine
                .0
                .CreateMediaItemFromURL(PCWSTR(path.as_ptr()), true, 0, Some(&mut item))
                .map_err(|e| e.to_string())?;
            let item = item.ok_or("File format unavailable")?;
            let start = PROPVARIANT::from(
                self.offset
                    .checked_mul(10_000)
                    .ok_or("Invalid seek position")?,
            );
            item.SetStartStopPosition(Some(&MFP_POSITIONTYPE_100NS), Some(&start), None, None)
                .map_err(|e| e.to_string())?;
            engine.0.SetMediaItem(&item).map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while engine.0.GetState().map_err(|e| e.to_string())? == MFP_MEDIAPLAYER_STATE_EMPTY {
                if !matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err("The local decoder did not open the segment.".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if !matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
                return Ok(());
            }
            engine.0.Play().map_err(|e| e.to_string())?;
            let mut started = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(
                stop.recv_timeout(Duration::from_millis(80)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let state = engine.0.GetState().map_err(|e| e.to_string())?;
                if !started && state == MFP_MEDIAPLAYER_STATE_PLAYING {
                    started = true;
                    let _ = status.send("Playing selected segment.".into());
                } else if started && state != MFP_MEDIAPLAYER_STATE_PLAYING {
                    let _ = status.send("Playback finished.".into());
                    break;
                } else if !started && Instant::now() >= deadline {
                    return Err("The audio output did not start.".into());
                }
            }
        }
        Ok(())
    }
}

// A voice example has no file path. Only an explicit Listen command creates a
// request. The UI consumes its private receiver, never a posted HWND/pointer.
use std::cell::UnsafeCell;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Weak};
use windows_sys::Win32::Media::Audio::{
    HWAVEOUT, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, waveOutClose, waveOutOpen, waveOutPrepareHeader,
    waveOutReset, waveOutUnprepareHeader, waveOutWrite,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const MAX_WAV: usize = 44 + 3 * 16_000 * 2;

pub(super) struct VoiceRequest {
    _job: Arc<OwnedHandle>,
    pub result: Receiver<Result<Vec<u8>, String>>,
}

impl VoiceRequest {
    pub fn start(
        path: PathBuf,
        archive_id: String,
        id: String,
        focus: bool,
    ) -> Result<Self, String> {
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let job = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw) });
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let launching = Arc::downgrade(&job);
        let (done, result) = mpsc::channel();
        std::thread::Builder::new()
            .name("people-clip".into())
            .spawn(move || {
                let _ = done.send(fetch_voice(launching, path, archive_id, id, focus));
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { _job: job, result })
    }
}

fn read_bounded(stream: impl Read, max: usize) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    stream
        .take(max as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() > max {
        return Err("The clip worker exceeded its output bound.".into());
    }
    Ok(data)
}

fn fetch_voice(
    launching: Weak<OwnedHandle>,
    archive: PathBuf,
    archive_id: String,
    id: String,
    focus: bool,
) -> Result<Vec<u8>, String> {
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("transcribe.exe");
    let mut cmd = Command::new(exe);
    cmd.args(["people-clip", "--archive"])
        .arg(archive)
        .arg("--archive-id")
        .arg(archive_id)
        .arg("--id")
        .arg(id)
        .creation_flags(CREATE_NO_WINDOW)
        .env_remove(crate::transcription_config::GUI_CONFIG_ENV)
        .env_remove(crate::transcription_config::GUI_PID_ENV)
        .env_remove("AUDIO_CAPTURE_GRANT_REF")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if focus {
        cmd.arg("--focus");
    }
    // If the selection, page, or window goes away during launch, closing our
    // final reference immediately after assignment also cancels this child.
    let job = launching.upgrade().ok_or("Listening cancelled.")?;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot open transcribe.exe beside the recorder: {e}"))?;
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
        let error = std::io::Error::last_os_error();
        // An immediate CLI error can exit before job assignment. Its bounded
        // stderr is still the useful diagnosis, and there is no child to cancel.
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Cannot supervise the local clip worker: {error}"));
        }
    }
    drop(job);
    let stdout = child.stdout.take().expect("stdout configured as piped");
    let stderr = child.stderr.take().expect("stderr configured as piped");
    std::thread::scope(|scope| {
        let diagnostics = scope.spawn(move || read_bounded(stderr, 8192));
        let wav = read_bounded(stdout, MAX_WAV);
        if wav.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let error = diagnostics
            .join()
            .map_err(|_| "Could not read clip diagnostics.")??;
        if !status.success() {
            let error = String::from_utf8_lossy(&error);
            return Err(if error.trim().is_empty() {
                format!("The local clip worker exited with {status}.")
            } else {
                error.trim().to_owned()
            });
        }
        wav
    })
}

struct VoiceBuffer {
    _wav: Vec<u8>,
    header: UnsafeCell<WAVEHDR>,
}

/// One device/one buffer. Stop cannot interrupt a newer request or a system
/// sound. The driver borrows the heap allocations, never the movable UI state.
pub(super) struct VoiceOutput {
    device: HWAVEOUT,
    buffer: Option<Box<VoiceBuffer>>,
    prepared: bool,
}

impl VoiceOutput {
    pub fn play(mut wav: Vec<u8>) -> Result<Self, String> {
        if !(46..=MAX_WAV).contains(&wav.len())
            || wav.len() % 2 != 0
            || &wav[..4] != b"RIFF"
            || &wav[8..16] != b"WAVEfmt "
            || wav[4..8] != ((wav.len() - 8) as u32).to_le_bytes()
            || wav[16..20] != 16u32.to_le_bytes()
            || wav[20..22] != 1u16.to_le_bytes()  // linear PCM
            || wav[22..24] != 1u16.to_le_bytes()  // mono
            || wav[24..28] != 16_000u32.to_le_bytes()
            || wav[28..32] != 32_000u32.to_le_bytes()
            || wav[32..34] != 2u16.to_le_bytes()  // block alignment
            || wav[34..36] != 16u16.to_le_bytes()
            || &wav[36..40] != b"data"
            || wav[40..44] != ((wav.len() - 44) as u32).to_le_bytes()
        {
            return Err("The worker did not return a valid bounded 16 kHz mono PCM16 WAV.".into());
        }
        let format = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 1,
            nSamplesPerSec: 16_000,
            nAvgBytesPerSec: 32_000,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let header = WAVEHDR {
            lpData: wav[44..].as_mut_ptr(),
            dwBufferLength: (wav.len() - 44) as u32,
            ..unsafe { std::mem::zeroed() }
        };
        let buffer = Box::new(VoiceBuffer {
            _wav: wav,
            header: UnsafeCell::new(header),
        });
        let ptr = buffer.header.get();
        let mut device = std::ptr::null_mut();
        let code = unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &format, 0, 0, 0) };
        if code != 0 {
            return Err(format!(
                "No available audio output (Windows audio error {code})."
            ));
        }
        let mut output = Self {
            device,
            buffer: Some(buffer),
            prepared: false,
        };
        let n = size_of::<WAVEHDR>() as u32;
        let code = unsafe { waveOutPrepareHeader(device, ptr, n) };
        if code != 0 {
            return Err(format!(
                "Cannot prepare voice playback (Windows audio error {code})."
            ));
        }
        output.prepared = true;
        let code = unsafe { waveOutWrite(device, ptr, n) };
        if code != 0 {
            return Err(format!(
                "Cannot start voice playback (Windows audio error {code})."
            ));
        }
        Ok(output)
    }

    pub fn finished(&mut self) -> bool {
        // Unprepare succeeds only once WinMM has returned the buffer.
        if self.prepared {
            let ptr = self
                .buffer
                .as_ref()
                .expect("prepared voice buffer")
                .header
                .get();
            self.prepared =
                unsafe { waveOutUnprepareHeader(self.device, ptr, size_of::<WAVEHDR>() as u32) }
                    != 0;
        }
        !self.prepared
    }
}

impl Drop for VoiceOutput {
    fn drop(&mut self) {
        if self.prepared {
            unsafe { waveOutReset(self.device) };
            if !self.finished() {
                // A failed driver must not keep a pointer into freed memory.
                std::mem::forget(self.buffer.take());
            }
        }
        unsafe { waveOutClose(self.device) };
    }
}
