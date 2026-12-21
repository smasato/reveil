//! Own the current user's reveil LaunchAgent, never its task data or running agents.

use crate::paths::Paths;
use eyre::Result;
use serde_json::Value;

/// Stable launchd label for the user agent.
pub const LABEL: &str = "com.github.smasato.reveil";

pub async fn install(paths: &Paths) -> Result<Value> {
    lifecycle(paths, Operation::Install).await
}

pub async fn status(paths: &Paths) -> Result<Value> {
    lifecycle(paths, Operation::Status).await
}

#[cfg(target_os = "macos")]
pub(crate) struct DoctorStatus {
    pub installed: bool,
    pub loaded: bool,
    pub running: bool,
    pub registered_path: Option<String>,
    pub daemon: Option<Value>,
}

#[cfg(target_os = "macos")]
pub(crate) async fn doctor_status(paths: &Paths) -> Result<DoctorStatus> {
    let host = launchd::System;
    launchd::Service::discover(paths, &host)
        .await?
        .doctor_status()
        .await
}

pub async fn restart(paths: &Paths) -> Result<Value> {
    lifecycle(paths, Operation::Restart).await
}

pub async fn uninstall(paths: &Paths) -> Result<Value> {
    lifecycle(paths, Operation::Uninstall).await
}

#[derive(Clone, Copy)]
enum Operation {
    Install,
    Status,
    Restart,
    Uninstall,
}

async fn lifecycle(paths: &Paths, operation: Operation) -> Result<Value> {
    #[cfg(target_os = "macos")]
    {
        let host = launchd::System;
        let service = launchd::Service::discover(paths, &host).await?;
        service.perform(operation).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (paths, operation);
        eyre::bail!("reveil service commands support only macOS user LaunchAgents")
    }
}

#[cfg(target_os = "macos")]
mod launchd {
    use super::{DoctorStatus, LABEL, Operation};
    use crate::{config, ipc, model::Command, paths::Paths};
    use eyre::{Context, Result, bail, eyre};
    use fs2::FileExt;
    use serde_json::{Value, json};
    use std::{
        ffi::OsStr,
        fmt::Write as _,
        fs::{File, Metadata, OpenOptions},
        io::{Read, Seek, SeekFrom, Write},
        os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        path::{Path, PathBuf},
        process::{Output, Stdio},
        time::Duration,
    };
    use tokio::io::AsyncWriteExt;

    const LAUNCHCTL: &str = "/bin/launchctl";
    const PLUTIL: &str = "/usr/bin/plutil";
    const NATIVE_TIMEOUT: Duration = Duration::from_secs(10);
    const IPC_TIMEOUT: Duration = Duration::from_secs(2);
    const READINESS_TIMEOUT: Duration = Duration::from_secs(20);
    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    const MAX_PLIST_BYTES: u64 = 1024 * 1024;

    // The seam is limited to native commands and read-only daemon IPC. Tests
    // model launchd's lifecycle without touching the real user domain or HOME.
    pub(super) trait Host {
        async fn command(
            &self,
            program: &str,
            arguments: &[&OsStr],
            input: Option<&[u8]>,
        ) -> Result<Output>;
        async fn daemon_status(&self, paths: &Paths) -> Result<Option<Value>>;
    }

    pub(super) struct System;

    impl Host for System {
        async fn command(
            &self,
            program: &str,
            arguments: &[&OsStr],
            input: Option<&[u8]>,
        ) -> Result<Output> {
            let mut child = tokio::process::Command::new(program)
                .args(arguments)
                .env("LC_ALL", "C")
                .env("LANG", "C")
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .wrap_err_with(|| format!("execute {program}"))?;
            tokio::time::timeout(NATIVE_TIMEOUT, async {
                if let Some(input) = input {
                    child.stdin.take().unwrap().write_all(input).await?;
                }
                child.wait_with_output().await
            })
            .await
            .map_err(|_| {
                eyre!(
                    "{program} timed out after {} seconds",
                    NATIVE_TIMEOUT.as_secs()
                )
            })?
            .wrap_err_with(|| format!("wait for {program}"))
        }

        async fn daemon_status(&self, paths: &Paths) -> Result<Option<Value>> {
            tokio::time::timeout(IPC_TIMEOUT, ipc::call_opt(paths, Command::Status))
                .await
                .map_err(|_| {
                    eyre!(
                        "timed out checking daemon IPC at {}",
                        paths.socket.display()
                    )
                })?
        }
    }

    pub(super) struct Service<'a, H> {
        paths: &'a Paths,
        host: &'a H,
        home: PathBuf,
        uid: u32,
        executable: PathBuf,
        search_path: Option<String>,
        readiness_timeout: Duration,
    }

    /// Unlocks explicitly: a concurrent fork may briefly hold a copy of the
    /// descriptor, and closing only this one would leave the lock taken.
    struct MutationLock(File);

    impl Drop for MutationLock {
        fn drop(&mut self) {
            let _ = self.0.unlock();
        }
    }

    struct Registration {
        value: Value,
        stamp: Metadata,
    }

    #[derive(Clone)]
    struct Job {
        program: String,
        arguments: Vec<String>,
        state: String,
        pid: Option<u32>,
    }

    struct Snapshot {
        registration: Option<Registration>,
        job: Option<Job>,
        daemon: Option<Value>,
    }

    impl Snapshot {
        fn running(&self) -> bool {
            self.job
                .as_ref()
                .is_some_and(|job| job.state == "running" && job.pid.is_some())
                && self.daemon.is_some()
        }
    }

    impl<'a, H: Host> Service<'a, H> {
        pub(super) async fn discover(paths: &'a Paths, host: &'a H) -> Result<Self> {
            let output = host
                .command("/usr/bin/id", &[OsStr::new("-u")], None)
                .await?;
            success(&output, "id -u")?;
            let uid: u32 = std::str::from_utf8(&output.stdout)?
                .trim()
                .parse()
                .wrap_err("id -u did not return a user ID")?;
            if uid == 0 {
                bail!("reveil service commands require a non-root macOS GUI user; do not use sudo");
            }
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| eyre!("HOME is not set"))?;
            let service = Self {
                paths,
                host,
                home,
                uid,
                executable: std::env::current_exe()
                    .wrap_err("locate the running reveil executable")?,
                search_path: std::env::var("PATH").ok().filter(|path| !path.is_empty()),
                readiness_timeout: READINESS_TIMEOUT,
            };
            service.validate_paths()?;
            Ok(service)
        }

        fn plist(&self) -> PathBuf {
            self.home
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist"))
        }

        fn log(&self) -> PathBuf {
            self.paths.state_dir.join("daemon.log")
        }

        fn target(&self) -> String {
            format!("gui/{}/{LABEL}", self.uid)
        }

        fn validate_paths(&self) -> Result<()> {
            for path in [
                &self.home,
                &self.paths.config,
                &self.paths.state_dir,
                &self.executable,
            ] {
                path_text(path)?;
            }
            if self.paths.socket != self.paths.state_dir.join("daemon.sock") {
                bail!("daemon socket does not belong to the selected state directory");
            }
            self.check_directory(&self.home, false)?;
            self.check_directory(&self.home.join("Library"), true)?;
            self.check_directory(&self.home.join("Library/LaunchAgents"), true)?;
            self.check_directory(&self.paths.state_dir, true)?;
            Ok(())
        }

        fn check_directory(&self, path: &Path, optional: bool) -> Result<()> {
            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(());
                }
                Err(error) => {
                    return Err(error).wrap_err_with(|| format!("inspect {}", path.display()));
                }
            };
            if !metadata.is_dir() || metadata.file_type().is_symlink() || metadata.uid() != self.uid
            {
                bail!(
                    "refusing unowned, symlink, or non-directory path {}",
                    path.display()
                );
            }
            if metadata.mode() & 0o022 != 0 {
                bail!("refusing group/other-writable directory {}", path.display());
            }
            Ok(())
        }

        fn owned_file(&self, path: &Path) -> Result<Option<Metadata>> {
            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).wrap_err_with(|| format!("inspect {}", path.display()));
                }
            };
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.uid() != self.uid
            {
                bail!(
                    "refusing unowned, symlink, or nonregular file {}",
                    path.display()
                );
            }
            if metadata.mode() & 0o022 != 0 {
                bail!("refusing group/other-writable file {}", path.display());
            }
            Ok(Some(metadata))
        }

        async fn parse_plist(&self, bytes: &[u8]) -> Result<Value> {
            let output = self
                .host
                .command(
                    PLUTIL,
                    &[
                        OsStr::new("-convert"),
                        OsStr::new("json"),
                        OsStr::new("-o"),
                        OsStr::new("-"),
                        OsStr::new("--"),
                        OsStr::new("-"),
                    ],
                    Some(bytes),
                )
                .await?;
            success(&output, "plutil validation")?;
            serde_json::from_slice(&output.stdout).wrap_err("plutil returned invalid JSON")
        }

        fn identity(&self, arguments: &[String], program: Option<&str>) -> Result<()> {
            let binary = arguments
                .first()
                .ok_or_else(|| eyre!("registration has no executable"))?;
            path_text(Path::new(binary))?;
            if binary != path_text(&self.executable)?
                && Path::new(binary).file_name() != Some(OsStr::new("reveil"))
            {
                bail!("service ownership conflict: another program is registered: {binary}");
            }
            if let Some(program) = program
                && program != binary
            {
                bail!("service ownership conflict: Program differs from ProgramArguments");
            }
            let mut config = None;
            let mut state = None;
            let mut verbs = Vec::with_capacity(2);
            let mut index = 1;
            while index < arguments.len() {
                match arguments[index].as_str() {
                    "--config" | "--state-dir" => {
                        let option = &arguments[index];
                        index += 1;
                        let value = arguments
                            .get(index)
                            .ok_or_else(|| eyre!("missing value for {option}"))?;
                        let slot = if option == "--config" {
                            &mut config
                        } else {
                            &mut state
                        };
                        if slot.replace(value.as_str()).is_some() {
                            bail!("service ownership conflict: duplicate {option}");
                        }
                    }
                    verb => verbs.push(verb),
                }
                index += 1;
            }
            if verbs != ["daemon", "run"]
                || config != Some(path_text(&self.paths.config)?)
                || state != Some(path_text(&self.paths.state_dir)?)
            {
                bail!(
                    "service ownership conflict: registered command/config/state differs; uninstall with the original --config and --state-dir first"
                );
            }
            Ok(())
        }

        fn plist_identity(&self, value: &Value) -> Result<()> {
            if value["Label"] != LABEL {
                bail!("service ownership conflict: plist label is not {LABEL}");
            }
            let arguments = string_arguments(&value["ProgramArguments"])?;
            let program = value
                .get("Program")
                .map(|program| {
                    program
                        .as_str()
                        .ok_or_else(|| eyre!("plist Program is not a string"))
                })
                .transpose()?;
            self.identity(&arguments, program)
        }

        async fn registration(&self) -> Result<Option<Registration>> {
            let path = self.plist();
            let Some(stamp) = self.owned_file(&path)? else {
                return Ok(None);
            };
            let file = File::open(&path).wrap_err_with(|| format!("open {}", path.display()))?;
            same_file(&stamp, &file.metadata()?, &path)?;
            let mut bytes = Vec::with_capacity(stamp.len().min(MAX_PLIST_BYTES) as usize);
            file.take(MAX_PLIST_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_PLIST_BYTES {
                bail!(
                    "registration {} exceeds the plist size limit",
                    path.display()
                );
            }
            let value = self
                .parse_plist(&bytes)
                .await
                .wrap_err_with(|| format!("read registration {}", path.display()))?;
            self.plist_identity(&value)?;
            Ok(Some(Registration { value, stamp }))
        }

        async fn live_job(&self) -> Result<Option<Job>> {
            let target = self.target();
            let output = self
                .host
                .command(LAUNCHCTL, &[OsStr::new("print"), OsStr::new(&target)], None)
                .await?;
            if missing_job(&output, self.uid) {
                return Ok(None);
            }
            success(&output, "launchctl print")?;
            let text = std::str::from_utf8(&output.stdout)
                .wrap_err("launchctl print returned non-UTF-8 output")?;
            let (path, job) = parse_job(text)?;
            let plist = self.plist();
            if Path::new(&path) != plist
                && Path::new(&path)
                    != std::fs::canonicalize(&self.home)?.join(plist.strip_prefix(&self.home)?)
            {
                bail!(
                    "service ownership conflict: live {LABEL} uses registration {path}, not {}",
                    plist.display()
                );
            }
            self.identity(&job.arguments, Some(&job.program))?;
            Ok(Some(job))
        }

        async fn daemon_status(&self) -> Result<Option<Value>> {
            match std::fs::symlink_metadata(&self.paths.socket) {
                Ok(metadata) if !metadata.file_type().is_socket() || metadata.uid() != self.uid => {
                    bail!(
                        "refusing unowned or non-socket daemon endpoint {}",
                        self.paths.socket.display()
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).wrap_err("inspect daemon socket"),
            }
            self.host.daemon_status(self.paths).await
        }

        async fn inspect(&self) -> Result<Snapshot> {
            self.validate_paths()?;
            let registration = self.registration().await?;
            let (job, daemon) = self.observe().await?;
            Ok(Snapshot {
                registration,
                job,
                daemon,
            })
        }

        async fn observe(&self) -> Result<(Option<Job>, Option<Value>)> {
            let job = self.live_job().await?;
            let daemon = self.daemon_status().await?;
            if let (Some(job), Some(daemon)) = (&job, &daemon) {
                self.match_daemon(job, daemon)?;
            }
            Ok((job, daemon))
        }

        fn match_daemon(&self, job: &Job, daemon: &Value) -> Result<()> {
            if daemon["pid"].as_u64() != job.pid.map(u64::from)
                || daemon["config"].as_str() != Some(path_text(&self.paths.config)?)
                || daemon["state_dir"].as_str() != Some(path_text(&self.paths.state_dir)?)
                || job.pid.is_none()
            {
                bail!(
                    "service ownership conflict: IPC identity does not match the managed launchd PID/config/state; a foreground daemon may own {}; stop that scheduler explicitly, not its agents",
                    self.paths.socket.display()
                );
            }
            Ok(())
        }

        fn report(&self, snapshot: &Snapshot) -> Value {
            json!({
                "label": LABEL,
                "plist": self.plist(),
                "log": self.log(),
                "installed": snapshot.registration.is_some(),
                "loaded": snapshot.job.is_some(),
                "running": snapshot.running(),
                "pid": snapshot.job.as_ref().and_then(|job| job.pid),
                "state": snapshot.job.as_ref().map(|job| job.state.as_str()),
                "daemon": snapshot.daemon,
            })
        }

        pub(super) async fn doctor_status(&self) -> Result<DoctorStatus> {
            let snapshot = self.inspect().await?;
            let registered_path = snapshot.registration.as_ref().and_then(|r| {
                r.value["EnvironmentVariables"]["PATH"]
                    .as_str()
                    .map(str::to_owned)
            });
            Ok(DoctorStatus {
                installed: snapshot.registration.is_some(),
                loaded: snapshot.job.is_some(),
                running: snapshot.running(),
                registered_path,
                daemon: snapshot.daemon,
            })
        }

        pub(super) async fn perform(&self, operation: Operation) -> Result<Value> {
            let before = self.inspect().await?;
            if matches!(operation, Operation::Status) {
                return Ok(self.report(&before));
            }
            if matches!(operation, Operation::Uninstall)
                && before.registration.is_none()
                && before.job.is_none()
            {
                return Ok(self.report(&before));
            }
            if matches!(operation, Operation::Restart)
                && before.registration.is_none()
                && before.job.is_none()
            {
                bail!("service is not installed; run `reveil service install` first");
            }
            if matches!(operation, Operation::Install | Operation::Restart) {
                self.preflight_start(&before).await?;
                // Validate the entire proposal before even creating the mutation lock.
                self.proposal(before.registration.as_ref()).await?;
            }
            let mut lock = self.mutation_lock()?;
            // A concurrent command may have changed registration since preflight.
            let before = self.inspect().await?;
            match operation {
                Operation::Install | Operation::Restart => {
                    self.start(
                        &before,
                        matches!(operation, Operation::Restart),
                        &mut lock.0,
                    )
                    .await
                }
                Operation::Uninstall => self.remove(&before, &mut lock.0).await,
                Operation::Status => unreachable!(),
            }
        }

        async fn preflight_start(&self, snapshot: &Snapshot) -> Result<()> {
            if snapshot.job.is_none() && snapshot.daemon.is_some() {
                bail!(
                    "a foreground daemon already owns {}; stop that scheduler explicitly before installing/restarting the service; running agents need not be stopped",
                    self.paths.socket.display()
                );
            }
            // Enforce the same file-level safety boundary as daemon run.
            config::load_for_scheduler(&self.paths.config)
                .wrap_err("refusing service start: invalid configuration")?;
            let metadata = std::fs::metadata(&self.paths.config)?;
            if !metadata.is_file() || metadata.uid() != self.uid || metadata.mode() & 0o022 != 0 {
                bail!(
                    "refusing unowned, nonregular, or group/other-writable config {}",
                    self.paths.config.display()
                );
            }
            let binary = std::fs::metadata(&self.executable)
                .wrap_err_with(|| format!("inspect executable {}", self.executable.display()))?;
            if !binary.is_file() || binary.mode() & 0o022 != 0 {
                bail!(
                    "service executable must be a regular file not writable by group/others: {}",
                    self.executable.display()
                );
            }
            let executable = self
                .host
                .command(
                    "/bin/test",
                    &[OsStr::new("-x"), self.executable.as_os_str()],
                    None,
                )
                .await?;
            success(&executable, "executable permission check").wrap_err_with(|| {
                format!(
                    "{} is not executable by this user",
                    self.executable.display()
                )
            })?;
            if self.paths.socket.as_os_str().as_encoded_bytes().len() >= 104 {
                bail!("Unix socket path is too long; use a shorter --state-dir");
            }
            self.owned_file(&self.log())?;
            if !snapshot.running() {
                let mut config_lock = std::fs::canonicalize(&self.paths.config)?.into_os_string();
                config_lock.push(".reveil-daemon.lock");
                for path in [
                    PathBuf::from(config_lock),
                    self.paths.state_dir.join("daemon.lock"),
                ] {
                    if let Some(stamp) = self.owned_file(&path)? {
                        let file = OpenOptions::new().read(true).write(true).open(&path)?;
                        same_file(&stamp, &file.metadata()?, &path)?;
                        file.try_lock_exclusive().wrap_err_with(|| format!("another scheduler holds {}; stop its foreground daemon before starting this service", path.display()))?;
                        file.unlock()?;
                    }
                }
            }
            Ok(())
        }

        async fn proposal(&self, previous: Option<&Registration>) -> Result<(Value, String)> {
            if let Some(policy) =
                previous.and_then(|registration| registration.value.get("KeepAlive"))
                && policy != &json!({ "SuccessfulExit": false })
            {
                bail!(
                    "existing KeepAlive policy is not crash-only (SuccessfulExit=false); install/restart will not overwrite it; inspect the plist and deliberately uninstall first"
                );
            }
            let throttle = match previous.and_then(|registration| registration.value.get("ThrottleInterval")) {
                None => 10,
                Some(value) => value.as_u64().filter(|value| *value > 0 && *value <= i64::MAX as u64)
                    .ok_or_else(|| eyre!("existing ThrottleInterval must be a positive integer; install/restart will not overwrite it; deliberately uninstall first"))?,
            };
            let mut value = json!({
                "Label": LABEL,
                "ProgramArguments": [path_text(&self.executable)?, "daemon", "run", "--config", path_text(&self.paths.config)?, "--state-dir", path_text(&self.paths.state_dir)?],
                "RunAtLoad": true,
                "KeepAlive": { "SuccessfulExit": false },
                "ThrottleInterval": throttle,
                "StandardOutPath": path_text(&self.log())?,
                "StandardErrorPath": path_text(&self.log())?,
            });
            if let Some(path) = &self.search_path {
                if path.chars().any(char::is_control) {
                    bail!("PATH contains control characters and cannot be registered");
                }
                value["EnvironmentVariables"] = json!({ "PATH": path });
            }
            let xml = plist_xml(&value)?;
            let parsed = self.parse_plist(xml.as_bytes()).await?;
            if parsed != value {
                bail!("proposed LaunchAgent did not round-trip through plutil");
            }
            self.plist_identity(&parsed)?;
            Ok((value, xml))
        }

        fn mutation_lock(&self) -> Result<MutationLock> {
            self.validate_paths()?;
            let directory = self.home.join("Library/LaunchAgents");
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&directory)
                .wrap_err_with(|| format!("create {}", directory.display()))?;
            self.check_directory(&self.home.join("Library"), false)?;
            self.check_directory(&directory, false)?;
            let path = directory.join(format!(".{LABEL}.lock"));
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stamp = self
                        .owned_file(&path)?
                        .ok_or_else(|| eyre!("service lock disappeared; retry"))?;
                    let file = OpenOptions::new().read(true).write(true).open(&path)?;
                    same_file(&stamp, &file.metadata()?, &path)?;
                    file
                }
                Err(error) => return Err(error).wrap_err("create service lifecycle lock"),
            };
            file.try_lock_exclusive().wrap_err(
                "another reveil service command is in progress; retry after it completes",
            )?;
            // Never unlink this sidecar: all mutations must lock the same inode.
            Ok(MutationLock(file))
        }

        fn provision_log(&self) -> Result<()> {
            self.check_directory(&self.paths.state_dir, true)?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.paths.state_dir)?;
            self.check_directory(&self.paths.state_dir, false)?;
            std::fs::set_permissions(
                &self.paths.state_dir,
                std::fs::Permissions::from_mode(0o700),
            )?;
            let path = self.log();
            let file = if let Some(stamp) = self.owned_file(&path)? {
                let file = OpenOptions::new().append(true).open(&path)?;
                same_file(&stamp, &file.metadata()?, &path)?;
                file
            } else {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?
            };
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        }

        fn check_registration_unchanged(&self, previous: Option<&Registration>) -> Result<()> {
            let current = self.owned_file(&self.plist())?;
            match (previous, current) {
                (Some(previous), Some(current)) => {
                    same_file(&previous.stamp, &current, &self.plist())?;
                    if previous.stamp.len() != current.len()
                        || previous.stamp.mtime() != current.mtime()
                        || previous.stamp.mtime_nsec() != current.mtime_nsec()
                    {
                        bail!("registration changed during service operation; retry");
                    }
                }
                (None, None) => {}
                _ => bail!("registration changed during service operation; retry"),
            }
            Ok(())
        }

        fn pending_reload(lock: &mut File) -> Result<bool> {
            lock.seek(SeekFrom::Start(0))?;
            let mut marker = Vec::with_capacity(8);
            (&mut *lock).take(8).read_to_end(&mut marker)?;
            match marker.as_slice() {
                b"" => Ok(false),
                b"reload\n" => Ok(true),
                _ => bail!(
                    "service lifecycle lock contains an invalid recovery marker; inspect the lock file before retrying"
                ),
            }
        }

        fn mark_reload(lock: &mut File, pending: bool) -> Result<()> {
            if pending {
                lock.seek(SeekFrom::Start(0))?;
                lock.write_all(b"reload\n")?;
                lock.set_len(7)?;
            } else {
                lock.set_len(0)?;
            }
            lock.sync_all()
                .wrap_err("persist service registration recovery marker")
        }

        fn write_registration(&self, previous: Option<&Registration>, xml: &str) -> Result<()> {
            let path = self.plist();
            let temporary =
                path.with_file_name(format!(".{LABEL}.plist.tmp-{}", ulid::Ulid::generate()));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            let result: Result<()> = (|| {
                file.write_all(xml.as_bytes())?;
                file.sync_all()?;
                self.check_registration_unchanged(previous)?;
                std::fs::rename(&temporary, &path)?;
                File::open(path.parent().unwrap())?.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
            result.wrap_err_with(|| format!("atomically update {}; registration may already be written if directory sync failed", path.display()))
        }

        async fn launchctl(&self, action: &str, arguments: &[&OsStr]) -> Result<()> {
            let output = self.host.command(LAUNCHCTL, arguments, None).await?;
            success(&output, action)
        }

        async fn start(&self, before: &Snapshot, restart: bool, lock: &mut File) -> Result<Value> {
            if restart && before.registration.is_none() && before.job.is_none() {
                bail!("service is not installed; run `reveil service install` first");
            }
            self.preflight_start(before).await?;
            let (proposed, xml) = self.proposal(before.registration.as_ref()).await?;
            let changed = before
                .registration
                .as_ref()
                .is_none_or(|registration| registration.value != proposed);
            let live_matches = before.job.as_ref().is_none_or(|job| {
                proposed["ProgramArguments"]
                    .as_array()
                    .is_some_and(|arguments| {
                        arguments.len() == job.arguments.len()
                            && arguments
                                .iter()
                                .zip(&job.arguments)
                                .all(|(a, b)| a.as_str() == Some(b.as_str()))
                    })
            });
            let pending = Self::pending_reload(lock)?;
            if !restart && !changed && live_matches && !pending && before.running() {
                return Ok(self.report(before));
            }
            self.provision_log()?;
            let reload = before.job.as_ref().is_some_and(|job| {
                restart || changed || !live_matches || pending || job.pid.is_none()
            });
            if reload {
                // A failed native reload must remain distinguishable from an
                // unchanged live job, even when only PATH/log/policy changed.
                Self::mark_reload(lock, true)?;
            }
            if changed {
                self.write_registration(before.registration.as_ref(), &xml)?;
            }
            let target = self.target();
            if reload {
                self.launchctl("launchctl bootout", &[OsStr::new("bootout"), OsStr::new(&target)]).await
                    .wrap_err("service registration is retained, but unloading the previous job failed; retry service install/restart")?;
                self.wait_stopped(before.job.as_ref().and_then(|job| job.pid))
                    .await
                    .wrap_err(
                        "registration is retained; the previous service did not stop cleanly",
                    )?;
            }
            if before.job.is_none() || reload {
                let domain = format!("gui/{}", self.uid);
                let plist = self.plist();
                self.launchctl("launchctl bootstrap", &[OsStr::new("bootstrap"), OsStr::new(&domain), plist.as_os_str()]).await
                    .wrap_err_with(|| format!("registration is retained at {}; bootstrap failed, so retry `reveil service install`", plist.display()))?;
            }
            let after = self.wait_ready().await
                .wrap_err_with(|| format!("registration is retained at {}; service did not become ready; inspect {} and `reveil service status`, then retry install/restart", self.plist().display(), self.log().display()))?;
            Self::mark_reload(lock, false)?;
            Ok(self.report(&after))
        }

        async fn remove(&self, before: &Snapshot, lock: &mut File) -> Result<Value> {
            if let Some(job) = &before.job {
                let target = self.target();
                self.launchctl(
                    "launchctl bootout",
                    &[OsStr::new("bootout"), OsStr::new(&target)],
                )
                .await
                .wrap_err("uninstall failed; owned registration is retained")?;
                self.wait_stopped(job.pid).await.wrap_err(
                    "uninstall did not confirm service absence; owned registration is retained",
                )?;
            }
            self.check_registration_unchanged(before.registration.as_ref())?;
            if before.registration.is_some() {
                std::fs::remove_file(self.plist())
                    .wrap_err("remove owned LaunchAgent registration")?;
            }
            let after = self.inspect().await?;
            if after.registration.is_some() || after.job.is_some() {
                bail!("uninstall incomplete: registration or launchd job is still present");
            }
            Self::mark_reload(lock, false)?;
            Ok(self.report(&after))
        }

        async fn wait_ready(&self) -> Result<Snapshot> {
            tokio::time::timeout(self.readiness_timeout, async {
                let registration = self.registration().await?;
                loop {
                    self.validate_paths()?;
                    self.check_registration_unchanged(registration.as_ref())?;
                    let (job, daemon) = self.observe().await?;
                    if job.as_ref().is_some_and(|job| job.state == "running" && job.pid.is_some()) && daemon.is_some() {
                        return Ok(Snapshot { registration, job, daemon });
                    }
                    if job.is_none() && daemon.is_some() {
                        bail!("a foreground daemon appeared while starting the service; it has not been stopped");
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            }).await.map_err(|_| eyre!("timed out waiting for matching launchd and daemon IPC readiness"))?
        }

        async fn wait_stopped(&self, previous_pid: Option<u32>) -> Result<()> {
            // A stopping daemon can still accept a probe and then exit, or
            // refuse it, before answering. That is neither absence nor a
            // failure: keep polling, and report the last probe error only if
            // absence is never confirmed.
            let mut probe_error = None;
            let stopped: Result<Result<()>, _> = tokio::time::timeout(self.readiness_timeout, async {
                loop {
                    self.validate_paths()?;
                    let job = self.live_job().await?;
                    match self.daemon_status().await {
                        Ok(daemon) => {
                            probe_error = None;
                            if let (Some(job), Some(daemon)) = (&job, &daemon) {
                                self.match_daemon(job, daemon)?;
                            }
                            if job.is_none() {
                                match &daemon {
                                    None => return Ok(()),
                                    Some(daemon) if previous_pid.is_some()
                                        && daemon["pid"].as_u64() == previous_pid.map(u64::from)
                                        && daemon["config"].as_str() == Some(path_text(&self.paths.config)?)
                                        && daemon["state_dir"].as_str() == Some(path_text(&self.paths.state_dir)?) => {}
                                    Some(_) => bail!("a foreground daemon owns the socket after bootout; it has not been stopped"),
                                }
                            }
                        }
                        Err(error) => probe_error = Some(error),
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            }).await;
            match stopped {
                Ok(result) => result,
                Err(_) => Err(match probe_error {
                    Some(error) => error.wrap_err("timed out confirming managed service absence"),
                    None => eyre!("timed out confirming managed service absence"),
                }),
            }
        }
    }

    fn path_text(path: &Path) -> Result<&str> {
        let text = path
            .to_str()
            .ok_or_else(|| eyre!("service paths must be valid UTF-8: {}", path.display()))?;
        if !path.is_absolute() || text.chars().any(char::is_control) {
            bail!(
                "service paths must be absolute and contain no control characters: {}",
                path.display()
            );
        }
        Ok(text)
    }

    fn same_file(expected: &Metadata, actual: &Metadata, path: &Path) -> Result<()> {
        if expected.dev() != actual.dev() || expected.ino() != actual.ino() {
            bail!(
                "{} changed during service operation; refusing mutation",
                path.display()
            );
        }
        Ok(())
    }

    fn string_arguments(value: &Value) -> Result<Vec<String>> {
        value
            .as_array()
            .ok_or_else(|| eyre!("plist ProgramArguments is not an array"))?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| eyre!("plist argument is not a string"))
            })
            .collect()
    }

    fn success(output: &Output, action: &str) -> Result<()> {
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "{action} failed ({}): {}{}",
                output.status,
                stderr.trim(),
                if stdout.is_empty() {
                    String::new()
                } else {
                    format!("; {}", stdout.trim())
                }
            );
        }
        Ok(())
    }

    fn missing_job(output: &Output, uid: u32) -> bool {
        output.status.code() == Some(113)
            && output.stdout.is_empty()
            && String::from_utf8_lossy(&output.stderr).trim()
                == format!(
                    "Bad request.\nCould not find service \"{LABEL}\" in domain for user gui: {uid}"
                )
    }

    fn parse_job(text: &str) -> Result<(String, Job)> {
        let mut path = None;
        let mut program = None;
        let mut state = None;
        let mut pid = None;
        let mut arguments = Vec::new();
        let mut in_arguments = false;
        let mut saw_arguments = false;
        for line in text.lines() {
            if in_arguments {
                if line == "\t}" {
                    in_arguments = false;
                } else if let Some(argument) = line.strip_prefix("\t\t") {
                    arguments.push(argument.to_owned());
                } else {
                    bail!("unsupported launchctl arguments output");
                }
                continue;
            }
            let Some(field) = line
                .strip_prefix('\t')
                .filter(|field| !field.starts_with('\t'))
            else {
                continue;
            };
            let Some((key, value)) = field.split_once(" = ") else {
                continue;
            };
            match key {
                "path" => path = Some(value.to_owned()),
                "program" => program = Some(value.to_owned()),
                "state" => state = Some(value.to_owned()),
                "pid" => {
                    let value: u32 = value.parse().wrap_err("launchctl returned invalid PID")?;
                    if value == 0 {
                        bail!("launchctl returned PID zero");
                    }
                    pid = Some(value);
                }
                "arguments" if value == "{" => {
                    in_arguments = true;
                    saw_arguments = true;
                }
                _ => {}
            }
        }
        if in_arguments || !saw_arguments {
            bail!(
                "launchctl print did not expose complete ProgramArguments; refusing to infer ownership"
            );
        }
        let state = state.ok_or_else(|| eyre!("launchctl print has no job state"))?;
        if state == "running" && pid.is_none() {
            bail!("launchctl reports a running job without a PID");
        }
        Ok((
            path.ok_or_else(|| eyre!("launchctl print has no registration path"))?,
            Job {
                program: program.ok_or_else(|| eyre!("launchctl print has no program"))?,
                arguments,
                state,
                pid,
            },
        ))
    }

    fn plist_xml(value: &Value) -> Result<String> {
        fn escaped(out: &mut String, text: &str) {
            for character in text.chars() {
                match character {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    '\'' => out.push_str("&apos;"),
                    character => out.push(character),
                }
            }
        }
        fn render(out: &mut String, value: &Value) -> Result<()> {
            match value {
                Value::Object(entries) => {
                    out.push_str("<dict>\n");
                    for (key, value) in entries {
                        out.push_str("<key>");
                        escaped(out, key);
                        out.push_str("</key>\n");
                        render(out, value)?;
                    }
                    out.push_str("</dict>\n");
                }
                Value::Array(values) => {
                    out.push_str("<array>\n");
                    for value in values {
                        render(out, value)?;
                    }
                    out.push_str("</array>\n");
                }
                Value::String(text) => {
                    out.push_str("<string>");
                    escaped(out, text);
                    out.push_str("</string>\n");
                }
                Value::Bool(true) => out.push_str("<true/>\n"),
                Value::Bool(false) => out.push_str("<false/>\n"),
                Value::Number(number) if number.is_i64() || number.is_u64() => {
                    writeln!(out, "<integer>{number}</integer>").unwrap();
                }
                _ => bail!("unsupported value in generated LaunchAgent"),
            }
            Ok(())
        }
        let mut xml = String::with_capacity(2048);
        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n");
        render(&mut xml, value)?;
        xml.push_str("</plist>\n");
        Ok(xml)
    }

    #[cfg(test)]
    #[path = "tests.rs"]
    mod tests;
}
