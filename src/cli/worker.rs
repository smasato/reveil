//! `reveil worker`: the state of delegation, and the commands a worker runs
//! on its origin over ssh.

use super::{emit, print_table, scalar_text, write_stdout};
use crate::ipc::{self, MAX_REQUEST_BYTES};
use crate::model::delegation::{Reply, Request, SharedFile};
use crate::model::{Command, CommandError, ErrorCode};
use crate::paths::{Paths, private_dir};
use eyre::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Most of `bin/` that travels with one run.
const MAX_SHARED_BYTES: usize = 8 << 20;

/// Pass one exchange from standard input to the daemon. The files a run
/// needs are added here: they would not fit into one daemon reply.
pub(super) async fn sync(paths: &Paths) -> Result<()> {
    let mut text = String::new();
    std::io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_string(&mut text)
        .wrap_err("read the worker's request")?;
    if text.len() as u64 > MAX_REQUEST_BYTES {
        bail!("the worker's request exceeds {MAX_REQUEST_BYTES} bytes");
    }
    let request: Request = serde_json::from_str(&text).map_err(|error| {
        CommandError::new(
            ErrorCode::InvalidArguments,
            format!("the worker's request is not understood: {error}"),
        )
    })?;
    let value = ipc::call(paths, Command::WorkerSync(Box::new(request))).await?;
    let mut reply: Reply = serde_json::from_value(value).wrap_err("unexpected daemon reply")?;
    if let Some(assignment) = &reply.assignment {
        match shared_files(&paths.config) {
            Ok(files) => reply.files = files,
            Err(error) => {
                // Preserve acknowledgements for other runs. The worker returns
                // this refusal on its next exchange, just as for a failed checkout.
                reply.refusal = Some((
                    assignment.run.id.clone(),
                    format!("cannot send shared files: {error:#}"),
                ));
                reply.assignment = None;
            }
        }
    }
    outln!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

/// The visible files of `bin/` beside the configuration file: scripts that
/// prompts and checks call by their path. Files that are not text stay here.
fn shared_files(config: &Path) -> Result<Vec<SharedFile>> {
    let dir = config.parent().unwrap_or(Path::new(".")).join("bin");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).wrap_err_with(|| format!("read {}", dir.display())),
    };
    let mut files = Vec::new();
    let mut size = 0;
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let metadata = std::fs::metadata(entry.path())
            .wrap_err_with(|| format!("read {}", entry.path().display()))?;
        if name.starts_with('.') || !metadata.is_file() {
            continue;
        }
        let Ok(text) = String::from_utf8(std::fs::read(entry.path())?) else {
            continue;
        };
        size += text.len();
        if size > MAX_SHARED_BYTES {
            bail!("{} exceeds {MAX_SHARED_BYTES} bytes", dir.display());
        }
        files.push(SharedFile {
            path: format!("bin/{name}"),
            executable: metadata.permissions().mode() & 0o100 != 0,
            text,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Unpack a conversation from standard input into the run's directory.
pub(super) async fn sessions(paths: &Paths, run_id: &str, transcript: PathBuf) -> Result<()> {
    if ulid::Ulid::from_string(run_id).is_err() {
        return Err(CommandError::run_not_found(run_id).into());
    }
    // An unknown run must not leave files behind.
    ipc::call(
        paths,
        Command::RunState {
            run_id: run_id.to_owned(),
        },
    )
    .await?;
    let directory = paths.run_dir(run_id);
    private_dir(&directory)?;
    let upload = ulid::Ulid::generate().to_string();
    let incoming = directory.join(format!(".sessions-{upload}"));
    private_dir(&incoming)?;
    let unpacked = async {
        let status = tokio::process::Command::new("/usr/bin/tar")
            .arg("-xzf")
            .arg("-")
            .arg("-C")
            .arg(&incoming)
            .status()
            .await
            .wrap_err("start tar")?;
        if !status.success() {
            bail!("the conversation archive is incomplete");
        }
        ipc::call(
            paths,
            Command::InstallWorkerSessions {
                run_id: run_id.to_owned(),
                upload,
                transcript,
            },
        )
        .await
    }
    .await;
    std::fs::remove_dir_all(&incoming)?;
    outln!("{}", unpacked?);
    Ok(())
}

pub(super) async fn status(paths: &Paths, json: bool) -> Result<()> {
    let status = ipc::call(paths, Command::Status).await?;
    let value = json!({
        "worker_id": status["worker_id"],
        "load": status["load"],
        "workers": status["workers"],
        "origin": status["origin"],
    });
    emit(json, &value, || print_status(&value))
}

/// What the worker can accept from this origin, not its total free slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Availability<'a> {
    NotReported,
    Offline,
    Unavailable(&'a str),
    AtCapacity,
    Available,
}

impl Availability<'_> {
    pub(super) fn online(self) -> bool {
        !matches!(self, Self::NotReported | Self::Offline)
    }
}

pub(super) fn availability(worker: &Value) -> Availability<'_> {
    if worker["reported"] == false {
        Availability::NotReported
    } else if worker["online"] != true {
        Availability::Offline
    } else if let Some(reason) = worker["unavailable"].as_str() {
        Availability::Unavailable(reason)
    } else if worker["capacity"] == 0 {
        Availability::AtCapacity
    } else {
        Availability::Available
    }
}

/// While queued, `worker_id` can be the checker, not an execution assignment.
pub(super) enum RunMachine<'a> {
    Assigned(&'a str),
    Requested(&'a str),
    Checking {
        checker: &'a str,
        requested: &'a str,
    },
}

impl RunMachine<'_> {
    pub(super) fn text(&self) -> String {
        match *self {
            Self::Assigned(id) => id.to_owned(),
            Self::Requested(id) => format!("{id} (requested)"),
            Self::Checking { checker, requested } => {
                format!("{checker} (checks) · {requested} (requested)")
            }
        }
    }
}

pub(super) fn run_machine(run: &Value) -> Option<RunMachine<'_>> {
    let id = |key: &str| run[key].as_str().filter(|id| !id.is_empty());
    match (id("worker_id"), id("requested_worker")) {
        (Some(checker), Some(requested)) if run["status"] == "queued" => {
            Some(if checker == requested {
                RunMachine::Requested(requested)
            } else {
                RunMachine::Checking { checker, requested }
            })
        }
        (Some(machine), _) => Some(RunMachine::Assigned(machine)),
        (None, Some(requested)) => Some(RunMachine::Requested(requested)),
        (None, None) => None,
    }
}

pub(super) fn run_machine_text(run: &Value) -> Option<String> {
    run_machine(run).map(|machine| machine.text())
}

/// `load` of a machine as `CPU / memory`, unless it is unknown.
pub(super) fn load_text(load: &Value) -> Option<String> {
    let (cpu, memory) = (load["cpu"].as_f64()?, load["memory"].as_f64()?);
    Some(format!("{cpu:.0}% / {memory:.0}%"))
}

fn print_status(value: &Value) {
    let text = |row: &Value, key: &str| scalar_text(&row[key]);
    if let Some(load) = load_text(&value["load"]) {
        outln!("CPU / memory of this machine: {load}");
    }
    let runs = |row: &Value| row["runs"].as_array().map_or(0, Vec::len).to_string();
    let origin = &value["origin"];
    if origin.is_object() {
        outln!("origin: {}", text(origin, "origin"));
        outln!("last contact: {}", text(origin, "last_contact_at"));
        outln!("runs from origin: {}", runs(origin));
        if let Some(error) = origin["error"].as_str() {
            outln!("error: {error}");
        }
    }
    let rows: Vec<Vec<String>> = value["workers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|worker| {
            let availability = availability(worker);
            let state = match availability {
                Availability::NotReported => "not reported".to_owned(),
                Availability::Offline => "offline".to_owned(),
                Availability::Unavailable(reason) => format!("unavailable: {reason}"),
                Availability::AtCapacity => "at capacity".to_owned(),
                Availability::Available => "available".to_owned(),
            };
            let capacity = match availability {
                Availability::Available | Availability::AtCapacity => text(worker, "capacity"),
                _ => "-".into(),
            };
            let load = availability
                .online()
                .then(|| load_text(&worker["load"]))
                .flatten();
            let low = worker["low_providers"]
                .as_array()
                .filter(|_| availability.online())
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                text(worker, "id"),
                state,
                capacity,
                load.unwrap_or_else(|| "-".into()),
                runs(worker),
                if low.is_empty() { "-".into() } else { low },
                text(worker, "last_seen_at"),
            ]
        })
        .collect();
    if !rows.is_empty() {
        print_table(
            &[
                "MACHINE",
                "STATUS",
                "CAN ACCEPT",
                "CPU / MEM",
                "RUNS",
                "LOW REMAINING QUOTA",
                "LAST REPORT",
            ],
            &rows,
            "",
        );
    } else if !origin.is_object() {
        outln!("no worker has reported, and this machine has no origin");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_request_stays_visible_until_execution_is_assigned() {
        let mut run = json!({"status": "queued", "requested_worker": "mini"});
        for (checker, expected) in [
            (None, "mini (requested)"),
            (Some("mini"), "mini (requested)"),
            (Some("studio"), "studio (checks) · mini (requested)"),
        ] {
            run["worker_id"] = json!(checker);
            assert_eq!(run_machine_text(&run).as_deref(), Some(expected));
        }
        run["status"] = json!("working");
        run["worker_id"] = json!("mini");
        assert_eq!(run_machine_text(&run).as_deref(), Some("mini"));
    }
}
