use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

pub(super) const MAX_VISITED_DIRECTORIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryClass {
    Directory,
    RegularFile,
    Reparse,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryRole {
    Root,
    Directory,
    Media,
    Sidecar,
}

impl EntryRole {
    fn accepts(self, class: EntryClass) -> bool {
        match self {
            Self::Root | Self::Directory => class == EntryClass::Directory,
            Self::Media | Self::Sidecar => class == EntryClass::RegularFile,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryFacts {
    is_directory: bool,
    is_regular_file: bool,
    is_reparse: bool,
}

fn classify_facts(facts: EntryFacts) -> EntryClass {
    if facts.is_reparse {
        EntryClass::Reparse
    } else if facts.is_directory {
        EntryClass::Directory
    } else if facts.is_regular_file {
        EntryClass::RegularFile
    } else {
        EntryClass::Other
    }
}

fn classify_metadata(metadata: &Metadata) -> EntryClass {
    let file_type = metadata.file_type();
    classify_facts(EntryFacts {
        is_directory: metadata.is_dir(),
        is_regular_file: metadata.is_file(),
        is_reparse: file_type.is_symlink() || is_reparse_metadata(metadata),
    })
}

#[cfg(windows)]
fn is_reparse_metadata(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_metadata(_metadata: &Metadata) -> bool {
    false
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(root_path_name: *const u16) -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DirectoryIdentity {
    volume: u64,
    file: u64,
}

#[cfg(unix)]
pub(super) fn directory_identity(_path: &Path, metadata: &Metadata) -> Option<DirectoryIdentity> {
    use std::os::unix::fs::MetadataExt;

    Some(DirectoryIdentity {
        volume: metadata.dev(),
        file: metadata.ino(),
    })
}

#[cfg(windows)]
pub(super) fn directory_identity(path: &Path, _metadata: &Metadata) -> Option<DirectoryIdentity> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let directory = hold_ordinary(path).ok()?;
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(directory.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    (index != 0).then_some(DirectoryIdentity {
        volume: u64::from(info.dwVolumeSerialNumber),
        file: index,
    })
}

#[cfg(windows)]
fn hold_ordinary(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ,
    };
    let handle = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !matches!(
        classify_metadata(&handle.metadata()?),
        EntryClass::Directory | EntryClass::RegularFile
    ) {
        return Err(invalid_root(
            "import entry is not an ordinary file or directory",
        ));
    }
    Ok(handle)
}

// Keep each component stable until the consumer finishes reading by path.
#[cfg(windows)]
fn hold_chain(path: &Path, skip_root: Option<&Path>) -> io::Result<Vec<fs::File>> {
    let entries: Vec<_> = path
        .ancestors()
        .take_while(|p| Some(*p) != skip_root)
        .filter(|p| p.has_root())
        .collect();
    entries.into_iter().rev().map(hold_ordinary).collect()
}

#[cfg(not(any(unix, windows)))]
pub(super) fn directory_identity(_path: &Path, _metadata: &Metadata) -> Option<DirectoryIdentity> {
    None
}

pub(super) fn mark_directory_seen(
    visited: &mut HashSet<DirectoryIdentity>,
    identity: DirectoryIdentity,
    limit: usize,
) -> bool {
    if visited.len() >= limit || visited.contains(&identity) {
        return false;
    }
    visited.insert(identity)
}

#[derive(Debug)]
pub(super) struct InspectedEntry {
    #[cfg(windows)]
    _handles: Vec<fs::File>,
    pub metadata: Metadata,
    pub class: EntryClass,
}

impl InspectedEntry {
    pub fn admits(&self, role: EntryRole) -> bool {
        role.accepts(self.class)
    }
}

#[derive(Debug)]
pub(super) struct AdmissionPolicy {
    #[cfg(windows)]
    _handles: Vec<fs::File>,
    pub root: PathBuf,
}

impl AdmissionPolicy {
    pub fn open(root: &Path) -> io::Result<(Self, DirectoryIdentity)> {
        let absolute = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()?.join(root)
        };
        if !is_local_filesystem_path(&absolute) {
            return Err(invalid_root("folder is not on a local filesystem"));
        }

        if absolute.components().any(|c| c == Component::ParentDir) {
            return Err(invalid_root(
                "select an ordinary directory without parent components",
            ));
        }
        #[cfg(windows)]
        let root_handles = hold_chain(&absolute, None)?;
        let selected_metadata = fs::symlink_metadata(&absolute)?;
        if !EntryRole::Root.accepts(classify_metadata(&selected_metadata)) {
            return Err(invalid_root("folder is not an ordinary directory"));
        }

        let canonical = fs::canonicalize(&absolute)?;
        if !is_local_filesystem_path(&canonical) {
            return Err(invalid_root("folder is not on a local filesystem"));
        }
        let metadata = fs::symlink_metadata(&canonical)?;
        if !EntryRole::Root.accepts(classify_metadata(&metadata)) {
            return Err(invalid_root("folder is not an ordinary directory"));
        }
        let identity = directory_identity(&canonical, &metadata)
            .ok_or_else(|| invalid_root("directory identity is unavailable"))?;

        Ok((
            Self {
                root: canonical,
                #[cfg(windows)]
                _handles: root_handles,
            },
            identity,
        ))
    }

    pub fn inspect(&self, path: &Path) -> io::Result<Option<InspectedEntry>> {
        if !is_component_contained(&self.root, path) {
            return Ok(None);
        }
        #[cfg(windows)]
        let handles = match hold_chain(path, Some(&self.root)) {
            Ok(handles) => handles,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let class = classify_metadata(&metadata);
        Ok(Some(InspectedEntry {
            metadata,
            class,
            #[cfg(windows)]
            _handles: handles,
        }))
    }
}

fn invalid_root(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn is_component_contained(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(windows)]
fn is_local_filesystem_path(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let offset = if wide.starts_with(&[92, 92, 63, 92]) {
        4
    } else {
        0
    };
    if wide.len() < offset + 3 {
        return false;
    }
    let drive = wide[offset];
    let is_drive_letter = (b'A' as u16..=b'Z' as u16).contains(&drive)
        || (b'a' as u16..=b'z' as u16).contains(&drive);
    if !is_drive_letter
        || wide[offset + 1] != b':' as u16
        || ![u16::from(b'\\'), u16::from(b'/')].contains(&wide[offset + 2])
    {
        return false;
    }
    let root = [drive, b':' as u16, b'\\' as u16, 0];
    // Drive type is read-only metadata; only local volume classes are admitted.
    matches!(
        unsafe { GetDriveTypeW(root.as_ptr()) },
        DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_CDROM | DRIVE_RAMDISK
    )
}

#[cfg(not(windows))]
fn is_local_filesystem_path(path: &Path) -> bool {
    path.is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn metadata_classification_rejects_reparse_facts_first() {
        let reparse = classify_facts(EntryFacts {
            is_directory: false,
            is_regular_file: true,
            is_reparse: true,
        });
        let ordinary_media = classify_facts(EntryFacts {
            is_directory: false,
            is_regular_file: true,
            is_reparse: false,
        });
        assert_eq!(
            classify_facts(EntryFacts {
                is_directory: true,
                is_regular_file: false,
                is_reparse: true,
            }),
            EntryClass::Reparse
        );
        assert_eq!(
            classify_facts(EntryFacts {
                is_directory: false,
                is_regular_file: true,
                is_reparse: true,
            }),
            EntryClass::Reparse
        );
        assert_eq!(
            classify_facts(EntryFacts {
                is_directory: true,
                is_regular_file: false,
                is_reparse: false,
            }),
            EntryClass::Directory
        );
        assert_eq!(
            classify_facts(EntryFacts {
                is_directory: false,
                is_regular_file: true,
                is_reparse: false,
            }),
            EntryClass::RegularFile
        );
        assert_eq!(
            classify_facts(EntryFacts {
                is_directory: false,
                is_regular_file: false,
                is_reparse: false,
            }),
            EntryClass::Other
        );
        assert!(!EntryRole::Sidecar.accepts(reparse));
        assert!(EntryRole::Media.accepts(ordinary_media));
    }

    #[test]
    fn directory_identity_detection_is_bounded() {
        let mut visited = HashSet::new();
        let first = DirectoryIdentity {
            volume: 7,
            file: 11,
        };
        let second = DirectoryIdentity {
            volume: 7,
            file: 12,
        };

        assert!(mark_directory_seen(&mut visited, first, 2));
        assert!(!mark_directory_seen(&mut visited, first, 2));
        assert!(mark_directory_seen(&mut visited, second, 2));
        assert!(!mark_directory_seen(
            &mut visited,
            DirectoryIdentity {
                volume: 7,
                file: 13
            },
            2
        ));
    }

    #[test]
    fn ordinary_nested_paths_are_admitted_as_local_files() {
        let root = std::env::temp_dir().join(format!("ac-folder-policy-{}", std::process::id()));
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("sample.wav"), b"synthetic media").unwrap();

        let (policy, _) = AdmissionPolicy::open(&root).unwrap();
        let media = policy.root.join("nested").join("sample.wav");
        let entry = policy.inspect(&media).unwrap().unwrap();
        assert!(entry.admits(EntryRole::Media));
        assert_eq!(entry.class, EntryClass::RegularFile);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_admission_rejects_non_directories() {
        let parent = std::env::temp_dir().join(format!("ac-folder-root-{}", std::process::id()));
        fs::create_dir_all(&parent).unwrap();
        let file = parent.join("not-a-directory");
        fs::write(&file, b"synthetic fixture").unwrap();

        assert!(AdmissionPolicy::open(&file).is_err());

        let _ = fs::remove_dir_all(parent);
    }
}
