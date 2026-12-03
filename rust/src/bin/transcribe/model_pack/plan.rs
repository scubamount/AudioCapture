use super::*;
use crate::local_batch::hold_model_source;

pub(super) const VOICE_ASSETS: [Asset; 3] = [
    Asset::voice(PACK_ASSETS[0]),
    Asset::voice(PACK_ASSETS[1]),
    Asset::voice(PACK_ASSETS[2]),
];

impl Asset {
    const fn voice(asset: voice_models::ModelAsset) -> Self {
        Self {
            name: asset.filename,
            bytes: asset.bytes,
            sha256: asset.sha256,
        }
    }
}

pub(crate) const DOWNLOADS: [(&str, u64); 4] = [
    (WHISPER_ZIP_FILENAME, PACK_BYTES),
    (VOICE_ASSETS[0].name, VOICE_ASSETS[0].bytes),
    (VOICE_ASSETS[1].name, VOICE_ASSETS[1].bytes),
    (VOICE_ASSETS[2].name, VOICE_ASSETS[2].bytes),
];

pub(crate) struct Need {
    pub(crate) state: &'static str,
    pub(crate) local_copy: Option<PathBuf>,
    download: (&'static str, u64),
}

impl Need {
    fn new(state: &'static str, download: (&'static str, u64)) -> Self {
        Self {
            state,
            local_copy: None,
            download,
        }
    }

    fn unresolved(&self) -> bool {
        matches!(self.state, "missing" | "invalid") && self.local_copy.is_none()
    }

    pub(crate) fn download(&self) -> Option<(&'static str, u64)> {
        self.unresolved().then_some(self.download)
    }

    pub(super) fn supply<T>(
        &self,
        selected: Option<&Path>,
        from_disk: impl FnOnce(&Path) -> Result<T, String>,
        fetch: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if self.state == "unavailable" {
            return Err("The model folder is unavailable.".into());
        }
        match selected.or(self.local_copy.as_deref()) {
            Some(path) => from_disk(path),
            None => fetch(),
        }
    }
}

pub(crate) struct SetupPlan {
    pub(crate) whisper: Need,
    pub(crate) whisper_installed: Option<(WhisperOrigin, PathBuf)>,
    pub(crate) people_state: &'static str,
    pub(crate) people: [Need; 3],
}

impl SetupPlan {
    fn from_status(
        whisper: Result<(WhisperOrigin, PathBuf), &'static str>,
        (people_state, members): (&'static str, [&'static str; 3]),
        downloads: [(&'static str, u64); 4],
    ) -> Self {
        Self {
            whisper: Need::new(
                whisper.as_ref().map_or_else(|state| *state, |_| "ready"),
                downloads[0],
            ),
            whisper_installed: whisper.ok(),
            people_state,
            people: std::array::from_fn(|i| Need::new(members[i], downloads[i + 1])),
        }
    }

    pub(crate) fn installed(whisper_dir: PathBuf) -> Self {
        Self::from_status(
            Ok((WhisperOrigin::Installed, whisper_dir)),
            ("ready", ["ready"; 3]),
            DOWNLOADS,
        )
    }

    pub(crate) fn discover(whisper_only: bool) -> Self {
        let whisper = probe_whisper()
            .map(|pack| (pack.origin(), pack.path))
            .map_err(|failure| failure.status);
        let people = if whisper_only {
            ("missing", ["missing"; 3])
        } else {
            voice_models::model_status_details()
        };
        let mut plan = Self::from_status(whisper, people, DOWNLOADS);
        if let Ok(exe) = std::env::current_exe()
            && let Some(app) = exe.parent()
        {
            let user = model_root().ok();
            let user_app = user
                .as_deref()
                .and_then(Path::parent)
                .and_then(Path::parent);
            plan.find_local(app, user_app, &ASSETS, &VOICE_ASSETS, whisper_only);
        }
        plan
    }

    fn find_local(
        &mut self,
        app: &Path,
        user_app: Option<&Path>,
        whisper: &[Asset],
        people: &[Asset; 3],
        whisper_only: bool,
    ) {
        let pending = |p: &Self| {
            p.whisper.unresolved() || (!whisper_only && p.people.iter().any(Need::unresolved))
        };
        if !pending(self) {
            return;
        }
        let mut buffer = Vec::new();
        let mut visit = |plan: &mut Self, bundle: &Path, per_user: bool| {
            let models = bundle.join("models");
            // Most adjacent directories are not app copies. Check their one
            // models directory once, without walking any unrelated contents.
            let Ok((_root_guard, root)) = hold_model_source(&models) else {
                return;
            };
            if plan.whisper.unresolved() {
                let family = models.join("whisper-base.en");
                let revision = (!per_user && bundle != app).then(|| family.join(REVISION));
                for dir in revision.iter().chain([&family]) {
                    if let Ok((_held, resolved)) = hold_model_source(dir)
                        && whisper
                            .iter()
                            .all(|asset| verified(&resolved, asset, &mut buffer))
                    {
                        plan.whisper.local_copy = Some(dir.clone());
                        break;
                    }
                }
                if plan.whisper.unresolved() {
                    if whisper
                        .iter()
                        .all(|asset| verified(&root, asset, &mut buffer))
                    {
                        plan.whisper.local_copy = Some(models.clone());
                    } else if verified(&root, &WHISPER_ZIP, &mut buffer) {
                        plan.whisper.local_copy = Some(models.join(WHISPER_ZIP_FILENAME));
                    }
                }
            }
            if !whisper_only && plan.people.iter().any(Need::unresolved) {
                let mut check = |dir: &Path, resolved: &Path| {
                    for (need, asset) in plan.people.iter_mut().zip(people) {
                        if need.unresolved() && verified(resolved, asset, &mut buffer) {
                            need.local_copy = Some(dir.to_owned());
                        }
                    }
                };
                if !per_user {
                    let version = models.join("alkove-1").join("v1");
                    if let Ok((_held, resolved)) = hold_model_source(&version) {
                        check(&version, &resolved);
                    }
                }
                check(&models, &root);
            }
        };
        // Only the active Whisper directory has already been verified in the app;
        // the per-user version directories for both families have been checked.
        visit(self, app, false);
        if pending(self)
            && let Some(user) = user_app
        {
            visit(self, user, true);
        }
        if !pending(self) {
            return;
        }
        let Some(parent) = app.parent() else { return };
        let Ok((_held, resolved)) = hold_model_source(parent) else {
            return;
        };
        let Ok(entries) = fs::read_dir(resolved) else {
            return;
        };
        let mut siblings: Vec<_> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_dir()))
            .map(|entry| entry.file_name())
            .filter(|name| app.file_name() != Some(name))
            .collect();
        siblings.sort_unstable();
        for name in siblings {
            visit(self, &parent.join(name), false);
            if !pending(self) {
                break;
            }
        }
    }

    pub(crate) fn download_bytes(&self) -> u64 {
        std::iter::once(&self.whisper)
            .chain(&self.people)
            .filter_map(Need::download)
            .map(|(_, bytes)| bytes)
            .sum()
    }

    pub(super) fn check(&self, approved: Option<&[&str]>) -> Result<(), String> {
        if self.whisper.state == "unavailable" || self.people_state == "unavailable" {
            return Err("Cannot read the installed model files. Check access to the model folders and try again.".into());
        }
        let mut needs = std::iter::once(&self.whisper).chain(&self.people);
        if let Some(approved) = approved
            && needs.any(|need| {
                need.download()
                    .is_some_and(|(name, _)| !approved.contains(&name))
            })
        {
            return Err("The available model copies changed. Check again before approving any additional downloads.".into());
        }
        Ok(())
    }
}

fn verified(dir: &Path, asset: &Asset, buffer: &mut Vec<u8>) -> bool {
    open_asset(dir, asset).is_ok_and(|file| {
        if buffer.is_empty() {
            buffer.resize(VERIFY_BLOCK_SIZE, 0);
        }
        copy_verified(file, io::sink(), asset, buffer).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            use std::time::{SystemTime, UNIX_EPOCH};
            let tick = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("ac-plan-{}-{tick}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    const PINS: [(&str, u64); 4] = [("speech.zip", 110), ("cue", 3), ("timbre", 3), ("focus", 3)];
    const fn fixture(name: &'static str) -> Asset {
        Asset {
            name,
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        }
    }
    const SPEECH: [Asset; 2] = [fixture("config"), fixture("weights")];
    const VOICE: [Asset; 3] = [fixture("cue"), fixture("timbre"), fixture("focus")];

    fn copy_fixture(dir: &Path, assets: &[Asset], bytes: &[u8]) {
        fs::create_dir_all(dir).unwrap();
        for asset in assets {
            fs::write(dir.join(asset.name), bytes).unwrap();
        }
    }

    fn fresh() -> SetupPlan {
        SetupPlan::from_status(Err("missing"), ("missing", ["missing"; 3]), PINS)
    }

    #[test]
    fn installed_models_never_need_copying_or_downloading() {
        let mut plan = SetupPlan::from_status(
            Ok((WhisperOrigin::Installed, PathBuf::from("speech"))),
            ("ready", ["ready"; 3]),
            PINS,
        );
        plan.find_local(Path::new("not a local path"), None, &SPEECH, &VOICE, false);
        assert_eq!(plan.download_bytes(), 0);
        assert!(
            std::iter::once(&plan.whisper)
                .chain(&plan.people)
                .all(|m| m.state == "ready" && m.local_copy.is_none())
        );
        plan.check(Some(&[])).unwrap();
    }

    #[test]
    fn complete_sibling_copies_supply_every_model_without_fetching() {
        let root = Scratch::new();
        let current = root.0.join("current");
        let sibling = root.0.join("AudioCapture-previous").join("models");
        let speech = sibling.join("whisper-base.en").join(REVISION);
        let voices = sibling.join("alkove-1").join("v1");
        copy_fixture(&speech, &SPEECH, b"abc");
        copy_fixture(&voices, &VOICE, b"abc");
        let mut plan = fresh();
        plan.find_local(&current, None, &SPEECH, &VOICE, false);
        assert_eq!(plan.whisper.local_copy.as_deref(), Some(speech.as_path()));
        assert_eq!(plan.download_bytes(), 0);
        plan.check(Some(&[])).unwrap();
        for (need, assets) in std::iter::once((&plan.whisper, SPEECH.as_slice())).chain(
            plan.people
                .iter()
                .zip(VOICE.each_ref().map(std::slice::from_ref)),
        ) {
            need.supply(
                None,
                |dir| {
                    let stage = Scratch::new();
                    let mut buffer = [0; 2];
                    for asset in assets {
                        stage_asset(&stage.0, asset, read_asset(dir, asset)?, &mut buffer)?;
                        assert_eq!(fs::read(stage.0.join(asset.name)).unwrap(), b"abc");
                    }
                    Ok(())
                },
                || panic!("the all-local plan called the fetcher"),
            )
            .unwrap();
        }
    }

    #[test]
    fn partial_and_corrupt_copies_only_leave_unresolved_downloads() {
        let root = Scratch::new();
        let current = root.0.join("current");
        let sibling = root.0.join("AudioCapture-previous").join("models");
        copy_fixture(
            &sibling.join("whisper-base.en").join(REVISION),
            &SPEECH[..1],
            b"abc",
        );
        copy_fixture(&current.join("models"), &VOICE[..1], b"abc");
        let voices = sibling.join("alkove-1").join("v1");
        copy_fixture(&voices, &VOICE[1..2], b"abc");
        copy_fixture(&voices, &VOICE[2..], b"abd");
        let mut plan = fresh();
        plan.find_local(&current, None, &SPEECH, &VOICE, false);
        assert_eq!(plan.whisper.download(), Some(("speech.zip", 110)));
        assert_eq!(plan.people[0].local_copy, Some(current.join("models")));
        assert_eq!(plan.people[1].local_copy, Some(voices));
        assert!(plan.people[2].local_copy.is_none());
        assert_eq!(plan.people[2].download(), Some(("focus", 3)));
        assert_eq!(plan.download_bytes(), 113);
        assert!(plan.check(Some(&[])).is_err());
        assert!(plan.check(Some(&["speech.zip"])).is_err());
        plan.check(Some(&["speech.zip", "focus"])).unwrap();
    }
}
