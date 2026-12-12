use super::{local_time, model_label, model_name, scheduler_notice};
use crate::cli::TaskRow;
use std::collections::BTreeSet;
use tern_sdk::ui::{
    self, BadgeSpec, Column, SelectOption, Sort, StatItem, TableRow, TextCell, Tone,
};
use tern_sdk::{Key, View};

impl TaskRow {
    fn status(&self) -> (&'static str, Tone) {
        if !self.enabled {
            ("Disabled", Tone::Neutral)
        } else if self.rescheduled {
            ("Rescheduled", Tone::Warning)
        } else {
            ("Enabled", Tone::Success)
        }
    }
}

fn stats(rows: &[TaskRow]) -> ui::Stats<()> {
    let enabled = rows.iter().filter(|r| r.enabled).count();
    let next = rows
        .first()
        .and_then(|r| r.next)
        .map_or_else(|| "None".into(), local_time);
    ui::stats([
        StatItem::new("Tasks", rows.len().to_string()),
        StatItem::new("Enabled", enabled.to_string()).tone(Tone::Success),
        StatItem::new("Disabled", (rows.len() - enabled).to_string()),
        StatItem::new("Next run", next),
    ])
}

// Tern sizes badges in character cells. Move the excess from Status (2)
// to Description (6), keeping the intervening headers and cells aligned.
pub(super) const TABLE_CSS: &str = "
    [data-role='tasks']:has(.sf-tbl-c:not(.off) .sf-badge) .sf-tbl-row > :nth-child(n+2):nth-child(-n+5) {
        margin-right: 20px;
    }
    [data-role='tasks']:has(.sf-tbl-c:not(.off) .sf-badge) .sf-tbl-row > :nth-child(n+3):nth-child(-n+6) {
        margin-left: -20px;
    }
";

fn table<'a>(rows: impl Iterator<Item = &'a TaskRow>, interactive: bool) -> ui::Table<()> {
    let columns = [
        ("task", "Task", 8.),
        ("status", "Status", 6.),
        ("next", "Next run", if interactive { 7. } else { 3. }),
        ("model", "Model · effort", 5.),
        ("advisor", "Advisor · effort", 4.),
        (
            "description",
            "Description",
            if interactive { 3. } else { 7. },
        ),
        ("repo", "Repo", 2.),
        ("timeout", "Timeout", 1.),
    ];
    let rows = rows.map(|r| {
        let (status, tone) = r.status();
        let row = TableRow::new(&r.id)
            .cell("task", r.id.as_str())
            .cell("status", BadgeSpec::new(status).tone(tone))
            .cell("description", r.description.as_str())
            .cell("repo", r.repo.as_str())
            .cell("timeout", r.timeout.as_str());
        if interactive {
            let next = match r.next {
                Some(at) => TextCell::new(local_time(at)).title(&r.label),
                None => TextCell::new(r.label.as_str()),
            };
            row.cell("next", next)
                .cell(
                    "model",
                    model_label(r.model.as_deref(), r.thinking.as_deref()),
                )
                .cell("advisor", model_name(r.advisor.as_deref()))
        } else {
            row.cell("next", r.label.as_str())
        }
    });
    ui::table()
        .key("tasks")
        .role("tasks")
        .selectable(interactive)
        .cols(
            columns
                .into_iter()
                .filter(|(id, _, _)| interactive || !matches!(*id, "model" | "advisor"))
                .map(|(id, name, priority)| {
                    let col = Column::new(id, name)
                        .priority(priority)
                        .sortable(interactive);
                    if id == "description" {
                        col.grow(1.)
                    } else {
                        col
                    }
                })
                .collect::<Vec<_>>(),
        )
        .empty("No matching tasks")
        .rows(rows.collect::<Vec<_>>())
}

pub(crate) fn tasks_view(rows: &[TaskRow]) -> View {
    View::new().main(tern_sdk::nodes![stats(rows), table(rows.iter(), false)])
}

#[derive(Default)]
pub(super) struct Tasks {
    pub rows: Vec<TaskRow>,
    pub status: String,
    pub repo: String,
    pub column: String,
    pub descending: bool,
    pub searching: bool,
    query: String,
    cursor: usize,
}

impl Tasks {
    pub fn visible(&self) -> Vec<&TaskRow> {
        let query = self.query.trim().to_lowercase();
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .filter(|r| {
                (self.repo.is_empty() || self.repo == r.repo)
                    && match self.status.as_str() {
                        "Enabled" => r.enabled,
                        "Disabled" => !r.enabled,
                        "Rescheduled" => r.rescheduled,
                        _ => true,
                    }
                    && (query.is_empty()
                        || [
                            Some(&r.id),
                            Some(&r.description),
                            Some(&r.repo),
                            r.model.as_ref(),
                            r.thinking.as_ref(),
                            r.advisor.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|s| s.to_lowercase().contains(&query)))
            })
            .collect();
        if self.descending || !matches!(self.column.as_str(), "" | "next") {
            rows.sort_by(|a, b| {
                let order = match self.column.as_str() {
                    "task" => a.id.cmp(&b.id),
                    "description" => a.description.cmp(&b.description),
                    "model" => model_name(a.model.as_deref())
                        .cmp(model_name(b.model.as_deref()))
                        .then_with(|| a.thinking.cmp(&b.thinking)),
                    "advisor" => {
                        model_name(a.advisor.as_deref()).cmp(model_name(b.advisor.as_deref()))
                    }
                    "repo" => a.repo.cmp(&b.repo),
                    "timeout" => a.timeout_secs.cmp(&b.timeout_secs),
                    "status" => a.status().0.cmp(b.status().0),
                    _ if a.next.is_none() != b.next.is_none() => {
                        return a.next.is_none().cmp(&b.next.is_none());
                    }
                    _ => a.next.cmp(&b.next),
                };
                if self.descending {
                    order.reverse()
                } else {
                    order
                }
            });
        }
        rows
    }

    pub fn view(&self, selected: &str, status: &serde_json::Value) -> View {
        let rows = self.visible();
        let repos: BTreeSet<_> = self.rows.iter().map(|r| r.repo.as_str()).collect();
        let search = ui::input()
            .key("search")
            .placeholder("Search tasks, descriptions, repos, models")
            .clear(true)
            .text(&self.query)
            .cursor(self.query[..self.cursor].encode_utf16().count())
            .grow(1.);
        let filters = ui::row()
            .key("filters")
            .gap("sm")
            .wrap(true)
            .child(search)
            .child(
                ui::select().key("status").value(&self.status).options(
                    ["", "Enabled", "Disabled", "Rescheduled"]
                        .map(|s| {
                            SelectOption::new(s, if s.is_empty() { "All statuses" } else { s })
                        })
                        .to_vec(),
                ),
            )
            .child(
                ui::select().key("repo").value(&self.repo).options(
                    std::iter::once(SelectOption::new("", "All repos"))
                        .chain(repos.into_iter().map(|s| SelectOption::new(s, s)))
                        .collect::<Vec<_>>(),
                ),
            )
            .child(ui::text(format!("{} / {}", rows.len(), self.rows.len())).tone(Tone::Muted));
        let col = if self.column.is_empty() {
            "next"
        } else {
            &self.column
        };
        let sort = if self.descending {
            Sort::desc(col)
        } else {
            Sort::asc(col)
        };
        let mut page = ui::col();
        if status.is_null() {
            page = page.child(stats(&self.rows));
        } else {
            let runs = super::items(&status["runs"]);
            let count = |state: &str| {
                runs.iter()
                    .filter(|run| run["status"] == state)
                    .count()
                    .to_string()
            };
            page = page.child(ui::stats([
                StatItem::new("Tasks", self.rows.len().to_string()),
                StatItem::new(
                    "Occupied slots",
                    format!(
                        "{} / {}",
                        status["occupied_slots"], status["max_concurrent"]
                    ),
                ),
                StatItem::new("Queued", count("queued")),
                StatItem::new("Needs attention", count("attention")).tone(
                    if runs.iter().any(|r| r["status"] == "attention") {
                        Tone::Warning
                    } else {
                        Tone::Neutral
                    },
                ),
            ]));
        }
        if let Some(notice) = scheduler_notice(status) {
            page = page.child(notice);
        }
        View::new().main(
            page.child(filters)
                .child(table(rows.into_iter(), true).sort(sort).selected(selected)),
        )
    }

    pub fn clear(&mut self) {
        self.query.clear();
        self.cursor = 0;
    }

    pub fn key(&mut self, key: &Key) {
        let prev = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let next = self.query[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8());
        match key.name.as_str() {
            "escape" | "enter" | "down" => self.searching = false,
            "home" => self.cursor = 0,
            "end" => self.cursor = self.query.len(),
            "left" => self.cursor = prev,
            "right" => self.cursor = next,
            "backspace" => {
                self.query.replace_range(prev..self.cursor, "");
                self.cursor = prev;
            }
            "delete" => self.query.replace_range(self.cursor..next, ""),
            _ if key.is("ctrl+u") => self.clear(),
            _ => {
                if let Some(text) = if key.name == "paste" {
                    key.text.as_deref()
                } else {
                    key.typed()
                } {
                    self.query.insert_str(self.cursor, text);
                    self.cursor += text.len();
                }
            }
        }
    }

    pub fn edit(&mut self, edit: &tern_sdk::wire::Edit) {
        // Native IME edits address UTF-16 code units, unlike Rust string offsets.
        let mut units: Vec<_> = self.query.encode_utf16().collect();
        if edit.len != units.len() || edit.from > edit.to || edit.to > units.len() {
            return;
        }
        units.splice(edit.from..edit.to, edit.text.encode_utf16());
        if let Ok(query) = String::from_utf16(&units)
            && let Some(prefix) = units.get(..edit.cursor)
            && let Ok(prefix) = String::from_utf16(prefix)
        {
            self.query = query;
            self.cursor = prefix.len();
        }
    }
}
