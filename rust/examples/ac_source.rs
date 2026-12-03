//! Test source for the continuous-capture restart check.
//!
//! Plays an ultrasonic loop so the recorder has a live process audio session
//! without an audible signal. Run two instances with the same image name to
//! exercise source replacement.

use std::f32::consts::TAU;
use std::io::Write;
use std::time::Duration;

use windows_sys::Win32::Media::Audio::{
    PlaySoundW, SND_ASYNC, SND_FILENAME, SND_LOOP, SND_NODEFAULT,
};

const RATE: u32 = 48_000;
const FREQUENCY: f32 = 22_000.0;

fn write_quiet_tone(path: &std::path::Path) -> std::io::Result<()> {
    let frames = RATE;
    let mut data = Vec::with_capacity(44 + frames as usize * 4);
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(36 + frames * 4).to_le_bytes());
    data.extend_from_slice(b"WAVEfmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&2u16.to_le_bytes());
    data.extend_from_slice(&RATE.to_le_bytes());
    data.extend_from_slice(&(RATE * 4).to_le_bytes());
    data.extend_from_slice(&4u16.to_le_bytes());
    data.extend_from_slice(&16u16.to_le_bytes());
    data.extend_from_slice(b"data");
    data.extend_from_slice(&(frames * 4).to_le_bytes());
    for frame in 0..frames {
        let sample = ((frame as f32 / RATE as f32) * FREQUENCY * TAU).sin();
        let value = (sample * 0.1 * i16::MAX as f32) as i16;
        data.extend_from_slice(&value.to_le_bytes());
        data.extend_from_slice(&value.to_le_bytes());
    }
    let mut file = std::fs::File::create(path)?;
    file.write_all(&data)
}

fn main() {
    let path = std::env::temp_dir().join("audio-capture-restart-ultrasonic.wav");
    if !path.is_file() {
        if let Err(error) = write_quiet_tone(&path) {
            eprintln!("cannot write ultrasonic tone: {error}");
            std::process::exit(1);
        }
    }
    let wide = path
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let played = unsafe {
        PlaySoundW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            SND_FILENAME | SND_ASYNC | SND_LOOP | SND_NODEFAULT,
        )
    };
    if played == 0 {
        eprintln!("cannot play {}", path.display());
        std::process::exit(1);
    }
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}
