//! `fleet.json` and one bounded probe per worker.
//!
//! A probe returns the worker's JSON or a fixed label. Nothing a remote host,
//! ssh or the local daemon printed can reach the caller through an error.

use crate::paths::Paths;
use eyre::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{io::Read, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

/// The Tern plugin reads the same file with this limit.
const MAX_CONFIG_BYTES: u64 = 65536;
/// Five summary rows leave 27 rows in a Tern widget card.
const MAX_WORKERS: usize = 27;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
// Up to 366 days of hourly forecasts, including both partial boundary hours.
const MAX_RESPONSE_BYTES: usize = 4 << 20;
const MAX_DIAGNOSTIC_BYTES: usize = 8192;

const SSH: &str = "/usr/bin/ssh";
/// No interactive prompts, implicit host trust or forwarding, as in the plugin.
/// A probe also opens its own connection, so these hold for every probe and no
/// multiplexing master outlives it. The log level keeps ssh's own failure
/// reason readable whatever the user's configuration says.
const SSH_OPTIONS: [&str; 10] = [
    "-T",
    "-oBatchMode=yes",
    "-oStrictHostKeyChecking=yes",
    "-oClearAllForwardings=yes",
    "-oForwardAgent=no",
    "-oControlPath=none",
    "-oLogLevel=ERROR",
    "-oConnectTimeout=5",
    "-oServerAliveInterval=5",
    "-oServerAliveCountMax=2",
];
/// Expanded by the remote shell.
const DEFAULT_BINARY: &str = r#""$HOME/.local/bin/reveil""#;

// Labels starting with "SSH" mean ssh itself failed; the remote CLI never ran.
const SSH_CLIENT_UNAVAILABLE: &str = "SSH client unavailable";
const SSH_HOST_KEY: &str = "SSH host key not verified";
const SSH_AUTHENTICATION: &str = "SSH authentication failed";
const SSH_CONNECTION: &str = "SSH connection failed";
const SSH_CLIENT_FAILED: &str = "SSH client failed";
const REMOTE_CLI_MISSING: &str = "Remote CLI missing";
const REMOTE_CLI_OUTDATED: &str = "Remote CLI outdated";
const REMOTE_CLI_FAILED: &str = "Remote CLI failed";
const INVALID_RESPONSE: &str = "Invalid response";
const RESPONSE_TOO_LARGE: &str = "Response too large";
const TIMED_OUT: &str = "Timed out";
const LOCAL_UNAVAILABLE: &str = "Local status unavailable";
const INVALID_REQUEST: &str = "Invalid request";

#[derive(Clone, Debug)]
pub(super) struct Worker {
    pub(super) id: String,
    /// `None` reads this host without SSH.
    pub(super) ssh: Option<String>,
    /// Absolute path of the remote reveil, when it is not in `~/.local/bin`.
    pub(super) binary: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    #[serde(default)]
    local: bool,
    ssh: Option<String>,
    binary: Option<String>,
}

/// Read the workers listed in `fleet.json` beside the configuration file.
pub(super) fn load(paths: &Paths) -> Result<Vec<Worker>> {
    let path = paths.config.with_file_name("fleet.json");
    let mut text = String::new();
    std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text))
        .wrap_err_with(|| format!("read {}", path.display()))?;
    ensure!(
        text.len() as u64 <= MAX_CONFIG_BYTES,
        "{} exceeds {MAX_CONFIG_BYTES} bytes",
        path.display()
    );
    parse(&text).wrap_err_with(|| format!("invalid {}", path.display()))
}

fn parse(text: &str) -> Result<Vec<Worker>> {
    let entries: Vec<Entry> = serde_json::from_str(text)?;
    ensure!(
        (1..=MAX_WORKERS).contains(&entries.len()),
        "expected 1–{MAX_WORKERS} workers, found {}",
        entries.len()
    );
    let mut workers: Vec<Worker> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let Entry {
            id,
            local,
            ssh,
            binary,
        } = entry;
        ensure!(
            valid_id(&id),
            "worker {}: id must match [a-z][a-z0-9-]{{0,31}} and cannot be status or fleet",
            index + 1
        );
        ensure!(
            workers.iter().all(|worker| worker.id != id),
            "worker {id}: duplicate id"
        );
        ensure!(
            local != ssh.is_some(),
            "worker {id}: specify either \"local\": true or \"ssh\""
        );
        match &ssh {
            Some(destination) => {
                // The destination and path become ssh and remote shell words.
                ensure!(
                    valid_destination(destination),
                    "worker {id}: ssh must be a host alias or user@host without spaces or options"
                );
                ensure!(
                    binary.as_deref().is_none_or(valid_binary),
                    "worker {id}: binary must be an absolute path of letters, digits and _ . / -"
                );
            }
            None => ensure!(
                binary.is_none(),
                "worker {id}: binary applies only to ssh workers"
            ),
        }
        ensure!(
            workers.iter().all(|worker| worker.ssh != ssh),
            "worker {id}: duplicate destination"
        );
        workers.push(Worker { id, ssh, binary });
    }
    Ok(workers)
}

/// Same rule as `settings.worker_id`.
fn valid_id(id: &str) -> bool {
    id.len() <= 32
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !matches!(id, "status" | "fleet")
}

fn valid_destination(destination: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    destination.bytes().next().is_some_and(word)
        && destination.bytes().all(|b| word(b) || b".@-".contains(&b))
}

fn valid_binary(binary: &str) -> bool {
    binary.len() > 1
        && binary.starts_with('/')
        && binary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
}

/// Whole seconds, such as `86400s`.
fn valid_window(next: &str) -> bool {
    next.strip_suffix('s').is_some_and(|seconds| {
        (1..=12).contains(&seconds.len()) && seconds.bytes().all(|b| b.is_ascii_digit())
    })
}

/// ssh joins the words after the destination into one remote shell command, so
/// every one of them is fixed or checked here.
fn ssh_args<'a>(worker: &'a Worker, next: Option<&'a str>) -> Option<Vec<&'a str>> {
    let destination = worker.ssh.as_deref().filter(|d| valid_destination(d))?;
    let binary = match worker.binary.as_deref() {
        Some(binary) if valid_binary(binary) => binary,
        Some(_) => return None,
        None => DEFAULT_BINARY,
    };
    if next.is_some_and(|next| !valid_window(next)) {
        return None;
    }
    let mut args = SSH_OPTIONS.to_vec();
    args.extend(["--", destination, "exec", binary, "--json"]);
    match next {
        None => args.extend(["status", "--worker"]),
        Some(next) => args.extend(["schedule", "--worker", "--next", next]),
    }
    Some(args)
}

/// Ask one worker for its status, or for its forecast over `next`.
pub(super) async fn probe(
    worker: &Worker,
    paths: &Paths,
    next: Option<&str>,
) -> Result<Value, &'static str> {
    if next.is_some_and(|next| !valid_window(next)) {
        return Err(INVALID_REQUEST);
    }
    if worker.ssh.is_none() {
        return match tokio::time::timeout(PROBE_TIMEOUT, super::local_snapshot(paths, next)).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(LOCAL_UNAVAILABLE),
            Err(_) => Err(TIMED_OUT),
        };
    }
    let args = ssh_args(worker, next).ok_or(INVALID_REQUEST)?;
    run(SSH, &args, PROBE_TIMEOUT).await
}

/// Run one command to completion within `limit`, keeping at most
/// `MAX_RESPONSE_BYTES` of output. The child is killed when this returns early.
async fn run(program: &str, args: &[&str], limit: Duration) -> Result<Value, &'static str> {
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| SSH_CLIENT_UNAVAILABLE)?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(SSH_CLIENT_FAILED);
    };
    let exchange = async {
        let finished = async {
            let mut response = Vec::new();
            stdout
                .take(MAX_RESPONSE_BYTES as u64 + 1)
                .read_to_end(&mut response)
                .await
                .map_err(|_| SSH_CLIENT_FAILED)?;
            if response.len() > MAX_RESPONSE_BYTES {
                return Err(RESPONSE_TOO_LARGE);
            }
            let status = child.wait().await.map_err(|_| SSH_CLIENT_FAILED)?;
            Ok::<_, &'static str>((status, response))
        };
        tokio::pin!(finished);
        // stderr only explains a failure. Keep draining it so the child never
        // blocks on a full pipe, but do not wait for it to close: a process the
        // child left behind may hold it open. Reading it first means everything
        // the child wrote before exiting has been seen once `finished` wins.
        let mut diagnostics = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut open = true;
        let (status, response) = loop {
            tokio::select! {
                biased;
                read = stderr.read(&mut chunk), if open => match read {
                    Ok(count) if count > 0 => {
                        let kept = count.min(MAX_DIAGNOSTIC_BYTES - diagnostics.len());
                        diagnostics.extend_from_slice(&chunk[..kept]);
                    }
                    _ => open = false,
                },
                result = &mut finished => break result?,
            }
        };
        classify(status.code(), &response, &diagnostics)
    };
    tokio::time::timeout(limit, exchange)
        .await
        .unwrap_or(Err(TIMED_OUT))
}

/// Map an exit to the worker's JSON or a fixed label. `stderr` only selects
/// the label.
fn classify(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Result<Value, &'static str> {
    let said = |needle: &[u8]| stderr.windows(needle.len()).any(|window| window == needle);
    Err(match code {
        Some(0) => return serde_json::from_slice(stdout).map_err(|_| INVALID_RESPONSE),
        // ssh reserves 255 for its own failures.
        Some(255) if said(b"Host key verification failed") => SSH_HOST_KEY,
        Some(255) if said(b"Permission denied") || said(b"Too many authentication failures") => {
            SSH_AUTHENTICATION
        }
        Some(255) => SSH_CONNECTION,
        // The remote shell could not execute the binary.
        Some(126 | 127) => REMOTE_CLI_MISSING,
        // A CLI that does not know the requested flags rejects them itself.
        Some(_)
            if serde_json::from_slice::<Value>(stdout)
                .is_ok_and(|value| value["error"]["code"] == "invalid_arguments") =>
        {
            REMOTE_CLI_OUTDATED
        }
        Some(_) => REMOTE_CLI_FAILED,
        // Killed by a signal.
        None => SSH_CLIENT_FAILED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rejected(text: &str) -> String {
        format!("{:#}", parse(text).unwrap_err())
    }

    fn paths(dir: &std::path::Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.join("state"),
            socket: dir.join("state/daemon.sock"),
            database: dir.join("state/state.sqlite3"),
            runs_dir: dir.join("state/runs"),
        }
    }

    fn remote(ssh: &str, binary: Option<&str>) -> Worker {
        Worker {
            id: "studio".into(),
            ssh: Some(ssh.into()),
            binary: binary.map(Into::into),
        }
    }

    async fn sh(script: &str) -> Result<Value, &'static str> {
        run("/bin/sh", &["-c", script], Duration::from_secs(10)).await
    }

    #[test]
    fn documented_example_loads_in_order() {
        let workers = parse(
            r#"[
                { "id": "mini", "local": true },
                { "id": "studio", "ssh": "studio.example" },
                { "id": "lab", "local": false, "ssh": "me@lab.example", "binary": "/opt/homebrew/bin/reveil" }
            ]"#,
        )
        .unwrap();
        let seen: Vec<_> = workers
            .iter()
            .map(|w| (w.id.as_str(), w.ssh.as_deref(), w.binary.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                ("mini", None, None),
                ("studio", Some("studio.example"), None),
                (
                    "lab",
                    Some("me@lab.example"),
                    Some("/opt/homebrew/bin/reveil")
                ),
            ]
        );
    }

    #[test]
    fn worker_count_is_bounded() {
        assert!(rejected("[]").contains("expected 1–27 workers, found 0"));
        let fleet = |count: usize| {
            let entries: Vec<_> = (0..count)
                .map(|n| json!({"id": format!("w{n}"), "ssh": format!("host{n}")}))
                .collect();
            serde_json::to_string(&entries).unwrap()
        };
        assert_eq!(parse(&fleet(27)).unwrap().len(), 27);
        assert!(rejected(&fleet(28)).contains("found 28"));
    }

    #[test]
    fn ids_follow_the_worker_id_rule() {
        let longest = "a".repeat(32);
        assert!(parse(&format!(r#"[{{"id":"{longest}","local":true}}]"#)).is_ok());
        let too_long = "a".repeat(33);
        for id in [
            "",
            "Studio",
            "1st",
            "-a",
            "a_b",
            "a b",
            "status",
            "fleet",
            "é",
            too_long.as_str(),
        ] {
            let text = serde_json::to_string(&json!([{"id": id, "local": true}])).unwrap();
            assert!(rejected(&text).contains("worker 1: id must match"), "{id}");
        }
    }

    #[test]
    fn each_worker_has_exactly_one_distinct_destination() {
        for (text, reason) in [
            (
                r#"[{"id":"a","local":true},{"id":"a","ssh":"h"}]"#,
                "worker a: duplicate id",
            ),
            (
                r#"[{"id":"a","ssh":"h"},{"id":"b","ssh":"h"}]"#,
                "worker b: duplicate destination",
            ),
            (
                r#"[{"id":"a","local":true},{"id":"b","local":true}]"#,
                "worker b: duplicate destination",
            ),
            (r#"[{"id":"a"}]"#, "worker a: specify either"),
            (r#"[{"id":"a","local":false}]"#, "worker a: specify either"),
            (
                r#"[{"id":"a","local":true,"ssh":"h"}]"#,
                "worker a: specify either",
            ),
            (
                r#"[{"id":"a","local":true,"binary":"/bin/reveil"}]"#,
                "binary applies only to ssh workers",
            ),
        ] {
            assert!(rejected(text).contains(reason), "{text}");
        }
        // An explicit null is the same as leaving the key out.
        assert!(parse(r#"[{"id":"a","local":true,"ssh":null,"binary":null}]"#).is_ok());
    }

    #[test]
    fn destinations_and_binaries_cannot_carry_options_or_shell_syntax() {
        for ssh in [
            "",
            "-oProxyCommand=id",
            "host name",
            "host;id",
            "host$(id)",
            "host`id`",
            "ssh://host",
            "host:22",
            "h\nost",
            ".host",
            "ホスト",
        ] {
            let text = serde_json::to_string(&json!([{"id": "a", "ssh": ssh}])).unwrap();
            assert!(rejected(&text).contains("worker a: ssh must be"), "{ssh}");
        }
        for binary in [
            "",
            "/",
            "reveil",
            "~/bin/reveil",
            "$HOME/bin/reveil",
            "/opt/my tools/reveil",
            "/bin/reveil;id",
            "/bin/reveil --config=/tmp/x",
            "/bin/'reveil'",
        ] {
            let text =
                serde_json::to_string(&json!([{"id": "a", "ssh": "h", "binary": binary}])).unwrap();
            assert!(
                rejected(&text).contains("worker a: binary must be"),
                "{binary}"
            );
        }
        for ssh in ["h", "_gw", "10.0.0.2", "me@studio.local", "a-b_c.d"] {
            let text = serde_json::to_string(&json!([{"id": "a", "ssh": ssh}])).unwrap();
            assert!(parse(&text).is_ok(), "{ssh}");
        }
    }

    #[test]
    fn malformed_documents_are_rejected() {
        for text in [
            "",
            "{}",
            r#"{"id":"a","local":true}"#,
            r#"["a"]"#,
            r#"[{"local":true}]"#,
            r#"[{"id":7,"local":true}]"#,
            r#"[{"id":"a","local":"yes","ssh":"h"}]"#,
            r#"[{"id":"a","ssh":["h"]}]"#,
            // A misspelled key must not silently fall back to the default path.
            r#"[{"id":"a","ssh":"h","binay":"/bin/reveil"}]"#,
            r#"[{"id":"a","local":true}] trailing"#,
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn load_reads_fleet_json_beside_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let file = dir.path().join("fleet.json");

        let missing = load(&paths).unwrap_err();
        assert_eq!(
            missing.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::NotFound)
        );

        std::fs::write(&file, r#"[{"id":"mini","local":true}]"#).unwrap();
        assert_eq!(load(&paths).unwrap()[0].id, "mini");

        std::fs::write(&file, "[]").unwrap();
        let invalid = format!("{:#}", load(&paths).unwrap_err());
        assert!(invalid.contains("fleet.json") && invalid.contains("found 0"));

        // Valid JSON padded past the limit the plugin reads.
        let padded = format!(
            r#"[{{"id":"mini","local":true}}]{}"#,
            " ".repeat(MAX_CONFIG_BYTES as usize)
        );
        std::fs::write(&file, padded).unwrap();
        assert!(format!("{:#}", load(&paths).unwrap_err()).contains("exceeds 65536 bytes"));

        std::fs::write(&file, b"\xff\xfe").unwrap();
        assert!(load(&paths).is_err());
    }

    #[test]
    fn remote_command_is_fixed_except_for_checked_words() {
        let studio = remote("studio.example", None);
        let status = ssh_args(&studio, None).unwrap();
        assert_eq!(
            status[SSH_OPTIONS.len()..],
            [
                "--",
                "studio.example",
                "exec",
                r#""$HOME/.local/bin/reveil""#,
                "--json",
                "status",
                "--worker",
            ]
        );
        for option in [
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
        ] {
            assert!(status.contains(&option), "{option}");
        }

        let worker = remote("me@lab", Some("/opt/homebrew/bin/reveil"));
        let forecast = ssh_args(&worker, Some("86400s")).unwrap();
        assert_eq!(
            forecast[SSH_OPTIONS.len()..],
            [
                "--",
                "me@lab",
                "exec",
                "/opt/homebrew/bin/reveil",
                "--json",
                "schedule",
                "--worker",
                "--next",
                "86400s",
            ]
        );
    }

    #[test]
    fn unchecked_words_never_reach_ssh() {
        let worker = remote("studio", None);
        for next in [
            "",
            "s",
            "24h",
            "1d",
            "60",
            "60 s",
            "-1s",
            "1.5s",
            "60s;id",
            "$(id)s",
            "６０s",
            "1234567890123s",
        ] {
            assert!(ssh_args(&worker, Some(next)).is_none(), "{next}");
        }
        assert!(ssh_args(&worker, Some("0s")).is_some());
        assert!(ssh_args(&worker, Some("123456789012s")).is_some());
        // Workers built without `load` get the same checks.
        assert!(ssh_args(&remote("-oProxyCommand=id", None), None).is_none());
        assert!(ssh_args(&remote("studio", Some("reveil; id")), None).is_none());
    }

    #[tokio::test]
    async fn probe_rejects_an_unsafe_request_before_running_anything() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let local = Worker {
            id: "mini".into(),
            ssh: None,
            binary: None,
        };
        assert_eq!(
            probe(&local, &paths, Some("1d")).await,
            Err(INVALID_REQUEST)
        );
        assert_eq!(
            probe(&remote("studio", None), &paths, Some("60s;id")).await,
            Err(INVALID_REQUEST)
        );
        assert_eq!(
            probe(&remote("-oProxyCommand=id", None), &paths, None).await,
            Err(INVALID_REQUEST)
        );
    }

    #[test]
    fn exits_map_to_fixed_labels() {
        let ok = br#"{"online":true}"#;
        assert_eq!(classify(Some(0), ok, b""), Ok(json!({"online": true})));
        // Warnings on stderr do not spoil a good answer.
        assert_eq!(
            classify(Some(0), ok, b"Permission denied"),
            Ok(json!({"online": true}))
        );
        let garbage: [&[u8]; 5] = [
            b"",
            b"reveil 0.1.0",
            b"{} {}",
            b"{\"a\":1}\n{\"a\":2}\n",
            b"\xff",
        ];
        for stdout in garbage {
            assert_eq!(classify(Some(0), stdout, b""), Err(INVALID_RESPONSE));
        }

        let usage = br#"{"error":{"code":"invalid_arguments","message":"unexpected --worker","retryable":false}}"#;
        let failed = br#"{"error":{"code":"command_failed","message":"worker_status_unavailable","retryable":false}}"#;
        /// Exit code, stdout, stderr and the label they map to.
        type Case<'a> = (Option<i32>, &'a [u8], &'a [u8], &'a str);
        let cases: &[Case] = &[
            (
                Some(255),
                b"",
                b"No ED25519 host key is known for studio and you have requested strict checking.\r\nHost key verification failed.\r\n",
                SSH_HOST_KEY,
            ),
            (
                Some(255),
                b"",
                b"me@studio: Permission denied (publickey).\r\n",
                SSH_AUTHENTICATION,
            ),
            (
                Some(255),
                b"",
                b"Received disconnect from 10.0.0.2 port 22:2: Too many authentication failures\r\n",
                SSH_AUTHENTICATION,
            ),
            (
                Some(255),
                b"",
                b"ssh: connect to host studio port 22: Connection refused\r\n",
                SSH_CONNECTION,
            ),
            (Some(255), b"", b"", SSH_CONNECTION),
            // Output never turns an ssh failure into an answer.
            (Some(255), ok, b"", SSH_CONNECTION),
            (Some(127), b"", b"zsh:1: no such file or directory", REMOTE_CLI_MISSING),
            (Some(126), b"", b"", REMOTE_CLI_MISSING),
            (Some(2), usage, b"", REMOTE_CLI_OUTDATED),
            (Some(1), failed, b"", REMOTE_CLI_FAILED),
            (Some(1), b"", b"Permission denied", REMOTE_CLI_FAILED),
            (Some(1), ok, b"", REMOTE_CLI_FAILED),
            (None, ok, b"", SSH_CLIENT_FAILED),
        ];
        for &(code, stdout, stderr, label) in cases {
            assert_eq!(
                classify(code, stdout, stderr),
                Err(label),
                "{code:?} {label}"
            );
        }
    }

    #[tokio::test]
    async fn run_returns_the_answer_or_a_label() {
        assert_eq!(
            sh(r#"printf '{"online":true}\n'"#).await,
            Ok(json!({"online": true}))
        );
        assert_eq!(
            sh("echo 'me@studio: Permission denied (publickey).' >&2; exit 255").await,
            Err(SSH_AUTHENTICATION)
        );
        assert_eq!(
            sh("exec /nonexistent/reveil").await,
            Err(REMOTE_CLI_MISSING)
        );
        assert_eq!(sh("kill -9 $$").await, Err(SSH_CLIENT_FAILED));
        assert_eq!(
            run("/nonexistent/ssh", &[], Duration::from_secs(10)).await,
            Err(SSH_CLIENT_UNAVAILABLE)
        );
    }

    #[tokio::test]
    async fn run_bounds_time_and_output() {
        assert_eq!(
            run(
                "/bin/sh",
                &["-c", "exec sleep 30"],
                Duration::from_millis(50)
            )
            .await,
            Err(TIMED_OUT)
        );
        // An endless answer is cut off instead of being collected.
        assert_eq!(sh("exec cat /dev/zero").await, Err(RESPONSE_TOO_LARGE));
        // More stderr than a pipe holds must not stall the answer.
        assert_eq!(
            sh("head -c 300000 /dev/zero >&2; printf '{}'").await,
            Ok(json!({}))
        );
    }

    #[tokio::test]
    async fn run_does_not_wait_for_a_leftover_process_holding_stderr() {
        let answer = run(
            "/bin/sh",
            &["-c", "sleep 3 >/dev/null & printf '{}'"],
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(answer, Ok(json!({})));
    }
}
