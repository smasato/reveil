//! `reveil worker`: the state of delegation, and the commands a worker runs
//! on its origin over ssh.

use super::{emit, print_table, scalar_text, write_stdout};
use crate::ipc;
use crate::model::delegation::{Reply, Request, SharedFile};
use crate::model::{Command, CommandError, ErrorCode};
use crate::paths::{Paths, private_dir};
use eyre::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const MAX_REQUEST_BYTES: u64 = 8 << 20;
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
        outln!("takes runs from: {}", text(origin, "origin"));
        outln!("last contact: {}", text(origin, "last_contact_at"));
        outln!("runs taken: {}", runs(origin));
        if let Some(error) = origin["error"].as_str() {
            outln!("error: {error}");
        }
    }
    let rows: Vec<Vec<String>> = value["workers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|worker| {
            let state = if worker["online"] == true {
                worker["unavailable"].as_str().unwrap_or("available")
            } else {
                "offline"
            };
            vec![
                text(worker, "id"),
                state.to_owned(),
                text(worker, "capacity"),
                load_text(&worker["load"]).unwrap_or_else(|| "-".into()),
                runs(worker),
                text(worker, "last_seen_at"),
            ]
        })
        .collect();
    if !rows.is_empty() {
        print_table(
            &["WORKER", "STATE", "FREE", "CPU / MEM", "RUNS", "LAST SEEN"],
            &rows,
            "",
        );
    } else if !origin.is_object() {
        outln!("no worker has reported, and this machine takes no runs from another");
    }
}
