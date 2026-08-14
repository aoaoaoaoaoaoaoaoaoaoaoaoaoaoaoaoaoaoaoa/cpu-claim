use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use fs2::FileExt;
use libmcp::collapse_inline_whitespace;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const APP_DIRECTORY: &str = "cpu-claim";
const LOCK_FILE: &str = "priority.lock";
const PURPOSE_MAX_CHARS: usize = 240;
pub(crate) const RUNTIME_OVERRIDE_ENV: &str = "CPU_CLAIM_RUNTIME_DIR";

#[derive(Clone, Debug)]
pub(crate) struct ClaimStore {
    root: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ClaimRecord {
    pub(crate) schema: u8,
    pub(crate) pid: u32,
    pub(crate) acquired_at_unix_ms: u64,
    pub(crate) purpose: String,
}

#[derive(Clone, Debug)]
pub(crate) enum ClaimStatus {
    Free,
    Claimed(Option<ClaimRecord>),
}

#[derive(Debug)]
pub(crate) struct ClaimGuard {
    file: File,
    record: ClaimRecord,
}

#[derive(Debug, Error)]
pub(crate) enum ClaimError {
    #[error("XDG_RUNTIME_DIR is required and must be absolute")]
    MissingRuntimeDirectory,
    #[error("CPU claim runtime path must be absolute: {0}")]
    RelativeRuntimeDirectory(PathBuf),
    #[error("CPU claim runtime path is not a private directory: {0}")]
    InvalidRuntimeDirectory(PathBuf),
    #[error("claim purpose must contain non-whitespace text")]
    EmptyPurpose,
    #[error("claim purpose exceeds {PURPOSE_MAX_CHARS} characters")]
    PurposeTooLong,
    #[error("priority lanes are already claimed")]
    Occupied(Option<ClaimRecord>),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl ClaimStore {
    pub(crate) fn discover() -> Result<Self, ClaimError> {
        if let Some(root) = env::var_os(RUNTIME_OVERRIDE_ENV) {
            return Self::at(PathBuf::from(root));
        }
        if let Some(root) = runtime_from_machine_manifest()? {
            return Self::at(root);
        }
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(ClaimError::MissingRuntimeDirectory)?;
        Self::at(runtime.join(APP_DIRECTORY))
    }

    pub(crate) fn at(root: PathBuf) -> Result<Self, ClaimError> {
        if !root.is_absolute() {
            return Err(ClaimError::RelativeRuntimeDirectory(root));
        }
        prepare_runtime_directory(&root)?;
        Ok(Self { root })
    }

    pub(crate) fn acquire(&self, purpose: &str) -> Result<ClaimGuard, ClaimError> {
        let purpose = normalize_purpose(purpose)?;
        let mut file = self.open_lock()?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(ClaimError::Occupied(read_record(&mut file).ok().flatten()));
            }
            Err(error) => return Err(error.into()),
        }

        let record = ClaimRecord {
            schema: 1,
            pid: std::process::id(),
            acquired_at_unix_ms: unix_ms_now()?,
            purpose,
        };
        if let Err(error) = write_record(&mut file, &record) {
            drop(FileExt::unlock(&file));
            return Err(error);
        }
        Ok(ClaimGuard { file, record })
    }

    pub(crate) fn status(&self) -> Result<ClaimStatus, ClaimError> {
        let mut file = self.open_lock()?;
        match FileExt::try_lock_shared(&file) {
            Ok(()) => {
                FileExt::unlock(&file)?;
                Ok(ClaimStatus::Free)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Ok(ClaimStatus::Claimed(read_record(&mut file).ok().flatten()))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn open_lock(&self) -> Result<File, ClaimError> {
        let path = self.root.join(LOCK_FILE);
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(ClaimError::InvalidRuntimeDirectory(path));
        }
        let mut options = OpenOptions::new();
        {
            let _configured = options.create(true).read(true).write(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let _options = options.mode(0o600);
        }
        Ok(options.open(path)?)
    }
}

fn runtime_from_machine_manifest() -> Result<Option<PathBuf>, ClaimError> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Ok(None);
    };
    let manifest = home.join(".config/affinity-lanes");
    let encoded = match fs::read_to_string(manifest) {
        Ok(encoded) => encoded,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(encoded.lines().find_map(|line| {
        line.trim()
            .strip_prefix("CPU_CLAIM_RUNTIME_DIR=")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }))
}

impl ClaimGuard {
    pub(crate) fn record(&self) -> &ClaimRecord {
        &self.record
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        drop(self.file.set_len(0));
        drop(FileExt::unlock(&self.file));
    }
}

fn normalize_purpose(raw: &str) -> Result<String, ClaimError> {
    let purpose = collapse_inline_whitespace(raw);
    if purpose.is_empty() {
        return Err(ClaimError::EmptyPurpose);
    }
    if purpose.chars().count() > PURPOSE_MAX_CHARS {
        return Err(ClaimError::PurposeTooLong);
    }
    Ok(purpose)
}

fn prepare_runtime_directory(root: &Path) -> Result<(), ClaimError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(ClaimError::InvalidRuntimeDirectory(root.to_path_buf())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_private_directory(root)?,
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let metadata = fs::metadata(root)?;
        if metadata.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn create_private_directory(root: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let _builder = builder.mode(0o700);
    }
    builder.create(root)
}

fn write_record(file: &mut File, record: &ClaimRecord) -> Result<(), ClaimError> {
    file.set_len(0)?;
    let _position = file.seek(SeekFrom::Start(0))?;
    serde_json::to_writer(&mut *file, record)?;
    file.write_all(b"\n")?;
    file.sync_data()?;
    Ok(())
}

fn read_record(file: &mut File) -> Result<Option<ClaimRecord>, ClaimError> {
    let _position = file.seek(SeekFrom::Start(0))?;
    let mut encoded = String::new();
    let _bytes = file.read_to_string(&mut encoded)?;
    if encoded.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(encoded.trim())
        .map(Some)
        .map_err(Into::into)
}

fn unix_ms_now() -> Result<u64, ClaimError> {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    u64::try_from(milliseconds)
        .map_err(|_| io::Error::other("system time exceeds u64 milliseconds"))
        .map_err(Into::into)
}
