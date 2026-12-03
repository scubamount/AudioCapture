//! The explicit People audition command. Never writes a clip to disk.
use audio_capture::{archive::Store, voice_models};
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

const USAGE: &str = "Usage: transcribe people-clip --archive DB --id ID [--focus] [--archive-id UUID]\n\
Redirect stdout to receive one mono PCM16 WAV at 16 kHz. --focus uses the installed local model.\n\
--archive-id requires the opened database to match the selected library's UUID.";
const RATE: u32 = 16_000;
const MAX_SAMPLES: usize = 3 * RATE as usize;

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let (mut archive, mut archive_id, mut id, mut focus) = (None, None, None, false);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                eprintln!("{USAGE}");
                return Ok(());
            }
            Some("--archive") if archive.is_none() => {
                archive = Some(PathBuf::from(args.next().ok_or("Supply --archive DB.")?));
            }
            Some("--archive-id") if archive_id.is_none() => {
                archive_id = Some(crate::attribution::parse_archive_id(args.next())?);
            }
            Some("--id") if id.is_none() => {
                id = Some(
                    args.next()
                        .ok_or("Supply --id ID.")?
                        .into_string()
                        .map_err(|_| "The example ID must be valid Unicode.")?,
                );
            }
            Some("--focus") if !focus => focus = true,
            _ => {
                return Err(format!(
                    "Unexpected option {}.\n{USAGE}",
                    arg.to_string_lossy()
                ));
            }
        }
    }
    let archive = archive.ok_or(USAGE)?;
    let id = id.ok_or(USAGE)?;
    let stdout = io::stdout();
    if stdout.is_terminal() {
        return Err("Redirect stdout to receive the WAV; no audio was written.".into());
    }
    let (pcm, embedding) = Store::read_voice_audio_bound(&archive, &id, archive_id.as_deref())
        .map_err(|e| e.to_string())?;
    if pcm.is_empty() || pcm.len() > MAX_SAMPLES {
        return Err("The retained example has an invalid clip length.".into());
    }
    let pcm = if focus {
        let isolated = voice_models::isolate_clip(&pcm, &embedding).map_err(|error| {
            format!("Listen isolated is unavailable: {error}. Check the People models in Settings or choose Listen raw.")
        })?;
        if isolated.len() != pcm.len() {
            return Err("Focus returned audio with an unexpected length.".into());
        }
        isolated
    } else {
        pcm
    };
    write_wav(stdout.lock(), &pcm).map_err(|error| format!("Could not write the WAV: {error}"))
}

fn write_wav(mut out: impl Write, pcm: &[i16]) -> io::Result<()> {
    let size = (pcm.len() * 2) as u32;
    let mut header = [0u8; 44];
    header[..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + size).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(RATE * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&size.to_le_bytes());
    out.write_all(&header)?;
    let mut bytes = [0; 4096];
    for block in pcm.chunks(bytes.len() / 2) {
        for (dest, sample) in bytes.chunks_exact_mut(2).zip(block) {
            dest.copy_from_slice(&sample.to_le_bytes());
        }
        out.write_all(&bytes[..block.len() * 2])?;
    }
    out.flush()
}
