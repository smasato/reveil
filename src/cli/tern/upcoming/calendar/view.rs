use super::{Calendar, Day, Entry, Kind, Origin, PAGE, RunStatus, layout::Block, span, weekday};
use crate::cli::tern::{layout, local_time_tz};
use chrono::{DateTime, Local, TimeDelta, Timelike, Utc};
use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};
use tern_sdk::ui::{
    self, Actions, Column, Icon, TableRow, Tone,
    html::{self, El},
};

#[derive(Default)]
struct Totals {
    actual: f64,
    load: f64,
    planned: usize,
    unknown: usize,
}

impl Totals {
    fn add(&mut self, entry: &Entry) {
        match &entry.source.kind {
            Kind::Run { .. } => self.actual += entry.seconds(),
            Kind::Plan { estimate, .. } => {
                self.planned += usize::from(entry.slice.start == entry.at);
                if let Some(e) = estimate {
                    // Apportion expected load across civil days, not the
                    // unweighted height of the card or the wall-clock gap.
                    self.load += entry.seconds() * e.rate;
                } else {
                    self.unknown += 1;
                }
            }
        }
    }

    fn summary(&self) -> String {
        let load = if self.unknown > 0 && self.load == 0. {
            "—".to_owned()
        } else {
            span(self.load)
        };
        let mut text = format!("{} actual · {load} est. load", span(self.actual));
        if self.unknown > 0 {
            text.push_str(&format!(" · {} unknown", self.unknown));
        }
        text
    }
}

const COLOURS: [&str; 6] = [
    "cal-orange",
    "cal-blue",
    "cal-purple",
    "cal-green",
    "cal-red",
    "cal-teal",
];

/// Keep assignments through week and filter changes. Use distinct colours
/// until all have been claimed, then reuse by full repository path.
#[derive(Default)]
pub(super) struct Palette([Option<PathBuf>; COLOURS.len()]);

impl Palette {
    fn index(&self, repo: &Path) -> usize {
        let mut hash = DefaultHasher::new();
        repo.hash(&mut hash);
        let first = hash.finish() as usize % COLOURS.len();
        (first..COLOURS.len())
            .chain(0..first)
            .find(|&i| self.0[i].as_deref().is_none_or(|path| path == repo))
            .unwrap_or(first)
    }

    pub(super) fn reserve(&mut self, repo: &Path) {
        let index = self.index(repo);
        self.0[index].get_or_insert_with(|| repo.to_owned());
    }

    fn colour(&self, repo: &Path) -> &'static str {
        COLOURS[self.index(repo)]
    }
}

fn repo_name(path: &Path) -> &str {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_str()
        .unwrap_or_default()
}

fn repositories(repos: BTreeMap<&Path, Totals>, total: f64, palette: &Palette) -> El<()> {
    let mut segments: Vec<_> = repos
        .into_iter()
        .filter(|(_, t)| t.actual + t.load > 0.)
        .collect();
    segments.sort_by(|(_, a), (_, b)| (b.actual + b.load).total_cmp(&(a.actual + a.load)));
    html::div()
        .class("cal-repos")
        .key("repos")
        .children(segments.into_iter().map(|(repo, t)| {
            let seconds = t.actual + t.load;
            html::div()
                .class(format!("cal-share {}", palette.colour(repo)))
                .basis(seconds / total)
                .title(format!("{} · {}", repo.display(), t.summary()))
                .child(html::div().text(repo_name(repo)))
                .child(
                    html::div()
                        .class("cal-bar")
                        .child(html::div().class("cal-actual").basis(t.actual / seconds))
                        .child(html::div().class("cal-estimate").basis(t.load / seconds)),
                )
        }))
}

fn button(label: &str, key: &str) -> ui::Button<()> {
    ui::button(label).key(key).on_click(())
}

fn spacer(portion: f64) -> El<()> {
    html::div().class("cal-space").basis(portion).shrink(0.)
}

impl Entry {
    fn summary(&self) -> String {
        let mut line = format!(
            "{} · {} · {}",
            self.slice.start.with_timezone(&Local).format("%a %H:%M"),
            self.source.task,
            self.source.label()
        );
        let duration = self.duration();
        if !duration.is_empty() {
            line.push_str(" · ");
            line.push_str(&duration);
        }
        line
    }

    fn title(&self, summary: &str) -> String {
        let mut title = format!(
            "{summary} · {}\n{}",
            self.source.repo.display(),
            local_time_tz(self.at)
        );
        match &self.source.kind {
            Kind::Plan {
                reason, estimate, ..
            } => {
                if let Some(e) = estimate {
                    title.push_str(&format!(
                        "\n{:.0}% launch rate · {} est. load",
                        e.rate * 100.,
                        span(e.load_secs())
                    ));
                }
                if let Some(reason) = reason {
                    title.push('\n');
                    title.push_str(reason);
                }
            }
            Kind::Run { id, .. } => title.push_str(&format!("\n{id}")),
        }
        title
    }
}

impl Calendar {
    pub(in crate::cli::tern::upcoming) fn toolbar(&self, cols: u32) -> ui::Row<()> {
        let day = self.day_only(cols) || self.agenda;
        let (prev, next, period) = if day {
            (
                "cal-prev-day",
                "cal-next-day",
                self.date().format("%a, %b %-d, %Y").to_string(),
            )
        } else {
            let monday = self.monday();
            (
                "cal-prev-week",
                "cal-next-week",
                format!(
                    "{} – {}",
                    monday.format("%b %-d"),
                    (monday + TimeDelta::days(6)).format("%b %-d, %Y")
                ),
            )
        };
        let mut row = layout::toolbar()
            .key("calendar-controls")
            .child(button("", prev).icon(Icon::ArrowLeft).aria(if day {
                "Previous day"
            } else {
                "Previous week"
            }))
            .child(button("Today", "cal-today"))
            .child(button("", next).icon(Icon::ArrowRight).aria(if day {
                "Next day"
            } else {
                "Next week"
            }))
            .child(ui::text(period));
        if !self.agenda {
            if self.week_fits(cols) {
                row = row.child(
                    layout::segments(
                        "calendar-span",
                        if day { "day" } else { "week" },
                        [("week", "Week"), ("day", "Day")],
                    )
                    .aria("Calendar range"),
                );
            }
            row = row
                .child(
                    button("", "cal-zoom-out")
                        .icon(Icon::Minus)
                        .disabled(!self.zoom.can_step(false))
                        .aria("Zoom out")
                        .title("Zoom out (-)"),
                )
                .child(
                    button("", "cal-zoom-in")
                        .icon(Icon::Plus)
                        .disabled(!self.zoom.can_step(true))
                        .aria("Zoom in")
                        .title("Zoom in (+)"),
                );
        }
        row.child(
            button(if self.agenda { "Grid" } else { "Agenda" }, "cal-agenda")
                .title("Toggle the selected day's agenda (Space)"),
        )
    }

    pub(in crate::cli::tern::upcoming) fn view(
        &self,
        page: ui::Col<()>,
        cols: u32,
        now: DateTime<Utc>,
    ) -> ui::Col<()> {
        let single = self.day_only(cols) || self.agenda;
        let index = weekday(self.date());
        let range = if single { index..index + 1 } else { 0..7 };
        let days = &self.days[range.clone()];
        let shown = days.iter().map(|d| d.visible.len()).sum();
        let count = days.iter().map(|d| d.entries.len()).sum();
        let mut filters = self
            .filters
            .bar("Search task, repository or status", shown, count);
        if self.agenda {
            return self.agenda_view(page.child(filters));
        }
        let today = now.with_timezone(&Local);
        let mut totals = Totals::default();
        let mut repos = BTreeMap::<&Path, Totals>::new();
        let mut head = html::div().key("dates").class("cal-cols cal-dates").child(
            html::div()
                .class("cal-local")
                .text("Local")
                .title(today.format("%Z %:z").to_string()),
        );
        for i in range.clone() {
            let date = self.monday() + TimeDelta::days(i as i64);
            let mut day = Totals::default();
            for entry in self.days[i].matching() {
                day.add(entry);
                repos.entry(&entry.source.repo).or_default().add(entry);
            }
            totals.actual += day.actual;
            totals.load += day.load;
            totals.unknown += day.unknown;
            let mut class = String::from("cal-date");
            if date == today.date_naive() {
                class.push_str(" cal-today");
            }
            if i == index {
                class.push_str(" cal-focus");
            }
            head = head.child(
                html::button("")
                    .class(class)
                    .key(format!("cal-day-{i}"))
                    .on_click(())
                    .title(day.summary())
                    .child(html::strong(date.format("%a %-d").to_string()))
                    .child(html::span(format!(
                        "{} · {} due",
                        span(day.actual),
                        day.planned
                    ))),
            );
        }
        filters = filters.child(
            ui::text(totals.summary())
                .tone(Tone::Muted)
                .title("Slot time so far · expected load at the observed launch rate"),
        );
        let mut page = page.child(filters);
        let total = totals.actual + totals.load;
        if total > 0. {
            page = page.child(repositories(repos, total, &self.palette));
        }
        let selection = match self.selected() {
            Some(entry) => {
                let summary = entry.summary();
                let title = entry.title(&summary);
                html::button(summary)
                    .class(format!(
                        "cal-selected {}",
                        self.palette.colour(&entry.source.repo)
                    ))
                    .title(title)
                    .actions(Actions::new().click(format!("calendar-open:{}", entry.id)))
            }
            None => html::div()
                .class("cal-empty")
                .text(if shown == 0 && count > 0 {
                    "No matching entries"
                } else {
                    "No entries on the selected day"
                }),
        };
        let mut axis = html::div().class("cal-axis").key("axis");
        for tick in 0..48 {
            axis = axis.child(
                html::div()
                    .basis(1. / 48.)
                    .shrink(0.)
                    .key(format!("t{tick}"))
                    .text(format!("{:02}:{:02}", tick / 2, tick % 2 * 30)),
            );
        }
        let mut grid = html::div()
            .key("grid")
            .class(format!("cal-cols cal-grid cal-h{}", self.zoom.height()))
            .child(axis);
        for i in range {
            let date = self.monday() + TimeDelta::days(i as i64);
            let mut day = self
                .column(&self.days[i], if single { 6 } else { 3 })
                .key(format!("day{i}"));
            if date == today.date_naive() {
                day = day.child(
                    html::div()
                        .class("cal-now")
                        .key("now")
                        .child(spacer(
                            f64::from(today.num_seconds_from_midnight()) / 86400.,
                        ))
                        .child(
                            html::div()
                                .class("cal-line")
                                .title(today.format("Now %H:%M").to_string()),
                        ),
                );
            }
            grid = grid.child(day);
        }
        page.child(
            html::div()
                .key("cal")
                .class(if single {
                    "cal-frame cal-day"
                } else {
                    "cal-frame"
                })
                .grow(1.)
                .shrink(1.)
                .child(selection)
                .child(head)
                .child(html::div().class("cal-scroll").key("scroll").child(grid)),
        )
    }

    fn column(&self, day: &Day, limit: usize) -> El<()> {
        let mut column = html::div().class("cal-column");
        let mut cursor = 0.;
        let selected = day.position(&self.filters.selected);
        for band in day.bands(self.zoom, limit) {
            if cursor < band.top {
                column = column.child(spacer(band.top - cursor));
            }
            let height = band.bottom - band.top;
            let mut row = html::div().class("cal-band").basis(height).shrink(0.);
            for blocks in band.lanes {
                let mut lane = html::div().class("cal-lane");
                let mut y = band.top;
                for block in blocks {
                    if y < block.top {
                        lane = lane.child(spacer((block.top - y) / height));
                    }
                    let fraction = (block.bottom - block.top) / height;
                    let active = selected.is_some_and(|i| block.rows.contains(&i));
                    lane = lane.child(self.card(day, &block, active).basis(fraction).shrink(0.));
                    y = block.bottom;
                }
                row = row.child(lane);
            }
            cursor = band.bottom;
            column = column.child(row);
        }
        column
    }

    fn card(&self, day: &Day, block: &Block, selected: bool) -> El<()> {
        let entry = day.at(block.rows.start);
        let active = if selected { " cal-active" } else { "" };
        if block.rows.len() > 1 {
            let id = if selected {
                &self.filters.selected
            } else {
                &entry.id
            };
            let label = format!(
                "{} · {} entries",
                entry.slice.start.with_timezone(&Local).format("%H:%M"),
                block.rows.len()
            );
            return html::button("")
                .class(format!("cal-card cal-cluster{active}"))
                .child(html::strong(&label))
                .title(format!("{label} · Open day agenda"))
                .actions(Actions::new().click(format!("calendar-more:{id}")));
        }
        let source = &entry.source;
        let style = if matches!(source.kind, Kind::Plan { .. }) {
            "cal-plan"
        } else {
            "cal-run"
        };
        let pixels = (entry.slice.bottom - entry.slice.top) * f64::from(self.zoom.height());
        let title = match source.kind {
            Kind::Plan {
                origin: Origin::Regular,
                ..
            }
            | Kind::Run {
                status: RunStatus::Success,
                ..
            } => source.task.clone(),
            _ => format!("{} · {}", source.label(), source.task),
        };
        let summary = entry.summary();
        let mut card = html::button("")
            .actions(Actions::new().click(format!("calendar-open:{}", entry.id)))
            .title(entry.title(&summary))
            .aria(summary);
        let colour = self.palette.colour(&source.repo);
        if pixels < 19. {
            // The label can extend beyond the interval. Keep the painted
            // part at its true position, including a marker just before 24:00.
            let height = block.bottom - block.top;
            let offset = (entry.slice.top - block.top) / height;
            let fraction = (entry.slice.bottom - entry.slice.top) / height;
            card = card
                .class(format!("cal-card cal-short {colour}{active}"))
                .child(
                    html::div().class("cal-ink").child(spacer(offset)).child(
                        html::div()
                            .class(format!("cal-stroke {style}"))
                            .basis(fraction)
                            .shrink(0.),
                    ),
                );
        } else {
            card = card.class(format!("cal-card {style} {colour}{active}"));
        }
        card = card.child(html::strong(title));
        if pixels >= 54. {
            card = card.child(html::span(repo_name(&source.repo)));
        }
        if pixels >= 37. {
            card = card.child(html::span(entry.duration()).class("cal-duration"));
        }
        card
    }

    fn agenda_view(&self, page: ui::Col<()>) -> ui::Col<()> {
        let day = self.day();
        let count = day.visible.len();
        if count == 0 {
            return page
                .child(layout::empty("No entries on this day", Icon::History, "").frame(true));
        }
        let first = day.position(&self.filters.selected).unwrap_or(0) / PAGE * PAGE;
        let end = (first + PAGE).min(count);
        let mut page = page;
        if count > PAGE {
            let mut row =
                layout::toolbar().child(ui::text(format!("{}–{end} of {count}", first + 1)));
            if first > 0 {
                row = row.child(button("Earlier", "cal-earlier"));
            }
            if end < count {
                row = row.child(button("Later", "cal-later"));
            }
            page = page.child(row);
        }
        let rows = (first..end).map(|i| {
            let e = day.at(i);
            TableRow::new(&e.id)
                .cell(
                    "time",
                    e.slice
                        .start
                        .with_timezone(&Local)
                        .format("%H:%M:%S %:z")
                        .to_string(),
                )
                .cell("task", e.source.task.as_str())
                .cell("status", e.source.label())
                .cell("duration", e.duration())
                .cell("repo", repo_name(&e.source.repo))
        });
        page.child(
            ui::table()
                .key("calendar-agenda")
                .selectable(true)
                .selected(&self.filters.selected)
                .col(Column::new("time", "Local time").priority(5.))
                .col(Column::new("task", "Task").grow(1.).priority(4.))
                .col(Column::new("status", "Status").priority(3.))
                .col(Column::new("duration", "Duration").priority(2.))
                .col(Column::new("repo", "Repository").priority(1.))
                .rows(rows.collect::<Vec<_>>()),
        )
    }
}
