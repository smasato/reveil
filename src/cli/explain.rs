use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use eyre::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::explain::{self, PromptPartKind, Scope};
use crate::paths::Paths;

use super::{print_table, source_label, write_stdout};

#[derive(Serialize)]
struct Source<'a> {
    scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
}

impl fmt::Display for Source<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self.scope {
            "main_defaults" => "main defaults",
            "task_file_defaults" => "task-file defaults",
            "built_in" => "built-in",
            "omp" => "omp defaults",
            scope => scope,
        };
        match (&self.file, self.line) {
            (Some(file), Some(line)) => write!(f, "{file}:{line} ({label})"),
            _ => f.write_str(label),
        }
    }
}

#[derive(Serialize)]
struct Field<'a> {
    value: Value,
    source: Source<'a>,
}

#[derive(Serialize)]
struct PromptPart<'a> {
    kind: &'static str,
    source: Source<'a>,
    includes: Vec<Source<'a>>,
}

#[derive(Serialize)]
struct Report<'a> {
    task: &'a str,
    fields: BTreeMap<&'static str, Field<'a>>,
    prompt_parts: Vec<PromptPart<'a>>,
}

pub(super) fn show(paths: &Paths, task: &str, json: bool) -> Result<()> {
    let explanation = explain::load(&paths.config, task)
        .wrap_err_with(|| format!("cannot explain task {task} from {}", paths.config.display()))
        .map_err(super::config_error)?;
    let main_file = source_label(paths, &paths.config);
    let task_file = source_label(paths, &explanation.task_file);

    let Value::Object(mut values) = serde_json::to_value(&explanation.task)? else {
        unreachable!("Task serializes as an object");
    };
    for (field, key) in [
        ("timeout", "timeout_secs"),
        ("max_start_delay", "max_start_delay_secs"),
        ("max_unchecked", "max_unchecked_secs"),
    ] {
        let value = values.remove(key).expect("task serializes duration fields");
        values.insert(field.into(), value);
    }
    for (name, key) in [
        ("poll_interval", "poll_interval_secs"),
        ("max_poll_unchecked", "max_poll_unchecked_secs"),
        ("loop_interval", "loop_interval_secs"),
    ] {
        if let Some(value) = values.remove(key) {
            values.insert(name.into(), value);
        }
    }
    values.entry("loop_interval").or_insert(json!(0));
    // Explain the configuration keys, not the serialized Reschedule object.
    values.insert(
        "reschedule".into(),
        json!(explanation.task.reschedule.is_some()),
    );
    if let Some(bounds) = explanation.task.reschedule {
        values.insert("reschedule_min".into(), json!(bounds.min_secs));
        values.insert("reschedule_max".into(), json!(bounds.max_secs));
    }

    let fields = explanation
        .fields
        .into_iter()
        .map(|(name, origin)| {
            let (scope, file) = match origin.scope {
                Scope::Task => ("task", Some(task_file.as_str())),
                Scope::TaskFileDefaults => ("task_file_defaults", Some(task_file.as_str())),
                Scope::MainDefaults => ("main_defaults", Some(main_file.as_str())),
                Scope::BuiltIn => ("built_in", None),
                Scope::Omp => ("omp", None),
            };
            let value = values
                .remove(name)
                .expect("effective value for resolved field");
            let source = Source {
                scope,
                file: file.map(Cow::Borrowed),
                line: origin.line,
            };
            (name, Field { value, source })
        })
        .collect();
    let prompt_parts = explanation
        .prompt_parts
        .iter()
        .map(|part| PromptPart {
            kind: part.kind.label(),
            source: Source {
                scope: match part.kind {
                    PromptPartKind::Body => "task",
                    PromptPartKind::Header | PromptPartKind::Footer => "prompt",
                },
                file: Some(Cow::Borrowed(&task_file)),
                line: Some(part.line),
            },
            includes: part
                .includes
                .iter()
                .map(|snippet| Source {
                    scope: "snippet",
                    file: Some(Cow::Owned(source_label(paths, &snippet.file))),
                    line: Some(snippet.line),
                })
                .collect(),
        })
        .collect();
    let report = Report {
        task,
        fields,
        prompt_parts,
    };
    if json {
        write_stdout(format_args!("{}\n", serde_json::to_string_pretty(&report)?));
    } else {
        print(&report, &explanation.task.prompt);
    }
    Ok(())
}

fn print(report: &Report<'_>, prompt: &str) {
    let rows = report
        .fields
        .iter()
        .map(|(&name, field)| {
            let value = match (name, &field.value) {
                ("prompt", _) => "(below)".into(),
                (
                    "timeout" | "max_start_delay" | "max_unchecked" | "reschedule_min"
                    | "reschedule_max" | "poll_interval" | "loop_interval" | "max_poll_unchecked",
                    Value::Number(secs),
                ) => humantime::format_duration(Duration::from_secs(secs.as_u64().unwrap()))
                    .to_string(),
                ("max_start_delay" | "max_unchecked", Value::Null) => "(not set)".into(),
                (_, Value::Null) => "(inherited)".into(),
                (_, Value::String(value))
                    if !value.is_empty() && !value.chars().any(char::is_control) =>
                {
                    value.clone()
                }
                (_, value) => value.to_string(),
            };
            vec![name.to_string(), value, field.source.to_string()]
        })
        .collect::<Vec<_>>();
    write_stdout(format_args!("Task {}\n\n", report.task));
    print_table(&["FIELD", "VALUE", "SOURCE"], &rows, "");
    write_stdout(format_args!("\nPrompt sources (in order)\n"));
    for part in &report.prompt_parts {
        write_stdout(format_args!("  {}  {}\n", part.kind, part.source));
        for snippet in &part.includes {
            write_stdout(format_args!("    include  {snippet}\n"));
        }
    }
    write_stdout(format_args!("\nPrompt\n{prompt}\n"));
}
