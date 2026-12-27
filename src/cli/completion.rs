//! Shell completion reads the config and the store independently, never the daemon.

use super::{Cli, read_task_state};
use crate::config;
use crate::model::{Claim, LockRecord, RunAction, RunGuard, Task};
use crate::paths::Paths;
use crate::store::{RunSelection, Store};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use usage_rs::complete::{self, Candidate, CandidateKind, CompleteCtx, CompletionRequest, Files};
use usage_rs::{Event, Parser};

type Candidates = Vec<Candidate<'static>>;

pub(super) fn answer(argv: &[OsString]) -> Option<String> {
    let request = CompletionRequest::parse(argv)?;
    if request.candidates_for.is_some() {
        return Cli::completion_request(argv);
    }
    let mut answer = complete::complete(Cli::spec(), &request.split);
    if matches!(answer.files, Some(Files::Any | Files::Dirs)) {
        let split = &request.split;
        let input = Input::parse(split.argv());
        let attached = split.prefix.strip_prefix("--repo=");
        let repo = if answer.files == Some(Files::Dirs) {
            input.pending_flag == Some("repo") || attached.is_some()
        } else {
            input.pending_flag.is_none()
                && !split.prefix.starts_with("--config=")
                && input.value_pending
                && input.field == "repo"
                && input.fields().contains(&"repo")
        };
        if repo {
            let prefix = attached.unwrap_or(&split.prefix);
            if prefix.starts_with('/') || prefix == "~" || prefix.starts_with("~/") {
                answer.files = Some(Files::Dirs);
            } else {
                answer.files = None;
                answer.candidates = repo_dirs(prefix, attached.is_some());
            }
        } else if answer.files == Some(Files::Any)
            && !matches!(input.pending_flag, Some("config" | "against"))
            && !split.prefix.starts_with("--config=")
            && !split.prefix.starts_with("--against=")
        {
            // Don't let an empty dynamic result fall back to unrelated files.
            answer.files = None;
        }
    }
    Some(complete::render_request(&answer, &request))
}

// Native directory completion would insert a relative path, which is not a
// valid repo in a config read later from the daemon's working directory.
fn repo_dirs(prefix: &str, attached: bool) -> Candidates {
    let (parent, fragment) = prefix.rsplit_once('/').unwrap_or(("", prefix));
    let Ok(cwd) = std::env::current_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(cwd.join(parent)) else {
        return Vec::new();
    };
    let mut dirs: Candidates = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if !name.starts_with(fragment) || (name.starts_with('.') && !fragment.starts_with('.'))
            {
                return None;
            }
            let path = entry.path();
            let value = path.to_str()?;
            if value.chars().any(char::is_control) || !path.is_dir() {
                return None;
            }
            let flag = if attached { "--repo=" } else { "" };
            Some(Candidate::new(format!("{flag}{value}/")).with_kind(CandidateKind::Directory))
        })
        .collect();
    dirs.sort_unstable_by(|a, b| a.value.cmp(&b.value));
    dirs
}

// The derive's partial is parsed against the leaf alone. An inherited flag
// between positionals stops that parse, so bind the preceding words at the root.
#[derive(Default)]
struct Input<'a> {
    config: Option<&'a str>,
    state_dir: Option<&'a str>,
    pending_flag: Option<&'static str>,
    value_pending: bool,
    scope: &'a str,
    field: &'a str,
    more_value: bool,
    task: &'a str,
    follow_up_key: &'a str,
    lock: &'a str,
    run: Option<&'a str>,
    guard: RunGuard,
    clear: bool,
    confirm_stopped: bool,
}

impl<'a> Input<'a> {
    fn at(ctx: &CompleteCtx<'a>) -> Self {
        Self::parse(ctx.words.get(1..ctx.cword).unwrap_or_default())
    }

    fn parse(words: &'a [String]) -> Self {
        let argv: Vec<_> = words.iter().map(OsStr::new).collect();
        let mut parser = Parser::new(Cli::command(), &argv);
        let mut input = Self::default();
        while let Some(event) = parser.next_event() {
            match event {
                Ok(Event::Flag { flag, value, .. }) => {
                    let value = value.and_then(|v| std::str::from_utf8(v).ok());
                    match flag.longs.first().copied() {
                        Some("config") => input.config = value,
                        Some("state-dir") => input.state_dir = value,
                        Some("run") => input.run = value,
                        Some("if-status") => {
                            input.guard.0 = value.and_then(|s| {
                                serde_json::from_value(serde_json::Value::String(s.into())).ok()
                            })
                        }
                        Some("if-segment") => input.guard.1 = value.and_then(|s| s.parse().ok()),
                        Some("clear") => input.clear = true,
                        Some("confirm-stopped") => input.confirm_stopped = true,
                        _ => {}
                    }
                }
                Ok(Event::Arg { arg, value, .. }) => {
                    let value = std::str::from_utf8(value).expect("completion words are UTF-8");
                    if arg.name.eq_ignore_ascii_case("scope") {
                        input.scope = value;
                    } else if arg.name.eq_ignore_ascii_case("field") {
                        input.field = value;
                    } else if arg.name.eq_ignore_ascii_case("more") {
                        // Further FIELD VALUE pairs of `task set`.
                        input.more_value = !input.more_value;
                        if input.more_value {
                            input.field = value;
                        }
                    } else if arg.name.eq_ignore_ascii_case("task") {
                        input.task = value;
                    } else if arg.name.eq_ignore_ascii_case("key") {
                        input.follow_up_key = value;
                    } else if arg.name.eq_ignore_ascii_case("name") {
                        input.lock = value;
                    }
                }
                Err(usage_rs::Error::MissingFlagValue { flag }) => {
                    input.pending_flag = flag.longs.first().copied();
                    break;
                }
                Err(_) => break,
                _ => {}
            }
        }
        input.value_pending = parser.pending_arg().is_some_and(|a| {
            a.name.eq_ignore_ascii_case("value")
                || (a.name.eq_ignore_ascii_case("more") && input.more_value)
        });
        input
    }

    fn paths(&self) -> Option<Paths> {
        fn path(value: Option<&str>, env: &str) -> Option<PathBuf> {
            value
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os(env)
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                })
        }
        Paths::new(
            path(self.config, "REVEIL_CONFIG"),
            path(self.state_dir, "REVEIL_STATE_DIR"),
        )
        .ok()
    }

    fn fields(&self) -> &'static [&'static str] {
        match self.scope {
            "settings" => config::SETTINGS_FIELDS,
            "defaults" => config::COMMON_FIELDS,
            "" => config::TASK_FIELDS,
            _ => &[],
        }
    }
}

fn command<'a>(ctx: &CompleteCtx<'a>) -> &'a str {
    ctx.command_path.last().map_or("", |(cmd, _)| cmd.name)
}

fn task_candidate(id: String, task: Task) -> Candidate<'static> {
    if task.description.trim().is_empty() {
        Candidate::described(id, if task.enabled { "Enabled" } else { "Disabled" })
    } else {
        Candidate::described(id, task.description)
    }
}

pub(super) fn tasks<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    let Some(paths) = input.paths() else {
        return Vec::new();
    };
    let command = command(ctx);
    let mut tasks = config::load_for_scheduler(&paths.config)
        .ok()
        .filter(|(config, _)| command != "check" || config.settings.max_preflight_concurrent > 0)
        .map(|(config, _)| config.tasks)
        .unwrap_or_default();
    if command == "reschedule" && input.clear {
        let now = chrono::Utc::now();
        return Store::open_readonly(&paths.database)
            .and_then(|store| store.overrides())
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item.task_id.starts_with(ctx.prefix) && item.is_future_at(now))
            .filter_map(|item| {
                let task = tasks.remove(&item.task_id)?;
                if item.invalid_for(Some(&task)).is_some() {
                    return None;
                }
                Some(task_candidate(item.task_id, task))
            })
            .collect();
    }
    let mut choices = Vec::new();
    if command == "history" {
        let ids = Store::open_readonly(&paths.database)
            .and_then(|store| store.history_task_ids(ctx.prefix))
            .unwrap_or_default();
        choices.extend(
            ids.into_iter()
                .filter(|id| !tasks.contains_key(id))
                .map(|id| Candidate::described(id, "History only")),
        );
    }
    choices.extend(
        tasks
            .into_iter()
            .filter(|(id, task)| {
                id.starts_with(ctx.prefix)
                    && match command {
                        "enable" => !task.enabled,
                        "disable" => task.enabled,
                        "reschedule" => task.enabled && task.has_schedule(),
                        "check" => task.has_detector(),
                        _ => true,
                    }
            })
            .map(|(id, task)| task_candidate(id, task)),
    );
    choices
}

pub(super) fn follow_up_keys<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    let Some(paths) = input.paths() else {
        return Vec::new();
    };
    read_task_state(&paths, input.task, Store::follow_ups)
        .unwrap_or_default()
        .into_iter()
        .filter(|pending| pending.key.starts_with(ctx.prefix))
        .map(|pending| Candidate::described(pending.key, pending.reason))
        .collect()
}

pub(super) fn follow_up_reservations<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    if input.follow_up_key.is_empty() {
        return Vec::new();
    }
    let Some(paths) = input.paths() else {
        return Vec::new();
    };
    read_task_state(&paths, input.task, Store::follow_up_reservations)
        .unwrap_or_default()
        .into_iter()
        .find(|saved| saved.check.key == input.follow_up_key)
        .and_then(|saved| saved.reservation)
        .filter(|id| id.starts_with(ctx.prefix))
        .map(Candidate::new)
        .into_iter()
        .collect()
}

pub(super) fn runs<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    let Some(paths) = input.paths() else {
        return Vec::new();
    };
    let selection = match command(ctx) {
        "inspect" | "retry" => {
            let Ok(serde_json::Value::Array(items)) =
                Store::open_readonly(&paths.database).and_then(|store| store.cleanup_list())
            else {
                return Vec::new();
            };
            return items
                .into_iter()
                .filter_map(|row| {
                    let id = row["id"].as_str()?.to_owned();
                    id.starts_with(ctx.prefix)
                        .then(|| Candidate::described(id, super::field(&row, "task_id")))
                })
                .collect();
        }
        "show" | "wait" => RunSelection::History,
        "resume" => RunSelection::Action(RunAction::Resume, input.guard),
        "interrupt" => RunSelection::Action(RunAction::Interrupt, input.guard),
        "clear" => RunSelection::Action(RunAction::Clear, input.guard),
        "acquire" => RunSelection::Running,
        _ => return Vec::new(),
    };
    Store::open_readonly(&paths.database)
        .and_then(|store| {
            let here = std::cell::LazyCell::new(|| {
                config::load_for_scheduler(&paths.config)
                    .ok()
                    .and_then(|(config, _)| config.settings.worker_id)
            });
            if input.confirm_stopped {
                let mut choices = Vec::new();
                for run in store.tracked()? {
                    if run.id.starts_with(ctx.prefix)
                        && input.guard.matches(run.status, run.segment)
                        && store.lost_stop(&run, here.as_deref())?
                    {
                        choices.push((run.id, run.task_id, run.status));
                    }
                }
                return Ok(choices);
            }
            store.run_choices(selection, ctx.prefix, |id, worker| {
                if worker.is_some() && worker != here.as_deref() {
                    return Ok(false);
                }
                Ok(!crate::ssh::Origin::recorded(&paths.run_dir(id))
                    || store.lease_confirmed(id)?)
            })
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(id, task, status)| Candidate::described(id, format!("{task} ({status:?})")))
        .collect()
}

fn locks(input: &Input<'_>) -> Vec<LockRecord> {
    let Some(paths) = input.paths() else {
        return Vec::new();
    };
    Store::open_readonly(&paths.database)
        .and_then(|store| store.locks())
        .unwrap_or_default()
}

pub(super) fn lock_names<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    let release = command(ctx) == "release";
    locks(&input)
        .into_iter()
        .filter(|lock| !release || input.run.is_none_or(|run| lock.run_id == run))
        .map(|lock| Candidate::described(lock.name, lock.run_id))
        .collect()
}

pub(super) fn lock_holders<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    locks(&input)
        .into_iter()
        .filter(|lock| input.lock.is_empty() || lock.name == input.lock)
        .map(|lock| Candidate::described(lock.run_id, lock.name))
        .collect()
}

fn claims(input: &Input<'_>) -> Vec<Claim> {
    let Some(paths) = input.paths() else {
        return Vec::new();
    };
    Store::open_readonly(&paths.database)
        .and_then(|store| store.claims())
        .unwrap_or_default()
}

pub(super) fn claim_keys<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    claims(&Input::at(ctx))
        .into_iter()
        .map(|claim| Candidate::described(claim.key, claim.run_id))
        .collect()
}

pub(super) fn claim_holders<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    claims(&Input::at(ctx))
        .into_iter()
        .map(|claim| Candidate::described(claim.run_id, claim.key))
        .collect()
}

pub(super) fn task_files<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let Some(paths) = Input::at(ctx).paths() else {
        return Vec::new();
    };
    config::task_files(&paths.config)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|file| {
            let stem = file.file_stem()?.to_str()?;
            if !config::valid_task_file_stem(stem) || stem.ends_with(".toml") {
                return None;
            }
            Some(Candidate::described(stem, format!("tasks/{stem}.toml")))
        })
        .collect()
}

pub(super) fn fields<P>(_: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    Input::at(ctx)
        .fields()
        .iter()
        .map(|&field| {
            let help = match field {
                "max_concurrent" => "Maximum concurrent runs",
                "max_preflight_concurrent" => "Maximum concurrent preflight screening checks",
                "tern_session" => "Tern session for run tabs",
                "worker_id" => "Unique machine ID for Fleet and delegation",
                "worker_name" => "Machine display name",
                "description" => "Task description",
                "prompt" => "Instructions for the agent",
                "enabled" => "Enable scheduled runs and polling",
                "repo" => "Repository directory",
                "base_remote" => "Remote to fetch",
                "base_branch" => "Starting branch",
                "timezone" => "IANA time zone",
                "timeout" => "Per-run time budget",
                "max_start_delay" => "Maximum wait before a scheduled run starts",
                "max_unchecked" => "Maximum time without a completed check",
                "model" => "omp model",
                "thinking" => "omp thinking level",
                "advisor_enabled" => "Enable omp advisor reviews",
                "advisor_review_mode" => "When the advisor reviews the main agent",
                "advisor_review_interval" => "Review every Nth eligible update",
                "advisor_sync_backlog" => "When to wait for pending advisor reviews",
                "reschedule" => "Allow agent rescheduling",
                "reschedule_min" => "Minimum reschedule delay",
                "reschedule_max" => "Maximum reschedule delay",
                "follow_up" => "Allow agent follow-up checks",
                "loop_limit" => "Total runs per loop, including the first, or unlimited",
                "rrule" => "Recurrence rule",
                "dtstart" => "First occurrence in local time",
                "poll_interval" => "Check for work every duration (at least 60s)",
                "max_poll_failures" => "Alert after consecutive failed or inconclusive checks",
                "max_poll_unchecked" => {
                    "Alert after this much eligible time without a conclusive check"
                }
                "loop_interval" => "Minimum delay from success to the next iteration",
                _ => return Candidate::new(field),
            };
            Candidate::described(field, help)
        })
        .collect()
}

pub(super) fn thinking<P>(_: &P, _: &CompleteCtx<'_>) -> Candidates {
    config::THINKING_VALUES
        .iter()
        .map(|&v| Candidate::described(v, "omp thinking level"))
        .collect()
}

pub(super) fn more<P>(partial: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    if Input::at(ctx).more_value {
        values(partial, ctx)
    } else {
        fields(partial, ctx)
    }
}

pub(super) fn values<P>(partial: &P, ctx: &CompleteCtx<'_>) -> Candidates {
    let input = Input::at(ctx);
    if !input.fields().contains(&input.field) {
        return Vec::new();
    }
    match input.field {
        "thinking" => thinking(partial, ctx),
        "advisor_review_mode" => vec![
            Candidate::described("turn", "Count every turn, including tool calls"),
            Candidate::described("agent-end", "Count only final yields"),
        ],
        "advisor_sync_backlog" => vec![
            Candidate::described("off", "Never wait for reviews"),
            Candidate::described("1", "Wait up to 30s at 1 pending review"),
            Candidate::described("3", "Wait up to 30s at 3 pending reviews"),
            Candidate::described("5", "Wait up to 30s at 5 pending reviews"),
            Candidate::described("strict", "Wait for scheduled reviews without a time limit"),
        ],
        "loop_limit" => vec![
            Candidate::described("1", "Run once"),
            Candidate::described("unlimited", "Repeat until a result other than success"),
        ],
        "enabled" | "reschedule" | "follow_up" | "advisor_enabled" => vec![
            Candidate::described("true", "Enable"),
            Candidate::described("false", "Disable"),
        ],
        _ => Vec::new(),
    }
}
