//! Hidden recorder-to-worker transport. Workers that send audio anywhere or change settings
//! start only on an explicit choice; bringing earlier recordings into the library starts itself.
use audio_capture::catchup::{self, Progress};
use audio_capture::transcription_config::{GUI_CONFIG_ENV, GUI_PID_ENV, TranscriptionConfig};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender, TrySendError},
    thread,
};
use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, DETACHED_PROCESS};

fn command() -> Result<Command, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe.with_file_name("transcribe.exe"));
    cmd.creation_flags(DETACHED_PROCESS)
        .env_remove(GUI_PID_ENV)
        .env_remove(GUI_CONFIG_ENV)
        .env_remove("AUDIO_CAPTURE_GRANT_REF")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(cmd)
}

pub(crate) fn control(
    group: &str,
    action: &str,
    grant: Option<&str>,
    input: Value,
) -> Result<Value, String> {
    let mut cmd = command()?;
    if let Some(grant) = grant {
        cmd.env("AUDIO_CAPTURE_GRANT_REF", grant);
    }
    let mut child = cmd
        .args(["control", group, action, "--json", "--input", "-"])
        .spawn()
        .map_err(|e| format!("Cannot start transcribe.exe beside the recorder. {e}"))?;
    let sent = serde_json::to_writer(
        child.stdin.take().ok_or("Missing worker input pipe")?,
        &input,
    );
    if let Err(e) = sent {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("Cannot send the worker request. {e}"));
    }
    // Control returns one bounded page. Do not read an unbounded reply into the GUI process.
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or("Missing worker output pipe")?
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > 2 * 1024 * 1024 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Cannot read a bounded worker response.".into());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let reply: Value = serde_json::from_slice(&bytes).map_err(|_|format!("The worker returned an invalid response ({status}). Check that both executables came from the same package."))?;
    if status.success() && reply["ok"] == true {
        Ok(reply)
    } else {
        Err(reply["error"]["message"]
            .as_str()
            .unwrap_or("The worker could not complete the operation.")
            .to_string())
    }
}

/// An explicit endpoint workflow can still use the older worker. Its prompts and
/// output travel through bounded pipes to native controls.
pub(crate) struct EndpointSession {
    child: Child,
    input: SyncSender<String>,
    pub output: Receiver<Vec<u8>>,
}

impl EndpointSession {
    pub fn start(
        files: Option<&[PathBuf]>,
        config: Option<&TranscriptionConfig>,
    ) -> Result<Self, String> {
        let mut cmd = command()?;
        cmd.env(GUI_PID_ENV, std::process::id().to_string())
            .stderr(Stdio::piped());
        if let Some(files) = files {
            let snapshot = config
                .map(TranscriptionConfig::to_gui_snapshot)
                .transpose()?
                .unwrap_or_default();
            cmd.env(GUI_CONFIG_ENV, snapshot)
                .args(["--guided", "--"])
                .args(files);
        } else {
            cmd.args(["batch-queue", "manage"]);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Cannot start the endpoint worker. {e}"))?;
        let stdout = child.stdout.take().ok_or("Missing worker output")?;
        let stderr = child.stderr.take().ok_or("Missing worker errors")?;
        let mut stdin = child.stdin.take().ok_or("Missing worker input")?;
        let (send, output) = mpsc::sync_channel(32);
        fn drain(mut reader: impl Read, sender: SyncSender<Vec<u8>>) {
            let mut chunk = [0; 4096];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 || sender.send(chunk[..n].to_vec()).is_err() {
                    break;
                }
            }
        }
        let errors = send.clone();
        thread::spawn(move || drain(stdout, send));
        thread::spawn(move || drain(stderr, errors));
        let (input, answers) = mpsc::sync_channel::<String>(2);
        thread::spawn(move || {
            for answer in answers {
                if writeln!(stdin, "{answer}").is_err() || stdin.flush().is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            output,
        })
    }

    pub fn send(&self, answer: String) -> Result<(), String> {
        if answer.chars().any(char::is_control) {
            return Err("Enter one response at a time.".into());
        }
        self.input.try_send(answer).map_err(|e| match e {
            TrySendError::Full(_) => {
                "Wait for the next question before sending another reply.".into()
            }
            TrySendError::Disconnected(_) => "The endpoint worker has finished.".into(),
        })
    }

    pub fn done(&mut self) -> Result<Option<bool>, String> {
        self.child
            .try_wait()
            .map(|s| s.map(|s| s.success()))
            .map_err(|e| e.to_string())
    }
}

impl Drop for EndpointSession {
    fn drop(&mut self) {
        // Close a pending interactive session even if it is waiting on input.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
    }
}

/// The worker that brings earlier recordings and transcripts into the library. It reads
/// the user's files in place, writes only the library and yields to everything else.
pub(crate) struct CatchUp {
    child: Child,
    progress: Receiver<Progress>,
}

impl CatchUp {
    /// `people` also builds voice evidence from what it brings in.
    pub(crate) fn start(
        target: &crate::native_live::ArchiveTarget,
        people: bool,
    ) -> Result<Self, String> {
        let mut cmd = command()?;
        cmd.creation_flags(DETACHED_PROCESS | BELOW_NORMAL_PRIORITY_CLASS)
            .stdin(Stdio::null())
            .args([catchup::COMMAND, "--json", "--existing-library"])
            .arg(&target.path)
            .arg("--archive-id")
            .arg(&target.id);
        if people {
            cmd.arg("--people");
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Cannot start transcribe.exe beside Audio Capture. {e}"))?;
        let output = child.stdout.take().ok_or("Missing worker output pipe")?;
        let (send, progress) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if let Some(step) = Progress::parse(&line)
                    && send.send(step).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self { child, progress })
    }

    /// The newest queued step. Exit and stdout EOF can arrive on different ticks.
    pub(crate) fn poll(&mut self) -> (Option<Progress>, bool) {
        let mut newest = None;
        loop {
            match self.progress.try_recv() {
                Ok(step) => newest = Some(step),
                Err(mpsc::TryRecvError::Empty) => return (newest, false),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return (newest, matches!(self.child.try_wait(), Ok(Some(_))));
                }
            }
        }
    }

    pub(crate) fn stop(&mut self) -> std::io::Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill()?;
            self.child.wait()?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn from_test_child(child: Child) -> Self {
        Self {
            child,
            progress: mpsc::channel().1,
        }
    }
}

impl Drop for CatchUp {
    fn drop(&mut self) {
        // Every item is committed whole, so the next run continues where this one stopped.
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catch_up_delivers_last_row_even_when_stdout_lags_behind_process_exit() {
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        let (send, progress) = mpsc::channel();
        let mut job = CatchUp { child, progress };
        send.send(Progress::default()).unwrap();
        let (first, finished) = job.poll();
        assert_eq!(first.unwrap().phase, catchup::Phase::Scanning);
        assert!(!finished);

        let last = Progress {
            phase: catchup::Phase::Done,
            recordings: 1,
            ..Default::default()
        };
        send.send(last.clone()).unwrap();
        drop(send);
        assert_eq!(job.poll(), (Some(last), true));
    }
}
