//! Read-only previews of configuration changes: what a `task set` or another
//! config file would change, and which tasks a snippet reaches. Nothing here
//! locks or writes a file.

use std::cell::LazyCell;
use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::config::{self, Config};
use crate::model::{CommandError, ErrorCode, Override, Task};
use crate::paths::Paths;

use super::{saved_overrides, source_label, task_next, task_store};

/// `task set TASK FIELD VALUE --dry-run`: the checks and the edit of the real
/// command, applied in memory and compared with the current config. Fails
/// whenever the real command would refuse the change.
///
/// `file` is the file the command would rewrite and `file_changed` whether
/// its text would differ, which can be true without an effective change. The
/// other keys are those of [`compare`].
pub(super) fn set(paths: &Paths, task: &str, field: &str, value: &str) -> Result<Value> {
    let preview = config::preview_set_value(&paths.config, "task", Some(task), field, value)
        .wrap_err_with(|| format!("cannot set {field} on task {task}"))?;
    let current = config::load(&paths.config).wrap_err_with(|| {
        format!(
            "setting {field} on task {task} would be accepted, but the current config is \
             invalid, so there is nothing to compare the result with"
        )
    })?;
    compare(
        paths,
        &current,
        &preview.config,
        json!({
            "dry_run": true,
            "task": task,
            "field": field,
            "value": value,
            "file": source_label(paths, &preview.file),
            "file_changed": preview.file_changed,
        }),
    )
}

/// `config diff --against PATH`: what replacing the current config with the
/// one at `against` would change. `against` is a main config file, loaded
/// like `--config` with the task files and snippets beside it.
///
/// `before` and `after` name the two files; the other keys are those of
/// [`compare`].
pub(super) fn diff(paths: &Paths, against: &Path) -> Result<Value> {
    let against = crate::paths::absolute(against)?;
    if !against.is_file() {
        let message = format!("--against {} is not a config file", against.display());
        return Err(CommandError::new(ErrorCode::InvalidArguments, message).into());
    }
    let load = |path: &Path| {
        config::load(path).wrap_err_with(|| format!("invalid config {}", path.display()))
    };
    compare(
        paths,
        &load(&paths.config)?,
        &load(&against)?,
        json!({
            "before": paths.config.display().to_string(),
            "after": against.display().to_string(),
        }),
    )
}

/// `config affected --snippet NAME`: the tasks whose prompt includes the
/// snippet, each with the file that defines it, the prompt `parts` that
/// include the snippet (`header`, `body`, `footer`) and its next run.
pub(super) fn affected(paths: &Paths, snippet: &str) -> Result<Value> {
    let found = config::snippet_use(&paths.config, snippet)
        .wrap_err_with(|| format!("cannot find the tasks that use snippet {snippet}"))?;
    let overrides = LazyCell::new(|| saved_overrides(&task_store(paths)));
    let now = Utc::now();
    let tasks = found
        .tasks
        .iter()
        .map(|(id, parts)| {
            let task = &found.config.tasks[id];
            let parts: Vec<_> = parts.iter().map(|part| part.label()).collect();
            json!({
                "task": id,
                "source": source_label(paths, &found.config.sources[id]),
                "parts": parts,
                "enabled": task.enabled,
                "next_run": next_run(Some(task), override_of(&overrides, id), now),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "snippet": snippet,
        "file": source_label(paths, &found.file),
        "tasks": tasks,
    }))
}

/// Add to `report` what replacing `before` with `after` changes:
///
/// - `changed`: whether any effective setting or task differs;
/// - `settings`: `{field, before, after}` for each effective setting that
///   differs;
/// - `tasks`: `{task, change}` for each task that is `added`, `removed` or
///   `changed`, with its effective `definition` or, for a changed task, the
///   `fields` that differ as `{field, before, after}`;
/// - `next_runs`: `{task, before, after}` for each of those tasks whose next
///   run differs, `null` on the side without the task;
/// - `lost_overrides`: `{task, due_at, reason, because}` for each saved
///   next-run override that applies now and that the daemon would discard.
///
/// Fields carry the names and values of the effective JSON, as in
/// `config show --json`. A task that is the same on both sides can lose
/// neither its next run nor its override, so only the listed tasks are
/// examined.
fn compare(paths: &Paths, before: &Config, after: &Config, mut report: Value) -> Result<Value> {
    let settings = changed_fields(&before.settings, &after.settings)?;
    let overrides = LazyCell::new(|| saved_overrides(&task_store(paths)));
    let now = Utc::now();
    let (mut tasks, mut next_runs, mut lost_overrides) = (Vec::new(), Vec::new(), Vec::new());
    let ids: BTreeSet<&String> = before.tasks.keys().chain(after.tasks.keys()).collect();
    for id in ids {
        let (old, new) = (before.tasks.get(id), after.tasks.get(id));
        let (change, key, detail) = match (old, new) {
            (Some(old), Some(new)) => {
                let fields = changed_fields(old, new)?;
                if fields.is_empty() {
                    continue;
                }
                ("changed", "fields", Value::Array(fields))
            }
            (None, _) => ("added", "definition", serde_json::to_value(new)?),
            (_, None) => ("removed", "definition", serde_json::to_value(old)?),
        };
        let mut entry = json!({"task": id, "change": change});
        entry[key] = detail;
        tasks.push(entry);
        let saved = override_of(&overrides, id);
        let (was, will) = (next_run(old, saved, now), next_run(new, saved, now));
        if was != will {
            next_runs.push(json!({"task": id, "before": was, "after": will}));
        }
        if let Some(saved) = saved
            && saved.invalid_for(old).is_none()
            && let Some(because) = saved.invalid_for(new)
        {
            lost_overrides.push(json!({
                "task": id,
                "due_at": saved.due_at,
                "reason": saved.reason,
                "because": because,
            }));
        }
    }
    report["changed"] = (!settings.is_empty() || !tasks.is_empty()).into();
    report["settings"] = settings.into();
    report["tasks"] = tasks.into();
    report["next_runs"] = next_runs.into();
    report["lost_overrides"] = lost_overrides.into();
    Ok(report)
}

/// The serialized fields of `before` and `after` whose values differ; a
/// field that one side lacks is `null` there.
fn changed_fields<T: Serialize>(before: &T, after: &T) -> Result<Vec<Value>> {
    let (before, after) = (serde_json::to_value(before)?, serde_json::to_value(after)?);
    let names: BTreeSet<&String> = [&before, &after]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(Map::keys)
        .collect();
    Ok(names
        .into_iter()
        .filter(|&name| before[name] != after[name])
        .map(|name| json!({"field": name, "before": before[name], "after": after[name]}))
        .collect())
}

/// The saved next-run override of task `id`, whether or not it still applies.
fn override_of<'a>(overrides: &'a [Override], id: &str) -> Option<&'a Override> {
    overrides.iter().find(|value| value.task_id == id)
}

/// The next run of `task` as `task show` reports it, honoring its saved
/// override only while the daemon would; `null` without the task.
fn next_run(task: Option<&Task>, saved: Option<&Override>, now: DateTime<Utc>) -> Value {
    let Some(task) = task else {
        return Value::Null;
    };
    let scheduled = saved.filter(|value| value.invalid_for(Some(task)).is_none());
    let (at, label) = task_next(task, scheduled, now);
    json!({"at": at, "label": label, "rescheduled": scheduled.is_some()})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    const DEFAULTS: &str =
        "[defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n";

    /// A daily task; a line appended to it joins its table.
    fn task(id: &str, prompt: &str) -> String {
        format!(
            "[tasks.{id}]\nprompt = '''{prompt}'''\nrrule = \"FREQ=DAILY\"\n\
             dtstart = \"2025-01-01T08:00:00\"\n"
        )
    }

    /// Write a config root below `home`: `config.toml` and the files named
    /// relative to it. The state directory lies outside the root.
    fn root(home: &Path, main: &str, files: &[(&str, &str)]) -> Paths {
        let dir = home.join("reveil");
        for (name, text) in [("config.toml", main)].iter().chain(files) {
            let file = dir.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        Paths::new(Some(dir.join("config.toml")), Some(home.join("state"))).unwrap()
    }

    /// The code a caller sees for `error`, when it carries one.
    fn code(error: &eyre::Report) -> Option<ErrorCode> {
        error.downcast_ref::<CommandError>().map(|error| error.code)
    }

    /// Every file below `dir` with its bytes.
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![dir.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    files.insert(path, bytes);
                }
            }
        }
        files
    }

    #[test]
    fn a_dry_run_set_reports_the_effective_change_and_touches_no_file() {
        let home = tempfile::tempdir().unwrap();
        let main = format!("{DEFAULTS}{}enabled = true\n", task("a", "Do a."));
        let deps = format!(
            "[prompt]\nheader = \"Shared rules.\"\n{}",
            task("b", "Update b.")
        );
        let paths = root(home.path(), &main, &[("tasks/deps.toml", deps.as_str())]);
        let config_dir = paths.config.parent().unwrap();
        let files = snapshot(config_dir);

        let report = set(&paths, "b", "prompt", "New b.").unwrap();
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["file"], "tasks/deps.toml");
        assert_eq!(report["file_changed"], true);
        assert_eq!(report["changed"], true);
        assert_eq!(
            report["tasks"],
            json!([{"task": "b", "change": "changed", "fields": [{
                "field": "prompt",
                "before": "Shared rules.\n\nUpdate b.",
                "after": "Shared rules.\n\nNew b.",
            }]}])
        );
        assert_eq!(report["next_runs"], json!([]), "the schedule stays");

        // The anchor's seconds move every occurrence, whatever the time is.
        let report = set(&paths, "a", "dtstart", "2025-01-01T08:00:30").unwrap();
        let next = &report["next_runs"][0];
        assert_eq!(next["task"], "a");
        let at = |side: &str| next[side]["at"].as_str().unwrap().to_owned();
        assert!(at("before").ends_with("T08:00:00Z"), "{next}");
        assert!(at("after").ends_with("T08:00:30Z"), "{next}");

        let error = set(&paths, "a", "rrule", "FREQ=NOPE").unwrap_err();
        assert!(
            format!("{error:#}").contains("resulting config is invalid"),
            "{error:#}"
        );
        let error = set(&paths, "missing", "rrule", "FREQ=DAILY").unwrap_err();
        assert!(
            matches!(code(&error), Some(ErrorCode::TaskNotFound)),
            "{error:#}"
        );

        assert_eq!(snapshot(config_dir), files);
        assert!(!paths.state_dir.exists());
    }

    #[test]
    fn a_set_without_effect_still_says_whether_the_file_would_change() {
        let home = tempfile::tempdir().unwrap();
        let main = format!("{DEFAULTS}{}enabled = true\n", task("a", "Do a."));
        let paths = root(home.path(), &main, &[]);

        // Pinning the inherited value on the task changes the file only.
        let pinned = set(&paths, "a", "timezone", "UTC").unwrap();
        assert_eq!(pinned["changed"], false);
        assert_eq!(pinned["tasks"], json!([]));
        assert_eq!(pinned["file_changed"], true);

        let same = set(&paths, "a", "enabled", "true").unwrap();
        assert_eq!(same["changed"], false);
        assert_eq!(same["file_changed"], false);
    }

    #[test]
    fn only_a_change_that_invalidates_a_saved_override_reports_it_lost() {
        let home = tempfile::tempdir().unwrap();
        let main = format!("{DEFAULTS}{}enabled = true\n", task("a", "Do a."));
        let paths = root(home.path(), &main, &[]);
        let due_at: DateTime<Utc> = "2999-01-01T00:00:00Z".parse().unwrap();
        let current = config::load(&paths.config).unwrap();
        Store::open(&paths.database)
            .unwrap()
            .put_override(&Override {
                task_id: "a".into(),
                due_at,
                source_run: None,
                usage_deferred: false,
                reason: Some("CI pending".into()),
                created_at: due_at,
                schedule: current.tasks["a"].schedule_fingerprint(),
            })
            .unwrap();

        let kept = set(&paths, "a", "description", "nightly").unwrap();
        assert_eq!(kept["changed"], true);
        assert_eq!(kept["next_runs"], json!([]));
        assert_eq!(kept["lost_overrides"], json!([]));

        let moved = set(&paths, "a", "rrule", "FREQ=WEEKLY").unwrap();
        assert_eq!(
            moved["lost_overrides"],
            json!([{
                "task": "a",
                "due_at": "2999-01-01T00:00:00Z",
                "reason": "CI pending",
                "because": "task schedule changed",
            }])
        );
        let next = &moved["next_runs"][0];
        assert_eq!(next["before"]["at"], "2999-01-01T00:00:00Z");
        assert_eq!(next["before"]["rescheduled"], true);
        assert_eq!(next["after"]["rescheduled"], false);

        let disabled = set(&paths, "a", "enabled", "false").unwrap();
        assert_eq!(disabled["lost_overrides"][0]["because"], "task disabled");
        assert_eq!(disabled["next_runs"][0]["after"]["label"], "disabled");
    }

    #[test]
    fn diff_lists_only_what_another_root_changes_effectively() {
        let home = tempfile::tempdir().unwrap();
        let main = |slots: u8| {
            format!(
                "[settings]\nmax_concurrent = {slots}\n{DEFAULTS}{}",
                task("a", "Do a.")
            )
        };
        let deps = |other: &str| {
            format!(
                "[prompt]\nheader = \"{{{{include rules}}}}\"\n{}{}",
                task("b", "Update b."),
                task(other, "Update it.")
            )
        };
        let paths = root(
            home.path(),
            &main(2),
            &[
                ("tasks/deps.toml", deps("c").as_str()),
                ("snippets/rules.md", "Old rules.\n"),
            ],
        );
        let candidate = root(
            &home.path().join("candidate"),
            &main(3),
            &[
                ("tasks/deps.toml", deps("d").as_str()),
                ("snippets/rules.md", "New rules.\n"),
            ],
        );

        let report = diff(&paths, &candidate.config).unwrap();
        assert_eq!(report["changed"], true);
        assert_eq!(
            report["settings"],
            json!([{"field": "max_concurrent", "before": 2, "after": 3}])
        );
        let tasks = report["tasks"].as_array().unwrap();
        assert_eq!(
            tasks.len(),
            3,
            "task a is the same in both roots: {tasks:?}"
        );
        assert_eq!(
            tasks[0],
            json!({"task": "b", "change": "changed", "fields": [{
                "field": "prompt",
                "before": "Old rules.\n\nUpdate b.",
                "after": "New rules.\n\nUpdate b.",
            }]})
        );
        assert_eq!(tasks[1]["task"], "c");
        assert_eq!(tasks[1]["change"], "removed");
        assert_eq!(tasks[1]["definition"]["prompt"], "Old rules.\n\nUpdate it.");
        assert_eq!(tasks[2]["task"], "d");
        assert_eq!(tasks[2]["change"], "added");
        assert_eq!(tasks[2]["definition"]["prompt"], "New rules.\n\nUpdate it.");
        let disabled = json!({"at": null, "label": "disabled", "rescheduled": false});
        assert_eq!(
            report["next_runs"],
            json!([
                {"task": "c", "before": disabled, "after": null},
                {"task": "d", "before": null, "after": disabled},
            ])
        );

        let same = diff(&paths, &paths.config).unwrap();
        assert_eq!(same["changed"], false);
        assert_eq!(same["settings"], json!([]));
        assert_eq!(same["tasks"], json!([]));

        // A root directory is not the config file in it.
        let error = diff(&paths, candidate.config.parent().unwrap()).unwrap_err();
        assert!(
            matches!(code(&error), Some(ErrorCode::InvalidArguments)),
            "{error:#}"
        );
    }

    #[test]
    fn affected_follows_includes_in_bodies_headers_and_footers_only() {
        let home = tempfile::tempdir().unwrap();
        // A description is never expanded, and prose is not an include.
        let main = format!(
            "{DEFAULTS}{}{}description = \"{{{{include rules}}}}\"\n",
            task("a", "Step.\n{{include rules}}"),
            task("plain", "Follow the rules snippet.")
        );
        let deps = format!(
            "[prompt]\nheader = \"{{{{include rules}}}}\"\n\
             footer = \"{{{{include report}}}}\"\n{}{}",
            task("b", "{{include rules}}\nUpdate b."),
            task("c", "Update c.")
        );
        let other = task("e", "{{include rules-extra}}");
        let paths = root(
            home.path(),
            &main,
            &[
                ("tasks/deps.toml", deps.as_str()),
                ("tasks/other.toml", other.as_str()),
                ("snippets/rules.md", "Rules.\n"),
                ("snippets/rules-extra.md", "More rules.\n"),
                ("snippets/report.md", "Report.\n"),
                ("snippets/unused.md", "Nobody includes this.\n"),
            ],
        );
        let uses = |snippet: &str| {
            affected(&paths, snippet).unwrap()["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|task| format!("{}: {}", task["task"].as_str().unwrap(), task["parts"]))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            uses("rules"),
            [
                "a: [\"body\"]",
                "b: [\"header\",\"body\"]",
                "c: [\"header\"]"
            ]
        );
        assert_eq!(uses("report"), ["b: [\"footer\"]", "c: [\"footer\"]"]);
        assert_eq!(uses("rules-extra"), ["e: [\"body\"]"]);
        assert!(uses("unused").is_empty());

        let report = affected(&paths, "rules").unwrap();
        assert_eq!(report["file"], "snippets/rules.md");
        assert_eq!(report["tasks"][1]["source"], "tasks/deps.toml");
        assert_eq!(report["tasks"][1]["next_run"]["label"], "disabled");

        for name in ["missing", "../rules"] {
            let error = affected(&paths, name).unwrap_err();
            assert!(
                matches!(code(&error), Some(ErrorCode::InvalidArguments)),
                "{name}: {error:#}"
            );
        }
    }
}
