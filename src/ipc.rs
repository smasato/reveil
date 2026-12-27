//! Client side of the daemon's private Unix-socket RPC.
//!
//! One NDJSON exchange per call: the client sends `{"id","command"}` and the
//! daemon answers `{"id","result","error"}`. Replies are bounded and only a
//! response whose `id` echoes the request's is accepted, so stray bytes on a
//! shared socket can never be mistaken for an answer.

use crate::model::{Command, CommandError, ErrorCode, RpcRequest, RpcResponse};
use crate::paths::Paths;
use chrono::{DateTime, Utc};
use eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Largest request accepted by the daemon, including the RPC envelope and newline.
pub(crate) const MAX_REQUEST_BYTES: u64 = 8 << 20;
/// Largest reply the daemon may send before it is cut off.
pub(crate) const MAX_REPLY_BYTES: u64 = 4 * 1024 * 1024;
/// How long to wait for each socket step before giving up.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Most unrelated lines tolerated before the matching reply.
const MAX_FOREIGN_LINES: u64 = 16;

/// Older daemons ignore unknown envelope fields, but reject unknown command fields.
#[derive(Serialize, Deserialize)]
pub(crate) struct Envelope {
    #[serde(flatten)]
    pub request: RpcRequest,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_freshness_inputs: bool,
}

/// Both nullable fields must be present: a missing input cannot confirm a match.
#[derive(Serialize, Deserialize, PartialEq)]
pub(crate) struct FreshnessInputs {
    pub enabled: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub max_unchecked_secs: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub next: Option<DateTime<Utc>>,
}

/// Send `command` to the daemon and return its result payload.
///
/// Fails with an actionable error when the daemon is not running and never
/// starts it: the scheduler's lifecycle is the user's business, not the
/// CLI's.
pub async fn call(paths: &Paths, command: Command) -> Result<Value> {
    match call_opt(paths, command).await? {
        Some(value) => Ok(value),
        None => Err(CommandError::new(ErrorCode::DaemonUnavailable, format!(
            "reveil daemon is not running (no listener on {}); start it with `reveil daemon run` or `reveil service install`",
            paths.socket.display()
        )).into()),
    }
}

/// Like [`call`], but returns `Ok(None)` only when the daemon is provably
/// absent — no socket file, or a refusal while connecting — while every
/// mid-call failure stays an error. Lets read-only commands fall back to the
/// on-disk store without masking a live-but-broken daemon.
pub async fn call_opt(paths: &Paths, command: Command) -> Result<Option<Value>> {
    request(paths, command, false).await
}

pub(crate) async fn status_with_freshness_inputs(paths: &Paths) -> Result<Option<Value>> {
    request(paths, Command::Status, true).await
}

async fn request(
    paths: &Paths,
    command: Command,
    include_freshness_inputs: bool,
) -> Result<Option<Value>> {
    if !paths.socket.try_exists().unwrap_or(true) {
        return Ok(None);
    }
    let stream = match connect(paths).await? {
        Some(stream) => stream,
        None => return Ok(None),
    };
    exchange(
        stream,
        Envelope {
            request: RpcRequest {
                id: ulid::Ulid::generate().to_string(),
                command,
            },
            include_freshness_inputs,
        },
    )
    .await
    .map(Some)
}

/// Connect with a timeout, treating "nothing is listening" as daemon-absent.
async fn connect(paths: &Paths) -> Result<Option<UnixStream>> {
    match tokio::time::timeout(CALL_TIMEOUT, UnixStream::connect(&paths.socket)).await {
        Ok(Ok(stream)) => Ok(Some(stream)),
        Ok(Err(error)) if absent(&error) => Ok(None),
        Ok(Err(error)) => Err(error).wrap_err_with(|| {
            format!("connect to daemon socket {} failed", paths.socket.display())
        }),
        Err(_) => Err(eyre!(
            "timed out connecting to daemon socket {}",
            paths.socket.display()
        )),
    }
}

/// One bounded request/response round trip on an open socket.
async fn exchange(stream: UnixStream, envelope: Envelope) -> Result<Value> {
    let mut payload = serde_json::to_vec(&envelope).wrap_err("serialize RPC request")?;
    let request = envelope.request;
    payload.push(b'\n');

    let (reader, mut writer) = stream.into_split();
    tokio::time::timeout(CALL_TIMEOUT, async {
        writer
            .write_all(&payload)
            .await
            .wrap_err("failed writing request to daemon socket")?;
        writer.shutdown().await.wrap_err("failed closing request")
    })
    .await
    .map_err(|_| eyre!("timed out sending request to daemon"))??;

    let mut limited = reader.take(MAX_REPLY_BYTES);
    let mut lines = BufReader::new(&mut limited).lines();
    let mut foreign = 0u64;
    loop {
        let next = tokio::time::timeout(CALL_TIMEOUT, lines.next_line()).await;
        match next {
            Ok(Ok(Some(line))) => {
                // Only a reply echoing this request's id counts; anything else
                // is foreign traffic or noise and is skipped, never answered.
                match serde_json::from_str::<RpcResponse>(&line) {
                    Ok(response) if response.id == request.id => {
                        if let Some(error) = response.error {
                            let mut failure = CommandError::new(
                                response.error_code.unwrap_or(ErrorCode::DaemonRejected),
                                format!("daemon rejected {}: {error}", method(&request.command)),
                            );
                            failure.blocking_run_id = response.blocking_run_id;
                            return Err(failure.into());
                        }
                        return Ok(response.result.unwrap_or(Value::Null));
                    }
                    _ => {
                        foreign += 1;
                        if foreign > MAX_FOREIGN_LINES {
                            bail!("daemon sent too many unrelated replies; giving up");
                        }
                    }
                }
            }
            Ok(Ok(None)) => {
                if lines.get_ref().get_ref().limit() == 0 {
                    bail!("daemon reply exceeded the {MAX_REPLY_BYTES}-byte limit");
                }
                bail!("daemon closed the socket without replying");
            }
            Ok(Err(error)) => return Err(error).wrap_err("failed reading daemon reply"),
            Err(_) => bail!("timed out waiting for the daemon's reply"),
        }
    }
}

fn absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

/// Human-readable command name for error messages.
fn method(command: &Command) -> &'static str {
    match command {
        Command::Status => "status",
        Command::Doctor => "doctor",
        Command::TestNotification => "doctor --test-notification",
        Command::CleanupList => "cleanup list",
        Command::CleanupInspect { .. } => "cleanup inspect",
        Command::CleanupRetry { .. } => "cleanup retry",
        Command::Check { .. } => "task check",
        Command::Run { .. }
        | Command::RunIfCurrent { .. }
        | Command::RunWithSettings { .. }
        | Command::RunOnce { .. }
        | Command::RunLoop { .. }
        | Command::RunOn { .. } => "run",
        Command::WorkerSync(_) => "worker sync",
        Command::InstallWorkerSessions { .. } => "worker sessions",
        Command::RunPreview { .. } | Command::RunLoopPreview { .. } => "run --dry-run",
        Command::RunState { .. } => "wait",
        Command::Resume { .. } | Command::ResumeWithMessage { .. } => "resume",
        Command::Interrupt { .. } => "interrupt",
        Command::Clear { .. } => "clear",
        Command::ConfirmStopped { .. } => "clear --confirm-stopped",
        Command::History { .. } | Command::HistoryPage(_) => "history",
        Command::ShowPage(_) => "show",
        Command::Reload => "reload",
        Command::Stop => "stop",
        Command::ResumeDispatch | Command::ResumeScope { .. } => "daemon resume",
        Command::LockAcquire { .. } => "lock acquire",
        Command::LockRelease { .. } => "lock release",
        Command::LockList => "lock list",
        Command::ClaimAcquire { .. } => "claim acquire",
        Command::ClaimRelease { .. } => "claim release",
        Command::ClaimList => "claim list",
        Command::ClearMemory { .. } => "task memory clear",
        Command::CancelFollowUp { .. } | Command::CancelFollowUpIfCurrent { .. } => {
            "task follow-up cancel"
        }
        Command::PreviewReschedule { .. } => "task reschedule preview",
        Command::Reschedule { .. } | Command::RescheduleIfCurrent { .. } => "task reschedule",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::net::UnixListener;

    fn paths(dir: &Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.to_path_buf(),
            socket: dir.join("daemon.sock"),
            database: dir.join("state.sqlite3"),
            runs_dir: dir.join("runs"),
        }
    }

    /// Run `serve` on a bound socket while `client` performs the call.
    async fn with_server<S, C>(dir: &Path, serve: S, client: C) -> Result<Option<Value>>
    where
        S: AsyncFnOnce(UnixStream),
        C: AsyncFnOnce(Paths) -> Result<Option<Value>>,
    {
        let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            serve(stream).await;
        };
        let ((), result) = tokio::join!(server, client(paths(dir)));
        result
    }

    async fn read_request(stream: &mut UnixStream) -> serde_json::Value {
        let mut line = String::new();
        BufReader::new(&mut *stream)
            .read_line(&mut line)
            .await
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn round_trip_returns_result() {
        let dir = tempfile::tempdir().unwrap();
        let result = with_server(
            dir.path(),
            async |mut stream| {
                let request = read_request(&mut stream).await;
                assert_eq!(request["command"]["method"], "status");
                assert!(request.get("include_freshness_inputs").is_none());
                let reply = format!(
                    r#"{{"id":{},"result":{{"ok":true}},"error":null}}"#,
                    request["id"]
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.write_all(b"\n").await.unwrap();
            },
            async |p| call_opt(&p, Command::Status).await,
        )
        .await
        .unwrap();
        assert_eq!(result, Some(serde_json::json!({"ok": true})));
    }

    #[tokio::test]
    async fn freshness_inputs_request_works_with_an_older_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let result = with_server(
            dir.path(),
            async |mut stream| {
                let frame = read_request(&mut stream).await;
                assert_eq!(frame["include_freshness_inputs"], true);
                assert_eq!(frame["command"], serde_json::json!({"method": "status"}));
                let old: RpcRequest = serde_json::from_value(frame).unwrap();
                assert!(matches!(old.command, Command::Status));
                let reply = serde_json::json!({"id": old.id, "result": {"freshness": {}}});
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            },
            async |p| status_with_freshness_inputs(&p).await,
        )
        .await
        .unwrap();
        assert_eq!(result, Some(serde_json::json!({"freshness": {}})));
    }

    #[tokio::test]
    async fn daemon_error_is_surfaced() {
        let dir = tempfile::tempdir().unwrap();
        let error = with_server(
            dir.path(),
            async |mut stream| {
                let request = read_request(&mut stream).await;
                let reply = format!(
                    r#"{{"id":{},"result":null,"error":"task is blocked"}}"#,
                    request["id"]
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.write_all(b"\n").await.unwrap();
            },
            async |p| {
                call_opt(
                    &p,
                    Command::Resume {
                        run_id: "r".into(),
                        expected: None,
                    },
                )
                .await
            },
        )
        .await;
        let message = format!("{}", error.unwrap_err());
        assert!(message.contains("task is blocked"), "{message}");
    }

    #[tokio::test]
    async fn foreign_reply_is_skipped_until_matching_id() {
        let dir = tempfile::tempdir().unwrap();
        let result = with_server(
            dir.path(),
            async |mut stream| {
                let request = read_request(&mut stream).await;
                stream
                    .write_all(br#"{"id":"someone-else","result":1,"error":null}"#)
                    .await
                    .unwrap();
                stream.write_all(b"\nnot json\n").await.unwrap();
                let reply = format!(r#"{{"id":{},"result":"mine","error":null}}"#, request["id"]);
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.write_all(b"\n").await.unwrap();
            },
            async |p| call_opt(&p, Command::Status).await,
        )
        .await
        .unwrap();
        assert_eq!(result, Some(Value::String("mine".into())));
    }

    #[tokio::test]
    async fn missing_socket_means_daemon_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            call_opt(&paths(dir.path()), Command::Status).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn refused_socket_means_daemon_absent() {
        // A bound-then-dropped listener leaves a socket file nobody serves.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        drop(UnixListener::bind(&socket).unwrap());
        // A process another test is spawning may hold a copy of the listener
        // until it calls exec. Once refused, connections stay refused.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            assert!(std::time::Instant::now() < deadline, "still listening");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            call_opt(&paths(dir.path()), Command::Status).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn silent_daemon_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = with_server(
            dir.path(),
            async |mut stream| {
                let _ = read_request(&mut stream).await;
                drop(stream);
            },
            async |p| call_opt(&p, Command::Status).await,
        )
        .await;
        assert!(format!("{}", error.unwrap_err()).contains("without replying"));
    }

    #[tokio::test]
    async fn call_reports_actionable_error_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let error = call(&paths(dir.path()), Command::Status).await.unwrap_err();
        let message = format!("{error}");
        assert!(message.contains("not running"), "{message}");
        assert!(message.contains("daemon.sock"), "{message}");
    }
}
