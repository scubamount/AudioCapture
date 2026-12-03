use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_READ,
};

use alkove_engine::Model;
use sha2::{Digest, Sha256};

/// The Ark version and full pinned Timbre digest that define stored identity vectors.
pub const MODEL_ID: &str = concat!(
    "alkove-timbre-1@0.6.0:sha256:",
    "fc94dfff533f1a4fb2abea172c1f5ff7a92cc00c6331275ea1a26e38f877b0e8"
);

#[derive(Clone, Copy)]
pub struct ModelAsset {
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub url: &'static str,
}

// Alkove v0.6.0, crates/core/models.json. Only the setup worker may fetch these URLs.
pub(super) const CUE_ASSET: ModelAsset = ModelAsset {
    filename: "alkove-cue-1.alk",
    bytes: 1_334_468,
    sha256: "b5b7b3e239203eac95bb4510ae7a9c057e79959926dfb64665f46eccc1e4d3de",
    url: "https://huggingface.co/alkove-ai/alkove-cue-1/resolve/0b404bbf29f3480ad7539de8bcbf36ea4b89a5b5/alkove-cue-1.alk",
};
pub(super) const TIMBRE_ASSET: ModelAsset = ModelAsset {
    filename: "alkove-timbre-1.alk",
    bytes: 970_064,
    sha256: MODEL_ID.split_at(MODEL_ID.len() - 64).1,
    url: "https://huggingface.co/alkove-ai/alkove-timbre-1/resolve/c4770d4575c7e37306708351b18b39fb211b2c14/alkove-timbre-1.alk",
};
pub(super) const FOCUS_ASSET: ModelAsset = ModelAsset {
    filename: "alkove-focus-1.alk",
    bytes: 2_320_032,
    sha256: "25028c1f9faf765ccab4076716b5e8a8e756cd7662babd2bc078951982df5ce4",
    url: "https://huggingface.co/alkove-ai/alkove-focus-1/resolve/bb6db3ecd63f322565c1b625635c762b1a5797cd/alkove-focus-1.alk",
};
pub const PACK_ASSETS: [ModelAsset; 3] = [CUE_ASSET, TIMBRE_ASSET, FOCUS_ASSET];

pub fn pack_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("LOCALAPPDATA must name an absolute directory")?;
    Ok(base
        .join("AudioCaptureRust")
        .join("models")
        .join("alkove-1")
        .join("v1"))
}

/// Verify every pin without loading or running a model, installing files, or using the network.
pub fn model_status() -> String {
    model_status_details().0.to_owned()
}

/// Aggregate readiness and each installed member's state, in `PACK_ASSETS` order, from one pass.
pub fn model_status_details() -> (&'static str, [&'static str; 3]) {
    match Pack::open() {
        Ok(pack) => pack.status(),
        Err(issue) => (issue.status(), [issue.status(); 3]),
    }
}

#[derive(Debug)]
enum PackIssue {
    Missing(String),
    Invalid(String),
    Unavailable(String),
}

impl PackIssue {
    fn io(subject: &str, error: io::Error) -> Self {
        Self::Unavailable(format!("Cannot read {subject}: {error}"))
    }

    fn status(&self) -> &'static str {
        match self {
            Self::Missing(_) => "missing",
            Self::Invalid(_) => "invalid",
            Self::Unavailable(_) => "unavailable",
        }
    }

    fn message(self) -> String {
        match self {
            Self::Missing(message) | Self::Invalid(message) | Self::Unavailable(message) => message,
        }
    }
}

pub(super) struct Pack {
    dir: PathBuf,
    // Hold the same fixed app-owned ancestors as the installer, not the user's profile root.
    _dirs: [File; 4],
}

impl Pack {
    fn open() -> Result<Self, PackIssue> {
        Self::open_at(pack_dir().map_err(PackIssue::Unavailable)?)
    }

    fn open_at(dir: PathBuf) -> Result<Self, PackIssue> {
        let family = dir.parent().expect("alkove-1 directory");
        let models = family.parent().expect("models directory");
        let app = models.parent().expect("application directory");
        let dirs = [
            hold_directory(app)?,
            hold_directory(models)?,
            hold_directory(family)?,
            hold_directory(&dir)?,
        ];
        Ok(Self { dir, _dirs: dirs })
    }

    pub(super) fn installed() -> Result<Self, String> {
        Self::open().map_err(PackIssue::message)
    }

    fn status(&self) -> (&'static str, [&'static str; 3]) {
        let members = PACK_ASSETS.map(|asset| match self.verify(&asset) {
            Ok(()) => "ready",
            Err(issue) => issue.status(),
        });
        // A read/sharing failure is not evidence that it is safe to replace this set.
        let state = if members.contains(&"unavailable") {
            "unavailable"
        } else if members == ["ready"; 3] {
            "ready"
        } else {
            // The version directory exists. Even an entirely empty version is a partial pack.
            "invalid"
        };
        (state, members)
    }

    fn verify(&self, asset: &ModelAsset) -> Result<(), PackIssue> {
        verify_bytes(self.open_asset(asset)?, asset, |_| {})
    }

    pub(super) fn check_asset(&self, asset: &ModelAsset) -> Result<(), String> {
        self.verify(asset).map_err(PackIssue::message)
    }

    pub(super) fn load(&self, asset: &ModelAsset) -> Result<Arc<Model>, String> {
        let file = self.open_asset(asset).map_err(PackIssue::message)?;
        let mut bytes = Vec::with_capacity(asset.bytes as usize);
        verify_bytes(file, asset, |chunk| bytes.extend_from_slice(chunk))
            .map_err(PackIssue::message)?;
        // Parse only these verified bytes, without reopening a path after hashing it.
        Model::load(&bytes)
            .map(Arc::new)
            .map_err(|error| format!("Cannot load {}: {error}", asset.filename))
    }

    fn open_asset(&self, asset: &ModelAsset) -> Result<File, PackIssue> {
        let file = open_fixed(&self.dir.join(asset.filename), FILE_FLAG_SEQUENTIAL_SCAN).map_err(
            |error| match error.kind() {
                io::ErrorKind::NotFound => PackIssue::Missing(format!(
                    "The installed voice models are missing {}",
                    asset.filename
                )),
                io::ErrorKind::NotADirectory => {
                    PackIssue::Invalid(format!("Invalid path for {}", asset.filename))
                }
                _ => PackIssue::io(asset.filename, error),
            },
        )?;
        let meta = file
            .metadata()
            .map_err(|error| PackIssue::io(asset.filename, error))?;
        if !meta.is_file()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.len() != asset.bytes
        {
            return Err(PackIssue::Invalid(format!(
                "{} must be an ordinary model file of {} bytes",
                asset.filename, asset.bytes
            )));
        }
        Ok(file)
    }
}

fn hold_directory(path: &Path) -> Result<File, PackIssue> {
    let file = open_fixed(path, 0).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => PackIssue::Missing(
            "The People voice models are not installed. Open Settings to install them.".into(),
        ),
        io::ErrorKind::NotADirectory => {
            PackIssue::Invalid(format!("Invalid model directory: {}", path.display()))
        }
        _ => PackIssue::io("the People model directory", error),
    })?;
    let meta = file
        .metadata()
        .map_err(|error| PackIssue::io("the People model directory", error))?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(PackIssue::Invalid(format!(
            "Expected an ordinary model directory: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn open_fixed(path: &Path, flags: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS | flags)
        .open(path)
}

fn verify_bytes(
    source: impl Read,
    asset: &ModelAsset,
    mut keep: impl FnMut(&[u8]),
) -> Result<(), PackIssue> {
    let mut source = source.take(asset.bytes + 1);
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut buf = [0; 16 * 1024];
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(PackIssue::io(asset.filename, error)),
        };
        size += n as u64;
        if size > asset.bytes {
            break;
        }
        digest.update(&buf[..n]);
        keep(&buf[..n]);
    }
    if size != asset.bytes || format!("{:x}", digest.finalize()) != asset.sha256 {
        return Err(PackIssue::Invalid(format!(
            "{} failed verification. Open Settings to repair the voice models.",
            asset.filename
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_sources_and_reader_pins_match_the_tagged_core_manifest() {
        let manifest: serde_json::Value = serde_json::from_str(alkove_core::MANIFEST).unwrap();
        let org = manifest["org"].as_str().unwrap();
        for (key, asset) in ["cue", "timbre", "focus"].into_iter().zip(PACK_ASSETS) {
            let model = &manifest["models"][key];
            let name = model["name"].as_str().unwrap();
            let revision = model["revision"].as_str().unwrap();
            assert_eq!(model["file"].as_str(), Some(asset.filename));
            assert_eq!(model["bytes"].as_u64(), Some(asset.bytes));
            assert_eq!(model["sha256"].as_str(), Some(asset.sha256));
            assert_eq!(
                asset.url,
                format!(
                    "https://huggingface.co/{org}/{name}/resolve/{revision}/{}",
                    asset.filename
                )
            );
        }
        assert!(MODEL_ID.ends_with(TIMBRE_ASSET.sha256));
    }

    #[test]
    fn exact_pin_rejects_truncation_trailing_bytes_and_same_size_substitution() {
        let asset = ModelAsset {
            filename: "example.alk",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            url: "",
        };
        let mut verified = Vec::new();
        verify_bytes(&b"abc"[..], &asset, |chunk| {
            verified.extend_from_slice(chunk)
        })
        .unwrap();
        assert_eq!(verified, b"abc");
        for other in [&b"ab"[..], &b"abcd"[..], &b"abb"[..]] {
            assert!(matches!(
                verify_bytes(other, &asset, |_| {}),
                Err(PackIssue::Invalid(_))
            ));
        }
    }

    #[test]
    fn incomplete_install_and_unreadable_member_have_different_repair_states() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp =
            std::env::temp_dir().join(format!("ac-voice-pack-{}-{unique}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let scratch = Scratch(tmp);
        let dir = scratch.0.join("AudioCaptureRust/models/alkove-1/v1");
        assert!(matches!(
            Pack::open_at(dir.clone()),
            Err(PackIssue::Missing(_))
        ));
        fs::create_dir_all(&dir).unwrap();
        let pack = Pack::open_at(dir.clone()).unwrap();
        assert_eq!(pack.status(), ("invalid", ["missing"; 3]));
        let exclusive = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(dir.join(CUE_ASSET.filename))
            .unwrap();
        assert_eq!(
            pack.status(),
            ("unavailable", ["unavailable", "missing", "missing"])
        );
        drop(exclusive);
        assert_eq!(
            pack.status(),
            ("invalid", ["invalid", "missing", "missing"])
        );
    }
}
