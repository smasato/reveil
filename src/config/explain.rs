use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eyre::{Context, Result, eyre};
use toml_edit::Document;

use crate::model::{CommandError, Task};

pub(crate) struct Explanation {
    pub(crate) task: Task,
    pub(crate) task_file: PathBuf,
    pub(crate) fields: BTreeMap<&'static str, FieldSource>,
    pub(crate) prompt_parts: Vec<PromptPart>,
}

#[derive(Clone, Copy)]
pub(crate) enum Scope {
    Task,
    TaskFileDefaults,
    MainDefaults,
    BuiltIn,
    Omp,
}

pub(crate) struct FieldSource {
    pub(crate) scope: Scope,
    pub(crate) line: Option<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum PromptPartKind {
    Header,
    Body,
    Footer,
}

impl PromptPartKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Header => "header",
            Self::Body => "body",
            Self::Footer => "footer",
        }
    }
}

pub(crate) struct PromptPart {
    pub(crate) kind: PromptPartKind,
    pub(crate) line: usize,
    pub(crate) includes: Vec<IncludedSnippet>,
}

pub(crate) struct IncludedSnippet {
    pub(crate) file: PathBuf,
    pub(crate) line: usize,
}

pub(crate) fn load(path: &Path, id: &str) -> Result<Explanation> {
    explain(path, id, None)
}

pub(crate) fn load_for_scheduler(path: &Path, id: &str) -> Result<Explanation> {
    explain(path, id, Some(&mut BTreeMap::new()))
}

fn explain(
    path: &Path,
    id: &str,
    mut errors: Option<&mut BTreeMap<String, String>>,
) -> Result<Explanation> {
    let mut trace = Trace {
        id,
        main_text: String::new(),
        task_file_text: None,
        fields: BTreeMap::new(),
        prompt_parts: Vec::new(),
    };
    let mut config = super::load_with(path, None, Some(&mut trace), errors.as_deref_mut())?;
    if let Some(message) = errors.and_then(|errors| errors.remove(id)) {
        return Err(eyre!(message));
    }
    let task = config
        .tasks
        .remove(id)
        .ok_or_else(|| CommandError::task_not_found(id))?;
    let task_file = config.sources.remove(id).expect("task has a defining file");
    trace.finish(path, task_file, task)
}

/// Record choices made by the resolver and retain only the two relevant TOML
/// documents. Normal config loads do not parse spans or collect provenance.
pub(super) struct Trace<'a> {
    pub(super) id: &'a str,
    pub(super) main_text: String,
    pub(super) task_file_text: Option<String>,
    fields: BTreeMap<&'static str, Scope>,
    prompt_parts: Vec<(PromptPartKind, Vec<IncludedSnippet>)>,
}

impl Trace<'_> {
    pub(super) fn selected<'v, T>(
        trace: Option<&mut Self>,
        name: &'static str,
        selected: Option<(&'v T, Scope)>,
        fallback: Scope,
    ) -> Option<&'v T> {
        if let Some(trace) = trace {
            trace
                .fields
                .insert(name, selected.map_or(fallback, |(_, scope)| scope));
        }
        selected.map(|(value, _)| value)
    }

    pub(super) fn prompt_part(&mut self, kind: PromptPartKind) -> &mut Vec<IncludedSnippet> {
        self.prompt_parts.push((kind, Vec::new()));
        &mut self.prompt_parts.last_mut().expect("part just pushed").1
    }

    fn finish(self, main_file: &Path, task_file: PathBuf, task: Task) -> Result<Explanation> {
        let main = Document::parse(self.main_text.as_str())
            .wrap_err_with(|| format!("locate fields in {}", main_file.display()))?;
        let file = self
            .task_file_text
            .as_deref()
            .map(Document::parse)
            .transpose()
            .wrap_err_with(|| format!("locate fields in {}", task_file.display()))?;
        let defining_doc = file.as_ref().unwrap_or(&main);
        let fields = self
            .fields
            .into_iter()
            .map(|(name, scope)| {
                let line = match scope {
                    Scope::Task => Some(line_of(defining_doc, &["tasks", self.id], name)?),
                    Scope::TaskFileDefaults => Some(line_of(defining_doc, &["defaults"], name)?),
                    Scope::MainDefaults => Some(line_of(&main, &["defaults"], name)?),
                    Scope::BuiltIn | Scope::Omp => None,
                };
                Ok((name, FieldSource { scope, line }))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let body_line = fields["prompt"].line.expect("task prompt is required");
        let prompt_parts = self
            .prompt_parts
            .into_iter()
            .map(|(kind, includes)| {
                let line = match kind {
                    PromptPartKind::Body => body_line,
                    PromptPartKind::Header | PromptPartKind::Footer => {
                        line_of(defining_doc, &["prompt"], kind.label())?
                    }
                };
                Ok(PromptPart {
                    kind,
                    line,
                    includes,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Explanation {
            task,
            task_file,
            fields,
            prompt_parts,
        })
    }
}

fn line_of(doc: &Document<&str>, table: &[&str], field: &str) -> Result<usize> {
    let span = table
        .iter()
        .try_fold(doc.as_item(), |item, &key| item.get(key))
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.key(field))
        .and_then(toml_edit::Key::span)
        .ok_or_else(|| eyre!("cannot locate {field} in {table:?}"))?;
    Ok(1 + doc.raw().as_bytes()[..span.start]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count())
}
