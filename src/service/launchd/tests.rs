use super::*;
use std::{
    cell::RefCell,
    os::unix::{fs::symlink, process::ExitStatusExt},
};

#[derive(Clone)]
struct SimulatedJob {
    path: PathBuf,
    value: Value,
    pid: Option<u32>,
}

struct NativeFailure {
    action: &'static str,
    code: i32,
    message: &'static str,
}

struct FakeState {
    job: Option<SimulatedJob>,
    next_pid: u32,
    foreground: Option<Value>,
    serve_ipc: bool,
    ipc_error: Option<&'static str>,
    /// IPC probes that fail after the next bootout, as a stopping daemon's do.
    ipc_failures_after_bootout: u32,
    ipc_failures: u32,
    failure: Option<NativeFailure>,
    uid: u32,
}

struct FakeHost(RefCell<FakeState>);

impl FakeHost {
    fn new(uid: u32) -> Self {
        Self(RefCell::new(FakeState {
            job: None,
            next_pid: 1000,
            foreground: None,
            serve_ipc: true,
            ipc_error: None,
            ipc_failures_after_bootout: 0,
            ipc_failures: 0,
            failure: None,
            uid,
        }))
    }

    fn fail(&self, action: &'static str, code: i32, message: &'static str) {
        self.0.borrow_mut().failure = Some(NativeFailure {
            action,
            code,
            message,
        });
    }

    fn job(&self) -> Option<SimulatedJob> {
        self.0.borrow().job.clone()
    }

    fn load(&self, path: PathBuf, value: Value, running: bool) {
        self.0.borrow_mut().job = Some(SimulatedJob {
            path,
            value,
            pid: running.then_some(999),
        });
    }

    fn stop_daemon(&self) {
        self.0.borrow_mut().job.as_mut().unwrap().pid = None;
    }
}

fn output(code: i32, stdout: String, stderr: String) -> Output {
    Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: stdout.into_bytes(),
        stderr: stderr.into_bytes(),
    }
}

fn absent(uid: u32) -> Output {
    output(
        113,
        String::new(),
        format!("Bad request.\nCould not find service \"{LABEL}\" in domain for user gui: {uid}\n"),
    )
}

impl Host for FakeHost {
    async fn command(
        &self,
        program: &str,
        arguments: &[&OsStr],
        input: Option<&[u8]>,
    ) -> Result<Output> {
        if program == PLUTIL || program == "/bin/test" {
            // Parse real plists/check permissions, but never execute the daemon,
            // invoke launchctl, or alter the process environment in these tests.
            return System.command(program, arguments, input).await;
        }
        if program == "/usr/bin/id" {
            return Ok(output(
                0,
                format!("{}\n", self.0.borrow().uid),
                String::new(),
            ));
        }
        assert_eq!(program, LAUNCHCTL);
        let action = arguments[0].to_str().unwrap();
        {
            let mut state = self.0.borrow_mut();
            if state
                .failure
                .as_ref()
                .is_some_and(|failure| failure.action == action)
            {
                let failure = state.failure.take().unwrap();
                return Ok(output(
                    failure.code,
                    String::new(),
                    failure.message.to_owned(),
                ));
            }
        }
        match action {
            "print" => {
                let state = self.0.borrow();
                let Some(job) = &state.job else {
                    return Ok(absent(state.uid));
                };
                let arguments = string_arguments(&job.value["ProgramArguments"])?;
                let mut text = format!(
                    "gui/{}/{LABEL} = {{\n\tpath = {}\n\tstate = {}\n\tprogram = {}\n\targuments = {{\n",
                    state.uid,
                    job.path.display(),
                    if job.pid.is_some() {
                        "running"
                    } else {
                        "not running"
                    },
                    job.value
                        .get("Program")
                        .and_then(Value::as_str)
                        .unwrap_or(&arguments[0])
                );
                for argument in arguments {
                    writeln!(text, "\t\t{argument}").unwrap();
                }
                text.push_str("\t}\n");
                if let Some(pid) = job.pid {
                    writeln!(text, "\tpid = {pid}").unwrap();
                }
                // Nested states come after the job state in actual launchctl output.
                text.push_str("\tresource coalition = {\n\t\tstate = active\n\t}\n}\n");
                Ok(output(0, text, String::new()))
            }
            "bootstrap" => {
                let path = PathBuf::from(arguments[2]);
                let bytes = std::fs::read(&path)?;
                let parsed = System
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
                        Some(&bytes),
                    )
                    .await?;
                success(&parsed, "fixture plist")?;
                let value = serde_json::from_slice(&parsed.stdout)?;
                let mut state = self.0.borrow_mut();
                if state.job.is_some() {
                    return Ok(output(5, String::new(), "job already loaded".to_owned()));
                }
                state.next_pid += 1;
                let pid = state.next_pid;
                state.job = Some(SimulatedJob {
                    path,
                    value,
                    pid: Some(pid),
                });
                Ok(output(0, String::new(), String::new()))
            }
            "bootout" => {
                let mut state = self.0.borrow_mut();
                state.ipc_failures = std::mem::take(&mut state.ipc_failures_after_bootout);
                if state.job.take().is_none() {
                    return Ok(absent(state.uid));
                }
                Ok(output(0, String::new(), String::new()))
            }
            _ => panic!("unexpected service native action: {action}"),
        }
    }

    async fn daemon_status(&self, _paths: &Paths) -> Result<Option<Value>> {
        let mut state = self.0.borrow_mut();
        if state.ipc_failures > 0 {
            state.ipc_failures -= 1;
            bail!("daemon closed the socket without replying");
        }
        if let Some(error) = state.ipc_error {
            bail!("{error}");
        }
        if let Some(foreground) = &state.foreground {
            return Ok(Some(foreground.clone()));
        }
        if !state.serve_ipc {
            return Ok(None);
        }
        Ok(state.job.as_ref().and_then(|job| job.pid.map(|pid| {
            let arguments = job.value["ProgramArguments"].as_array().unwrap();
            let config = arguments.iter().position(|argument| argument == "--config").unwrap();
            let state = arguments.iter().position(|argument| argument == "--state-dir").unwrap();
            json!({ "pid": pid, "config": arguments[config + 1], "state_dir": arguments[state + 1] })
        })))
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    home: PathBuf,
    binary: PathBuf,
    paths: Paths,
    preserved: Vec<(PathBuf, Vec<u8>)>,
    uid: u32,
}

impl Fixture {
    fn new() -> Self {
        Self::with_names("config.toml", "s", "bin")
    }

    fn with_names(config: &str, state: &str, bin: &str) -> Self {
        let directory = tempfile::Builder::new().prefix("rev-").tempdir().unwrap();
        let root = directory.path();
        let home = root.join("home");
        let binary = root.join(bin).join("reveil");
        let state_dir = root.join(state);
        for path in [
            &home,
            binary.parent().unwrap(),
            &state_dir,
            &state_dir.join("runs"),
        ] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .unwrap();
        }
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = Paths {
            config: root.join(config),
            socket: state_dir.join("daemon.sock"),
            database: state_dir.join("state.sqlite3"),
            runs_dir: state_dir.join("runs"),
            state_dir,
        };
        std::fs::write(&paths.config, "[settings]\nmax_concurrent = 1\n").unwrap();
        std::fs::set_permissions(&paths.config, std::fs::Permissions::from_mode(0o600)).unwrap();
        let db = rusqlite::Connection::open(&paths.database).unwrap();
        db.execute_batch("CREATE TABLE history (run TEXT); INSERT INTO history VALUES ('existing native session');").unwrap();
        drop(db);
        let result = paths.runs_dir.join("result.txt");
        let native = paths.state_dir.join("native-session.json");
        let worktree = root.join("worktree-content");
        std::fs::write(&result, "existing result").unwrap();
        std::fs::write(&native, "existing session/tab refs").unwrap();
        std::fs::write(&worktree, "uncommitted agent work").unwrap();
        let preserved = [&paths.config, &paths.database, &result, &native, &worktree]
            .into_iter()
            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
            .collect();
        let uid = std::fs::metadata(&home).unwrap().uid();
        Self {
            _directory: directory,
            home,
            binary,
            paths,
            preserved,
            uid,
        }
    }

    fn service<'a>(&'a self, host: &'a FakeHost) -> Service<'a, FakeHost> {
        Service {
            paths: &self.paths,
            host,
            home: self.home.clone(),
            uid: self.uid,
            executable: self.binary.clone(),
            search_path: Some("/opt/reveil/bin:/usr/bin:/bin".to_owned()),
            readiness_timeout: READINESS_TIMEOUT,
        }
    }

    fn manual_plist(&self) -> Value {
        json!({
            "Label": LABEL,
            "ProgramArguments": [self.binary, "daemon", "run", "--config", self.paths.config, "--state-dir", self.paths.state_dir],
            "RunAtLoad": true,
            "KeepAlive": { "SuccessfulExit": false },
            "ThrottleInterval": 10,
            "StandardOutPath": self.paths.state_dir.join("daemon.log"),
            "StandardErrorPath": self.paths.state_dir.join("daemon.log"),
            "EnvironmentVariables": { "PATH": "/opt/reveil/bin:/usr/bin:/bin" },
        })
    }

    fn register(&self, service: &Service<'_, FakeHost>, value: &Value) -> Vec<u8> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(service.plist().parent().unwrap())
            .unwrap();
        let bytes = plist_xml(value).unwrap().into_bytes();
        std::fs::write(service.plist(), &bytes).unwrap();
        std::fs::set_permissions(service.plist(), std::fs::Permissions::from_mode(0o600)).unwrap();
        bytes
    }

    fn assert_preserved(&self) {
        for (path, bytes) in &self.preserved {
            assert_eq!(&std::fs::read(path).unwrap(), bytes, "{}", path.display());
        }
    }
}

#[tokio::test]
async fn diagnostics_read_the_registered_path_without_starting_the_agent() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let mut registration = fixture.manual_plist();
    registration["EnvironmentVariables"]["PATH"] = json!("/bin");
    fixture.register(&service, &registration);
    let status = service.doctor_status().await.unwrap();
    assert!(status.installed && !status.loaded);
    assert_eq!(status.registered_path.as_deref(), Some("/bin"));
    assert!(host.job().is_none());
    fixture.assert_preserved();
}

#[tokio::test]
async fn canonical_launchd_path_matches_an_aliased_home_even_after_plist_removal() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let mut service = fixture.service(&host);
    let value = fixture.manual_plist();
    fixture.register(&service, &value);
    host.load(std::fs::canonicalize(service.plist()).unwrap(), value, true);
    let alias = fixture._directory.path().join("alias");
    symlink(fixture._directory.path(), &alias).unwrap();
    service.home = alias.join("home");

    assert_eq!(
        service.perform(Operation::Status).await.unwrap()["running"],
        true
    );
    std::fs::remove_file(service.plist()).unwrap();
    let removed = service.perform(Operation::Uninstall).await.unwrap();
    assert_eq!(removed["installed"], false);
    assert_eq!(removed["loaded"], false);
    assert!(host.job().is_none());
    fixture.assert_preserved();
}

#[tokio::test]
async fn install_preserves_a_healthy_pid_and_restarts_stopped_jobs_without_rewriting_the_plist() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    assert_eq!(first["installed"], true);
    assert_eq!(first["loaded"], true);
    assert_eq!(first["running"], true);
    let inode = std::fs::metadata(service.plist()).unwrap().ino();
    let second = service.perform(Operation::Install).await.unwrap();
    assert_eq!(second["pid"], first["pid"]);
    assert_eq!(std::fs::metadata(service.plist()).unwrap().ino(), inode);
    host.stop_daemon();
    let stopped = service.perform(Operation::Status).await.unwrap();
    assert_eq!(stopped["loaded"], true);
    assert_eq!(stopped["running"], false);
    let started = service.perform(Operation::Install).await.unwrap();
    assert_eq!(started["running"], true);
    assert_ne!(started["pid"], first["pid"]);
    assert_eq!(std::fs::metadata(service.plist()).unwrap().ino(), inode);
    assert_eq!(
        std::fs::metadata(&fixture.paths.state_dir).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(service.log()).unwrap().mode() & 0o777,
        0o600
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn explicit_restart_refreshes_registration_and_preserves_all_task_data() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let mut service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    service.search_path = Some("/different/bin:/usr/bin:/bin".to_owned());
    let restarted = service.perform(Operation::Restart).await.unwrap();
    assert_ne!(restarted["pid"], first["pid"]);
    assert_eq!(restarted["running"], true);
    assert_eq!(
        host.job().unwrap().value["EnvironmentVariables"]["PATH"],
        "/different/bin:/usr/bin:/bin"
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn legacy_binary_migration_keeps_crash_throttle_and_does_not_copy_secrets() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let old_binary = fixture.home.join("old-bin/reveil");
    let mut legacy = fixture.manual_plist();
    legacy["ProgramArguments"][0] = json!(old_binary);
    legacy["ThrottleInterval"] = json!(23);
    legacy["EnvironmentVariables"]["SESSION_TOKEN"] = json!("must not migrate");
    fixture.register(&service, &legacy);
    host.load(service.plist(), legacy, true);
    let old = service.perform(Operation::Status).await.unwrap();
    assert_eq!(old["running"], true); // The old binary no longer exists.
    let upgraded = service.perform(Operation::Install).await.unwrap();
    assert_ne!(upgraded["pid"], old["pid"]);
    let registered = host.job().unwrap().value;
    assert_eq!(registered["ProgramArguments"][0], json!(fixture.binary));
    assert_eq!(registered["KeepAlive"], json!({ "SuccessfulExit": false }));
    assert_eq!(registered["ThrottleInterval"], 23);
    assert_eq!(
        registered["EnvironmentVariables"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert!(
        registered["EnvironmentVariables"]
            .get("SESSION_TOKEN")
            .is_none()
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn changed_config_or_state_registration_is_never_overwritten_or_unloaded() {
    for field in [4, 6] {
        let fixture = Fixture::new();
        let host = FakeHost::new(fixture.uid);
        let service = fixture.service(&host);
        let mut value = fixture.manual_plist();
        value["ProgramArguments"][field] = json!(fixture.home.join("different-owner"));
        let original = fixture.register(&service, &value);
        host.load(service.plist(), value, true);
        for operation in [Operation::Install, Operation::Restart, Operation::Uninstall] {
            let error = service.perform(operation).await.unwrap_err();
            assert!(
                error.to_string().contains("ownership conflict"),
                "{error:#}"
            );
            assert_eq!(host.job().unwrap().pid, Some(999));
            assert_eq!(std::fs::read(service.plist()).unwrap(), original);
        }
        assert!(!service.log().exists());
        assert!(
            !service
                .plist()
                .parent()
                .unwrap()
                .join(format!(".{LABEL}.lock"))
                .exists()
        );
        fixture.assert_preserved();
    }
}

#[tokio::test]
async fn a_different_program_is_not_adopted_even_with_matching_config_and_state() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let mut value = fixture.manual_plist();
    value["ProgramArguments"][0] = json!("/bin/sh");
    let original = fixture.register(&service, &value);
    for operation in [Operation::Install, Operation::Uninstall] {
        assert!(
            service
                .perform(operation)
                .await
                .unwrap_err()
                .to_string()
                .contains("another program")
        );
        assert_eq!(std::fs::read(service.plist()).unwrap(), original);
    }
    fixture.assert_preserved();
}

#[tokio::test]
async fn foreign_live_registration_conflicts_before_creating_local_registration() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    host.load(
        fixture
            .home
            .join("different/com.github.smasato.reveil.plist"),
        fixture.manual_plist(),
        true,
    );
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(error.to_string().contains("live"), "{error:#}");
    assert!(!service.plist().parent().unwrap().exists());
    assert_eq!(host.job().unwrap().pid, Some(999));
    fixture.assert_preserved();
}

#[tokio::test]
async fn live_program_must_match_its_arguments_before_unloading() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let value = fixture.manual_plist();
    let original = fixture.register(&service, &value);
    let mut live = value;
    live["Program"] = json!("/bin/sh");
    host.load(service.plist(), live, true);
    let error = service.perform(Operation::Uninstall).await.unwrap_err();
    assert!(error.to_string().contains("Program differs"), "{error:#}");
    assert_eq!(host.job().unwrap().pid, Some(999));
    assert_eq!(std::fs::read(service.plist()).unwrap(), original);
}

#[tokio::test]
async fn foreground_daemon_is_never_mistaken_for_or_stopped_as_the_service() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let foreground =
        json!({ "pid": 73, "config": fixture.paths.config, "state_dir": fixture.paths.state_dir });
    host.0.borrow_mut().foreground = Some(foreground.clone());
    let status = service.perform(Operation::Status).await.unwrap();
    assert_eq!(status["running"], false);
    assert_eq!(status["loaded"], false);
    assert_eq!(status["daemon"], foreground);
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(error.to_string().contains("foreground daemon"), "{error:#}");
    assert!(!service.plist().exists());
    assert!(!service.log().exists());
    let absent = service.perform(Operation::Uninstall).await.unwrap();
    assert_eq!(absent["installed"], false);
    assert_eq!(host.0.borrow().foreground, Some(foreground));
    fixture.assert_preserved();
}

#[tokio::test]
async fn mismatched_ipc_pid_or_paths_prevents_all_disruptive_operations() {
    for field in ["pid", "config", "state_dir"] {
        let fixture = Fixture::new();
        let host = FakeHost::new(fixture.uid);
        let service = fixture.service(&host);
        let installed = service.perform(Operation::Install).await.unwrap();
        let original = std::fs::read(service.plist()).unwrap();
        let mut wrong = installed["daemon"].clone();
        wrong[field] = if field == "pid" {
            json!(42)
        } else {
            json!("/different/path")
        };
        host.0.borrow_mut().foreground = Some(wrong.clone());
        for operation in [Operation::Install, Operation::Restart, Operation::Uninstall] {
            let error = service.perform(operation).await.unwrap_err();
            assert!(error.to_string().contains("IPC identity"), "{error:#}");
            assert_eq!(
                host.job().unwrap().pid.map(u64::from),
                installed["pid"].as_u64()
            );
            assert_eq!(std::fs::read(service.plist()).unwrap(), original);
            assert_eq!(host.0.borrow().foreground, Some(wrong.clone()));
        }
        fixture.assert_preserved();
    }
}

#[tokio::test]
async fn invalid_configuration_cannot_stop_an_existing_service() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    let original = std::fs::read(service.plist()).unwrap();
    std::fs::write(&fixture.paths.config, "[settings]\nunknown = true\n").unwrap();
    for operation in [Operation::Install, Operation::Restart] {
        let error = service.perform(operation).await.unwrap_err();
        assert!(format!("{error:#}").contains("invalid configuration"));
        assert_eq!(
            host.job().unwrap().pid.map(u64::from),
            first["pid"].as_u64()
        );
        assert_eq!(std::fs::read(service.plist()).unwrap(), original);
    }
    // Cleanup remains usable even when config and old executable have vanished.
    std::fs::remove_file(&fixture.paths.config).unwrap();
    std::fs::remove_file(&fixture.binary).unwrap();
    assert_eq!(
        service.perform(Operation::Status).await.unwrap()["running"],
        true
    );
    assert_eq!(
        service.perform(Operation::Uninstall).await.unwrap()["installed"],
        false
    );
    for (path, bytes) in fixture
        .preserved
        .iter()
        .filter(|(path, _)| path != &fixture.paths.config)
    {
        assert_eq!(&std::fs::read(path).unwrap(), bytes);
    }
}

#[tokio::test]
async fn native_bootstrap_failure_leaves_a_recoverable_registration_and_surfaces_the_error() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    host.fail("bootstrap", 5, "bootstrap: permission denied");
    let error = service.perform(Operation::Install).await.unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("permission denied") && message.contains("registration is retained"),
        "{message}"
    );
    assert!(service.plist().is_file());
    let stopped = service.perform(Operation::Status).await.unwrap();
    assert_eq!(stopped["installed"], true);
    assert_eq!(stopped["loaded"], false);
    let recovered = service.perform(Operation::Install).await.unwrap();
    assert_eq!(recovered["running"], true);
    fixture.assert_preserved();
}

#[tokio::test]
async fn failed_bootout_retains_owned_registration_and_running_scheduler() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    let original = std::fs::read(service.plist()).unwrap();
    host.fail("bootout", 5, "bootout: operation not permitted");
    let error = service.perform(Operation::Uninstall).await.unwrap_err();
    assert!(format!("{error:#}").contains("operation not permitted"));
    assert_eq!(std::fs::read(service.plist()).unwrap(), original);
    assert_eq!(
        host.job().unwrap().pid.map(u64::from),
        first["pid"].as_u64()
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn failed_update_bootout_is_recoverable_without_losing_the_old_live_identity() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let mut service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    service.search_path = Some("/new/bin:/usr/bin:/bin".to_owned());
    host.fail("bootout", 5, "cannot unload");
    assert!(
        format!(
            "{:#}",
            service.perform(Operation::Install).await.unwrap_err()
        )
        .contains("cannot unload")
    );
    assert_eq!(
        service.perform(Operation::Status).await.unwrap()["pid"],
        first["pid"]
    );
    let recovered = service.perform(Operation::Install).await.unwrap();
    assert_ne!(recovered["pid"], first["pid"]);
    assert_eq!(
        host.job().unwrap().value["EnvironmentVariables"]["PATH"],
        "/new/bin:/usr/bin:/bin"
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn failed_start_of_stopped_registration_is_recoverable_without_data_loss() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    service.perform(Operation::Install).await.unwrap();
    host.stop_daemon();
    host.fail("bootstrap", 5, "spawn refused");
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(format!("{error:#}").contains("spawn refused"));
    let status = service.perform(Operation::Status).await.unwrap();
    assert_eq!(status["installed"], true);
    assert_eq!(status["loaded"], false);
    assert_eq!(status["running"], false);
    assert_eq!(
        service.perform(Operation::Install).await.unwrap()["running"],
        true
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn readiness_is_bounded_and_missing_ipc_is_not_success() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    host.0.borrow_mut().serve_ipc = false;
    let mut service = fixture.service(&host);
    service.readiness_timeout = Duration::from_millis(20);
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(format!("{error:#}").contains("timed out"));
    let status = service.perform(Operation::Status).await.unwrap();
    assert_eq!(status["installed"], true);
    assert_eq!(status["loaded"], true);
    assert_eq!(status["running"], false);
    fixture.assert_preserved();
}

#[tokio::test]
async fn restart_waits_out_a_stopping_daemon_that_drops_its_probes() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    host.0.borrow_mut().ipc_failures_after_bootout = 3;
    let restarted = service.perform(Operation::Restart).await.unwrap();
    assert_eq!(restarted["running"], true);
    assert_ne!(restarted["pid"], first["pid"]);
    fixture.assert_preserved();
}

#[tokio::test]
async fn restart_reports_the_probe_error_when_the_old_daemon_never_answers_again() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let mut service = fixture.service(&host);
    service.readiness_timeout = Duration::from_millis(250);
    service.perform(Operation::Install).await.unwrap();
    host.0.borrow_mut().ipc_failures_after_bootout = u32::MAX;
    let error = service.perform(Operation::Restart).await.unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("timed out confirming"), "{message}");
    assert!(message.contains("without replying"), "{message}");
    fixture.assert_preserved();
}

#[tokio::test]
async fn native_and_ipc_errors_are_not_masked_as_service_absence() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    assert_eq!(
        service.perform(Operation::Status).await.unwrap()["loaded"],
        false
    );
    host.fail(
        "print",
        113,
        "Bad request.\npermission denied for domain gui",
    );
    assert!(
        format!(
            "{:#}",
            service.perform(Operation::Status).await.unwrap_err()
        )
        .contains("permission denied")
    );
    host.0.borrow_mut().ipc_error = Some("daemon closed without a valid RPC reply");
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(format!("{error:#}").contains("valid RPC reply"));
    assert!(!service.plist().exists());
    assert!(!service.log().exists());
    fixture.assert_preserved();
}

#[tokio::test]
async fn unsupported_keepalive_policy_is_preserved_but_can_be_inspected_and_uninstalled() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let mut legacy = fixture.manual_plist();
    legacy["KeepAlive"] = json!(true);
    let original = fixture.register(&service, &legacy);
    host.load(service.plist(), legacy, true);
    for operation in [Operation::Install, Operation::Restart] {
        let error = service.perform(operation).await.unwrap_err();
        assert!(error.to_string().contains("KeepAlive policy"), "{error:#}");
        assert_eq!(std::fs::read(service.plist()).unwrap(), original);
        assert_eq!(host.job().unwrap().pid, Some(999));
    }
    assert_eq!(
        service.perform(Operation::Status).await.unwrap()["running"],
        true
    );
    let removed = service.perform(Operation::Uninstall).await.unwrap();
    assert_eq!(removed["installed"], false);
    assert_eq!(removed["loaded"], false);
    fixture.assert_preserved();
}

#[tokio::test]
async fn symlink_and_nonregular_registration_are_never_followed_or_removed() {
    for symlink_registration in [true, false] {
        let fixture = Fixture::new();
        let host = FakeHost::new(fixture.uid);
        let service = fixture.service(&host);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(service.plist().parent().unwrap())
            .unwrap();
        let target = fixture.home.join("unrelated-file");
        std::fs::write(&target, "do not touch").unwrap();
        if symlink_registration {
            symlink(&target, service.plist()).unwrap();
        } else {
            std::fs::create_dir(service.plist()).unwrap();
        }
        for operation in [Operation::Install, Operation::Uninstall] {
            let error = service.perform(operation).await.unwrap_err();
            assert!(error.to_string().contains("nonregular file"), "{error:#}");
            assert!(std::fs::symlink_metadata(service.plist()).is_ok());
            assert_eq!(std::fs::read(&target).unwrap(), b"do not touch");
        }
        fixture.assert_preserved();
    }
}

#[tokio::test]
async fn a_symlink_log_target_is_not_chmodded_or_appended() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let target = fixture.home.join("unrelated-file");
    std::fs::write(&target, "keep private data").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&target, service.log()).unwrap();
    assert!(service.perform(Operation::Install).await.is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep private data");
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
    assert!(!service.plist().exists());
    fixture.assert_preserved();
}

#[tokio::test]
async fn mutation_lock_is_stable_across_uninstall_and_rejects_concurrent_start() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let lock = service.mutation_lock().unwrap();
    let lock_path = service
        .plist()
        .parent()
        .unwrap()
        .join(format!(".{LABEL}.lock"));
    let inode = std::fs::metadata(&lock_path).unwrap().ino();
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(error.to_string().contains("in progress"), "{error:#}");
    assert!(!service.plist().exists());
    assert!(!service.log().exists());
    drop(lock);
    service.perform(Operation::Install).await.unwrap();
    service.perform(Operation::Uninstall).await.unwrap();
    assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), inode);
    assert_eq!(
        service.perform(Operation::Uninstall).await.unwrap()["installed"],
        false
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn a_foreground_scheduler_on_the_same_config_cannot_be_started_into_a_crash_loop() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let mut name = std::fs::canonicalize(&fixture.paths.config)
        .unwrap()
        .into_os_string();
    name.push(".reveil-daemon.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(Path::new(&name))
        .unwrap();
    lock.try_lock_exclusive().unwrap();
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(format!("{error:#}").contains("another scheduler holds"));
    assert!(!service.plist().exists());
    assert!(!service.log().exists());
    fixture.assert_preserved();
}

#[tokio::test]
async fn native_plist_round_trip_preserves_metacharacters_and_space_in_every_selected_path() {
    let fixture = Fixture::with_names("c &<>'\".toml", "s &<>'\"", "b &<>'\"");
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let installed = service.perform(Operation::Install).await.unwrap();
    assert_eq!(installed["running"], true);
    assert_eq!(installed["daemon"]["config"], json!(fixture.paths.config));
    assert_eq!(
        installed["daemon"]["state_dir"],
        json!(fixture.paths.state_dir)
    );
    assert_eq!(
        host.job().unwrap().value["ProgramArguments"][0],
        json!(fixture.binary)
    );
    assert_eq!(
        host.job().unwrap().value["StandardErrorPath"],
        json!(service.log())
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn restart_of_absent_service_and_root_discovery_fail_without_mutation() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    assert!(
        service
            .perform(Operation::Restart)
            .await
            .unwrap_err()
            .to_string()
            .contains("not installed")
    );
    assert!(!service.plist().parent().unwrap().exists());
    let root = FakeHost::new(0);
    let result = Service::discover(&fixture.paths, &root).await;
    let error = match result {
        Ok(_) => panic!("root must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("non-root"));
    assert!(!service.plist().exists());
    assert!(!service.log().exists());
    fixture.assert_preserved();
}

#[tokio::test]
async fn incomplete_explicit_restart_is_resumed_by_install_instead_of_reported_unchanged() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    host.fail("bootout", 5, "restart unload refused");
    assert!(service.perform(Operation::Restart).await.is_err());
    let recovered = service.perform(Operation::Install).await.unwrap();
    assert_ne!(recovered["pid"], first["pid"]);
    assert_eq!(
        service.perform(Operation::Install).await.unwrap()["pid"],
        recovered["pid"]
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn unsafe_throttle_cannot_be_silently_overwritten_but_cleanup_remains_available() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let mut value = fixture.manual_plist();
    value["ThrottleInterval"] = json!(0);
    let original = fixture.register(&service, &value);
    let error = service.perform(Operation::Install).await.unwrap_err();
    assert!(error.to_string().contains("ThrottleInterval"), "{error:#}");
    assert_eq!(std::fs::read(service.plist()).unwrap(), original);
    assert_eq!(
        service.perform(Operation::Status).await.unwrap()["installed"],
        true
    );
    assert_eq!(
        service.perform(Operation::Uninstall).await.unwrap()["installed"],
        false
    );
    fixture.assert_preserved();
}

#[tokio::test]
async fn nonexecutable_current_binary_cannot_disrupt_a_running_service() {
    let fixture = Fixture::new();
    let host = FakeHost::new(fixture.uid);
    let service = fixture.service(&host);
    let first = service.perform(Operation::Install).await.unwrap();
    let original = std::fs::read(service.plist()).unwrap();
    std::fs::set_permissions(&fixture.binary, std::fs::Permissions::from_mode(0o644)).unwrap();
    let error = service.perform(Operation::Restart).await.unwrap_err();
    assert!(format!("{error:#}").contains("not executable"), "{error:#}");
    assert_eq!(
        host.job().unwrap().pid.map(u64::from),
        first["pid"].as_u64()
    );
    assert_eq!(std::fs::read(service.plist()).unwrap(), original);
    fixture.assert_preserved();
}
