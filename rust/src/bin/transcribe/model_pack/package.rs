use super::{ASSETS, Asset, stage_and_activate, stage_asset, verify_and_copy};
use std::fs::{File, OpenOptions};
use std::io::{self, Seek};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

pub(crate) const PACK_HOST: &str = "github.com";
pub(crate) const PACK_PATH: &str =
    "/scubamount/AudioCapture/releases/download/v2.2.1/AudioCapture-Whisper-base.en-model.zip";
pub(crate) const PACK_BYTES: u64 = 170_376_544;
pub(crate) const PACK_SHA256: &str =
    "6b97aa2a9c1c91837fe54a9780dad70503414d814fb3a1c7dc76886700bec6d2";

pub(crate) fn download_url() -> String {
    format!("https://{PACK_HOST}{PACK_PATH}")
}

fn unpack(file: &mut File, dir: &Path, buffer: &mut [u8]) -> Result<(), String> {
    let pack = Asset {
        name: "English model ZIP",
        bytes: PACK_BYTES,
        sha256: PACK_SHA256,
    };
    if file.metadata().map_err(|e| e.to_string())?.len() != pack.bytes {
        return Err(
            "Wrong model ZIP size. Choose the complete AudioCapture Whisper base.en model ZIP."
                .into(),
        );
    }
    file.rewind().map_err(|e| e.to_string())?;
    verify_and_copy(&mut *file, io::sink(), &pack, buffer)?;
    file.rewind().map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Cannot read model ZIP: {e}"))?;
    // Archive member names never supply a filesystem destination.
    for asset in &ASSETS {
        let member = zip
            .by_name(asset.name)
            .map_err(|e| format!("Missing {} in model ZIP: {e}", asset.name))?;
        stage_asset(dir, asset, member, buffer)?;
    }
    Ok(())
}

pub(crate) fn install_zip(mut file: File) -> Result<PathBuf, String> {
    stage_and_activate(|dir, buffer| unpack(&mut file, dir, buffer))
}

pub(crate) fn download() -> Result<PathBuf, String> {
    stage_and_activate(|dir, buffer| {
        let mut zip = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(dir.join("download.zip"))
            .map_err(|e| format!("Cannot stage model download: {e}"))?;
        crate::transport::download_model(&mut zip).map_err(|e| {
            format!("Model download failed: {e}. You can import the model ZIP offline.")
        })?;
        unpack(&mut zip, dir, buffer)
    })
}
