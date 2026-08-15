use std::{
    env, fs,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};

use fs2::FileExt;
use futures_util::StreamExt;
use libmcp::collapse_inline_whitespace;
use rustix::process::geteuid;
use thiserror::Error;
use tokio::process::Command;
use zbus::{Connection, Proxy, connection::Builder, zvariant::OwnedObjectPath};

pub(crate) const DEFAULT_WAIT_SECONDS: u64 = 1_800;
pub(crate) const MAX_WAIT_SECONDS: u64 = 7_200;

const APP_DIRECTORY: &str = "cpu-claim";
const CLAIM_UNIT: &str = "cpu-priority-claim.scope";
const DESCRIPTION_PREFIX: &str = "Priority CPU lanes: ";
const LAUNCH_LOCK: &str = "launch.lock";
const LAUNCH_RETRY: Duration = Duration::from_millis(20);
const START_TIMEOUT: Duration = Duration::from_secs(10);
const PURPOSE_MAX_CHARS: usize = 240;
const SYSTEMD_DESTINATION: &str = "org.freedesktop.systemd1";
const SYSTEMD_MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";
const SYSTEMD_MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMD_UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";

#[derive(Clone, Debug)]
pub(crate) struct ClaimRecord {
    pub(crate) active_since_unix_ms: u64,
    pub(crate) process_count: usize,
    pub(crate) purpose: String,
    pub(crate) representative_pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) enum ClaimStatus {
    Free,
    Claimed(ClaimRecord),
}

#[derive(Debug)]
pub(crate) enum RunOutcome {
    Executed(ExitStatus),
    TimedOut(Option<ClaimRecord>),
}

#[derive(Clone)]
pub(crate) struct ClaimSystem {
    connection: Connection,
    session: Session,
}

#[derive(Clone)]
struct Session {
    bus_address: String,
    runtime: PathBuf,
}

struct LaunchGuard(File);

#[derive(Debug, Error)]
pub(crate) enum ClaimError {
    #[error("HOME is required to read ~/.config/affinity-lanes")]
    MissingHome,
    #[error("priority CPU set is absent from {0}")]
    MissingPriorityCpuSet(PathBuf),
    #[error("invalid PRIORITY_CPUSET in {path}: {value}")]
    InvalidPriorityCpuSet { path: PathBuf, value: String },
    #[error("claim purpose must contain non-whitespace text")]
    EmptyPurpose,
    #[error("claim purpose exceeds {PURPOSE_MAX_CHARS} characters")]
    PurposeTooLong,
    #[error("systemd stopped emitting subscribed unit lifecycle events")]
    LifecycleStreamClosed,
    #[error("systemd did not publish {CLAIM_UNIT} within {} seconds", START_TIMEOUT.as_secs())]
    StartTimedOut,
    #[error("CPU claim runtime path is not a private directory: {0}")]
    InvalidRuntimeDirectory(PathBuf),
    #[error(transparent)]
    Bus(#[from] zbus::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl ClaimSystem {
    pub(crate) async fn connect() -> Result<Self, ClaimError> {
        let session = Session::discover();
        let connection = Builder::address(session.bus_address.as_str())?
            .build()
            .await?;
        let system = Self {
            connection,
            session,
        };
        let manager = system.manager().await?;
        let (): () = manager.call("Subscribe", &()).await?;
        Ok(system)
    }

    pub(crate) async fn status(&self) -> Result<ClaimStatus, ClaimError> {
        let manager = self.manager().await?;
        let path: OwnedObjectPath = match manager.call("GetUnit", &(CLAIM_UNIT,)).await {
            Ok(path) => path,
            Err(error) if unit_absent(&error) => return Ok(ClaimStatus::Free),
            Err(error) => return Err(error.into()),
        };
        let unit = Proxy::new(
            &self.connection,
            SYSTEMD_DESTINATION,
            path,
            SYSTEMD_UNIT_INTERFACE,
        )
        .await?;
        let fields = tokio::try_join!(
            unit.get_property::<String>("Description"),
            unit.get_property::<u64>("ActiveEnterTimestamp"),
            manager.call::<_, _, Vec<(String, u32, String)>>("GetUnitProcesses", &(CLAIM_UNIT,),),
        );
        let (description, active_since_us, processes) = match fields {
            Ok(fields) => fields,
            Err(error) if unit_absent(&error) => return Ok(ClaimStatus::Free),
            Err(error) => return Err(error.into()),
        };
        Ok(ClaimStatus::Claimed(ClaimRecord {
            active_since_unix_ms: active_since_us / 1_000,
            process_count: processes.len(),
            purpose: description
                .strip_prefix(DESCRIPTION_PREFIX)
                .unwrap_or(&description)
                .to_owned(),
            representative_pid: processes.first().map(|(_, pid, _)| *pid),
        }))
    }

    pub(crate) async fn wait_until_free(
        &self,
        timeout: Duration,
    ) -> Result<ClaimStatus, ClaimError> {
        let manager = self.manager().await?;
        let mut removed = manager
            .receive_signal_with_args("UnitRemoved", &[(0, CLAIM_UNIT)])
            .await?;
        if matches!(self.status().await?, ClaimStatus::Free) {
            return Ok(ClaimStatus::Free);
        }

        let released = async {
            loop {
                let _event = removed
                    .next()
                    .await
                    .ok_or(ClaimError::LifecycleStreamClosed)?;
                if matches!(self.status().await?, ClaimStatus::Free) {
                    return Ok(ClaimStatus::Free);
                }
            }
        };
        match tokio::time::timeout(timeout, released).await {
            Ok(status) => status,
            Err(_) => self.status().await,
        }
    }

    pub(crate) async fn run(
        &self,
        purpose: &str,
        command: &[std::ffi::OsString],
        timeout: Duration,
    ) -> Result<RunOutcome, ClaimError> {
        let purpose = normalize_purpose(purpose)?;
        let priority_cpus = priority_cpu_set()?;
        let deadline = Instant::now() + timeout;

        loop {
            let Some(guard) = self.try_launch_guard()? else {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(RunOutcome::TimedOut(match self.status().await? {
                        ClaimStatus::Free => None,
                        ClaimStatus::Claimed(record) => Some(record),
                    }));
                }
                tokio::time::sleep(remaining.min(LAUNCH_RETRY)).await;
                continue;
            };

            match self.status().await? {
                ClaimStatus::Free => {
                    return self.launch(guard, &purpose, &priority_cpus, command).await;
                }
                ClaimStatus::Claimed(record) => {
                    drop(guard);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(RunOutcome::TimedOut(Some(record)));
                    }
                    if let ClaimStatus::Claimed(record) = self.wait_until_free(remaining).await? {
                        return Ok(RunOutcome::TimedOut(Some(record)));
                    }
                }
            }
        }
    }

    async fn launch(
        &self,
        guard: LaunchGuard,
        purpose: &str,
        priority_cpus: &str,
        command: &[std::ffi::OsString],
    ) -> Result<RunOutcome, ClaimError> {
        let manager = self.manager().await?;
        let mut created = manager
            .receive_signal_with_args("UnitNew", &[(0, CLAIM_UNIT)])
            .await?;
        let mut child = Command::new("/usr/bin/systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--expand-environment=no",
                &format!("--unit={CLAIM_UNIT}"),
                &format!("--description={DESCRIPTION_PREFIX}{purpose}"),
                &format!("--property=AllowedCPUs={priority_cpus}"),
            ])
            .arg("--")
            .args(["/usr/bin/taskset", "--cpu-list", priority_cpus])
            .args(command)
            .env("XDG_RUNTIME_DIR", &self.session.runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.session.bus_address)
            .spawn()?;

        let startup = tokio::time::timeout(START_TIMEOUT, created.next());
        tokio::pin!(startup);
        let early_status = tokio::select! {
            status = child.wait() => Some(status?),
            event = &mut startup => {
                match event {
                    Ok(Some(_)) => None,
                    Ok(None) => return Err(ClaimError::LifecycleStreamClosed),
                    Err(_) => {
                        if matches!(self.status().await?, ClaimStatus::Free) {
                            child.kill().await?;
                            let _status = child.wait().await?;
                            return Err(ClaimError::StartTimedOut);
                        }
                        None
                    }
                }
            }
        };
        drop(guard);
        let status = match early_status {
            Some(status) => status,
            None => child.wait().await?,
        };
        Ok(RunOutcome::Executed(status))
    }

    fn try_launch_guard(&self) -> Result<Option<LaunchGuard>, ClaimError> {
        let root = self.session.runtime.join(APP_DIRECTORY);
        prepare_runtime_directory(&root)?;
        let path = root.join(LAUNCH_LOCK);
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(ClaimError::InvalidRuntimeDirectory(path));
        }
        let mut options = OpenOptions::new();
        let _options = options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let _options = options.mode(0o600);
        }
        let file = options.open(path)?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(LaunchGuard(file))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn manager(&self) -> Result<Proxy<'_>, ClaimError> {
        Proxy::new(
            &self.connection,
            SYSTEMD_DESTINATION,
            SYSTEMD_MANAGER_PATH,
            SYSTEMD_MANAGER_INTERFACE,
        )
        .await
        .map_err(Into::into)
    }
}

impl Session {
    fn discover() -> Self {
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", geteuid().as_raw())));
        let bus_address = env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("unix:path={}/bus", runtime.display()));
        Self {
            bus_address,
            runtime,
        }
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        drop(FileExt::unlock(&self.0));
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

fn priority_cpu_set() -> Result<String, ClaimError> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or(ClaimError::MissingHome)?;
    let path = home.join(".config/affinity-lanes");
    let manifest = fs::read_to_string(&path)?;
    let value = manifest
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .find_map(|(key, value)| (key.trim() == "PRIORITY_CPUSET").then(|| value.trim()))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ClaimError::MissingPriorityCpuSet(path.clone()))?;
    if !valid_cpu_set(value) {
        return Err(ClaimError::InvalidPriorityCpuSet {
            path,
            value: value.to_owned(),
        });
    }
    Ok(value.to_owned())
}

fn valid_cpu_set(value: &str) -> bool {
    value.split(',').all(|part| {
        let mut bounds = part.split('-');
        let Some(start) = bounds.next().and_then(|number| number.parse::<u32>().ok()) else {
            return false;
        };
        match (bounds.next().map(str::parse::<u32>), bounds.next()) {
            (None, None) => true,
            (Some(Ok(end)), None) => start <= end,
            _ => false,
        }
    })
}

fn unit_absent(error: &zbus::Error) -> bool {
    matches!(
        error,
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.systemd1.NoSuchUnit"
                    | "org.freedesktop.DBus.Error.UnknownObject"
            )
    )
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
