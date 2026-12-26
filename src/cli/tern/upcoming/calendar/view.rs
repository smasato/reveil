use super::{
    Agenda, Calendar, Colour, Day, Entry, FIRST_DATE, Kind, LAST_DATE, NO_WORKER, Origin, PAGE,
    Period, RunStatus, Subset, WEEK_COLS, Zoom,
    layout::{Block, LABEL_PX, Rows, Scale},
    span,
};
use crate::cli::tern::{facets::Repositories, layout, local_time_tz, status_tone};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, Timelike, Utc};
use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};
use tern_sdk::ui::{
    self, Actions, Column, Icon, SelectOption, TableRow, TextCell, Tone,
    html::{self, El},
};

/// The width of the time axis.
pub(super) const GUTTER_COLS: u32 = 12;
/// The narrowest readable label.
pub(super) const LANE_COLS: usize = 12;

#[derive(Default)]
struct Counts([usize; Subset::ALL.len()]);

impl Counts {
    fn add(&mut self, entry: &Entry) {
        if let Some(kind) = entry.subset() {
            self.0[kind as usize] += 1;
        }
    }

    fn get(&self, kind: Subset) -> usize {
        self.0[kind as usize]
    }
}

impl Subset {
    fn count_button(self, count: usize, date: NaiveDate) -> El<()> {
        let kind = self.key();
        let title = format!(
            "{} · {count} shown · {}",
            self.title(),
            date.format("%A, %B %-d, %Y")
        );
        let class = match self {
            Self::Failures => "cal-count cal-failed",
            Self::Warnings => "cal-count cal-warning",
            Self::Success => "cal-count cal-success",
            Self::Due | Self::Skipped => "cal-count",
        };
        html::button("")
            .class(class)
            .key(kind)
            .aria(&title)
            .title(title)
            .child(html::span(format!("{count} {kind}")))
            .actions(Actions::new().click(format!("calendar-count:{kind}:{date}")))
    }
}

#[derive(Default)]
struct Totals {
    actual: f64,
    load: f64,
    unknown: usize,
}

impl Totals {
    fn add(&mut self, entry: &Entry) {
        match &entry.source.kind {
            Kind::Run { .. } => self.actual += entry.seconds(),
            Kind::Plan { estimate, .. } => {
                if let Some(e) = estimate {
                    // Apportion expected load across civil days, not the
                    // unweighted height of the card or the wall-clock gap.
                    if e.duration() > 0. {
                        self.load += entry.seconds() / e.duration() * e.load_secs();
                    }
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

/// Without green and red, which would read as success and failure.
const WORKER_COLOURS: [&str; 4] = ["cal-blue", "cal-purple", "cal-teal", "cal-orange"];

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

/// One repository's or machine's part of the displayed time.
struct Share<'a> {
    label: &'a str,
    title: &'a str,
    colour: &'static str,
    totals: Totals,
}

/// How the displayed time divides, which is also the legend of the colours.
fn shares<'a>(shares: impl Iterator<Item = Share<'a>>, total: f64) -> El<()> {
    let seconds = |share: &Share<'_>| share.totals.actual + share.totals.load;
    let mut segments: Vec<_> = shares.filter(|share| seconds(share) > 0.).collect();
    segments.sort_by(|a, b| seconds(b).total_cmp(&seconds(a)));
    html::div()
        .class("cal-repos")
        .key("repos")
        .children(segments.into_iter().map(|share| {
            let seconds = seconds(&share);
            let t = share.totals;
            html::div()
                .class(format!("cal-share {}", share.colour))
                .basis(seconds / total)
                .title(format!("{} · {}", share.title, t.summary()))
                .child(html::div().text(share.label))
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

/// How the entries of a column are placed and named.
struct Placement<'a> {
    scale: Scale,
    /// Most entries side by side.
    limit: usize,
    /// Each machine has a column of its own.
    split: bool,
    names: Option<&'a Repositories<'a>>,
}

impl Entry {
    /// `multi` names the machine too.
    fn summary(&self, multi: bool) -> String {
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
        if let Some(worker) = self.source.worker.as_deref().filter(|_| multi) {
            line.push_str(match self.source.kind {
                Kind::Plan { prefers: true, .. } => " · prefers ",
                _ => " · ",
            });
            line.push_str(worker);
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
            Kind::Run { id, segment, .. } => {
                title.push_str(&format!("\n{id} · Segment {segment}"));
            }
        }
        title
    }
}

impl Calendar {
    /// Grid height and ruler spacing are the only variable CSS lengths.
    pub(in crate::cli::tern) fn dimensions(&self, cols: u32) -> (Option<u32>, u32, u32) {
        let scale = self.scale(cols);
        (
            (self.zoom(cols) != Zoom::Fit).then_some(scale.height),
            scale.tick,
            self.prefs.window().minutes(),
        )
    }

    fn colour(&self, entry: &Entry) -> &'static str {
        match self.prefs.colour {
            Colour::Repo => return self.palette.colour(&entry.source.repo),
            Colour::Worker => return self.worker_colour(entry.source.worker.as_deref()),
            Colour::Status => (),
        }
        match entry.source.kind {
            Kind::Plan { .. } => "cal-purple",
            Kind::Run { status, .. } => match status_tone(status) {
                Tone::Success => "cal-green",
                Tone::Error => "cal-red",
                Tone::Warning => "cal-orange",
                Tone::Info => "cal-blue",
                Tone::Pending => "cal-purple",
                _ => "cal-muted",
            },
        }
    }

    fn worker_colour(&self, worker: Option<&str>) -> &'static str {
        worker
            .and_then(|worker| self.worker_order.iter().position(|seen| seen == worker))
            .map_or("cal-muted", |i| WORKER_COLOURS[i % WORKER_COLOURS.len()])
    }

    pub(in crate::cli::tern::upcoming) fn toolbar(&self, cols: u32) -> ui::Row<()> {
        let period = if self.agenda.is_some() {
            Period::Day
        } else {
            self.period(cols)
        };
        let (prev, next, unit, step) = match period {
            Period::Day => ("cal-prev-day", "cal-next-day", "day", 1),
            Period::Three => ("cal-prev-three", "cal-next-three", "three days", 3),
            Period::Week => ("cal-prev-week", "cal-next-week", "week", 7),
        };
        let mut row = layout::toolbar()
            .key("calendar-controls")
            .child(button("Today", "cal-today").title("Return to today (g)"))
            .child(
                layout::toolbar()
                    .gap("xs")
                    .child(
                        button("", prev)
                            .icon(Icon::ArrowLeft)
                            .disabled(self.shifted_date(-step).is_none())
                            .aria(format!("Previous {unit}")),
                    )
                    .child(
                        ui::date()
                            .key("cal-date")
                            .role("calendar-jump")
                            .aria("Jump to date")
                            .title("Jump to date")
                            .value(self.date().to_string())
                            .today(self.now.with_timezone(&Local).date_naive().to_string())
                            .min(FIRST_DATE.to_string())
                            .max(LAST_DATE.to_string()),
                    )
                    .child(
                        button("", next)
                            .icon(Icon::ArrowRight)
                            .disabled(self.shifted_date(step).is_none())
                            .aria(format!("Next {unit}")),
                    ),
            );
        if period != Period::Day {
            let first = self.first();
            let last = first + TimeDelta::days(self.range(cols).len() as i64 - 1);
            row = row.child(
                ui::text(if first.month() == last.month() {
                    format!("{}–{}", first.format("%b %-d"), last.day())
                } else {
                    format!("{}–{}", first.format("%b %-d"), last.format("%b %-d"))
                })
                .tone(Tone::Muted),
            );
        }
        if let Some(agenda) = &self.agenda {
            if agenda
                .drill
                .as_ref()
                .is_some_and(|d| d.group_position.is_some())
            {
                row = row.child(button("Back to group", "cal-back").title("Back to group (Esc)"));
            }
            if agenda.ids().is_some() {
                row = row.child(button("Whole day", "cal-whole-day"));
            }
        } else {
            if self.can_switch_period(cols) {
                let choices = [("week", "Week"), ("three", "3 Days"), ("day", "Day")];
                row = row.child(
                    layout::segments(
                        "calendar-span",
                        period.key(),
                        choices.into_iter().skip(usize::from(cols < WEEK_COLS)),
                    )
                    .aria("Calendar range"),
                );
            }
            let zoom = self.zoom(cols);
            row = row
                .child(
                    button("", "cal-zoom-out")
                        .icon(Icon::Minus)
                        .disabled(!zoom.can_step(false))
                        .aria("Zoom out")
                        .title("Zoom out (-)"),
                )
                .child(
                    ui::select()
                        .key("cal-zoom")
                        .aria("Calendar zoom")
                        .value(zoom.label())
                        .options(
                            Zoom::ALL
                                .into_iter()
                                .map(|z| SelectOption::from(z.label()))
                                .collect::<Vec<_>>(),
                        ),
                )
                .child(
                    button("", "cal-zoom-in")
                        .icon(Icon::Plus)
                        .disabled(!zoom.can_step(true))
                        .aria("Zoom in")
                        .title("Zoom in (+)"),
                );
            if zoom != Zoom::Fit {
                row = row.child(
                    button("Fit day", "cal-fit").title("Fit the displayed hours without scrolling"),
                );
            }
        }
        row.child(
            button(
                if self.agenda.is_some() {
                    "Grid"
                } else {
                    "Agenda"
                },
                "cal-agenda",
            )
            .title("Toggle the selected day's agenda (Space)"),
        )
    }

    pub(in crate::cli::tern::upcoming) fn view(
        &self,
        page: ui::Col<()>,
        cols: u32,
        now: DateTime<Utc>,
    ) -> ui::Col<()> {
        let index = self.index();
        let range = self.range(cols);
        let days = &self.days[range.clone()];
        let shown = days.iter().map(|d| d.visible.len()).sum();
        let ids = self.agenda.as_ref().and_then(Agenda::ids);
        let entries = days
            .iter()
            .flat_map(|day| &day.entries)
            .filter(|entry| ids.is_none_or(|ids| ids.contains(&entry.id)));
        let count = if ids.is_some() {
            entries.clone().count()
        } else {
            days.iter().map(|d| d.entries.len()).sum()
        };
        let (controls, names) =
            self.prefs
                .facets
                .controls(layout::toolbar(), entries, &self.filters, self.multi());
        let controls = self.options(controls);
        let chips = self.chips(&names);
        let placeholder = if self.multi() {
            "Search task, repository, machine or status"
        } else {
            "Search task, repository or status"
        };
        let mut page = page;
        if let Some(error) = &self.save_error {
            page = page.child(ui::text(error.as_str()).tone(Tone::Warning));
        }
        if let Some(agenda) = &self.agenda {
            let page = self.filters.toolbar(
                page.child(self.agenda_summary(agenda)),
                placeholder,
                shown,
                count,
                Some(controls),
                chips,
            );
            return self.agenda_view(page, &names);
        }
        let today = now.with_timezone(&Local);
        let first = self.first();
        let mut totals = Totals::default();
        let mut repos = BTreeMap::<&Path, Totals>::new();
        let mut workers = BTreeMap::<Option<&str>, Totals>::new();
        let split = self.worker_lanes(cols);
        let mut head = html::div().key("dates").class("cal-cols cal-dates").child(
            html::div()
                .class("cal-local")
                .text("Local")
                .title(today.format("%Z %:z").to_string()),
        );
        for i in range.clone() {
            let date = first + TimeDelta::days(i as i64);
            let mut day = Totals::default();
            let mut counts = Counts::default();
            let mut by_worker = BTreeMap::<Option<&str>, f64>::new();
            for entry in self.days[i].matching() {
                day.add(entry);
                counts.add(entry);
                repos.entry(&entry.source.repo).or_default().add(entry);
                if self.multi() {
                    let worker = entry.source.worker.as_deref();
                    workers.entry(worker).or_default().add(entry);
                    if matches!(entry.source.kind, Kind::Run { .. }) {
                        *by_worker.entry(worker).or_default() += entry.seconds();
                    }
                }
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
            let count_buttons = Subset::ALL.into_iter().filter_map(|kind| {
                let count = counts.get(kind);
                (count > 0).then(|| kind.count_button(count, date))
            });
            let date_label = date.format("%A, %B %-d, %Y");
            let mut title = format!("{date_label} · {}", day.summary());
            for (worker, seconds) in &by_worker {
                title.push_str(&format!(
                    "\n{} · {} actual",
                    worker.unwrap_or(NO_WORKER),
                    span(*seconds)
                ));
            }
            let mut cell = html::div()
                .class(class)
                .key(format!("date{i}"))
                .child(
                    html::button("")
                        .class("cal-date-pick")
                        .key(format!("cal-day-{i}"))
                        .on_click(())
                        .aria(format!("Select {date_label}"))
                        .title(title)
                        .child(html::strong(date.format("%a %-d").to_string()))
                        .child(html::span(span(day.actual)).class("cal-date-actual")),
                )
                .child(html::div().class("cal-counts").children(count_buttons));
            if !split.is_empty() {
                cell = cell.child(html::div().class("cal-heads").children(split.iter().map(
                    |&worker| {
                        let actual = by_worker.get(&worker).copied().unwrap_or_default();
                        html::div()
                            .class(format!("cal-head {}", self.worker_colour(worker)))
                            .text(format!(
                                "{} · {}",
                                worker.unwrap_or(NO_WORKER),
                                span(actual)
                            ))
                    },
                )));
            }
            head = head.child(cell);
        }
        let summary = ui::text(totals.summary())
            .tone(Tone::Muted)
            .title("Matching slots in the displayed hours · expected load including preparation");
        let mut page = self.filters.toolbar(
            page.child(summary),
            placeholder,
            shown,
            count,
            Some(controls),
            chips,
        );
        let total = totals.actual + totals.load;
        let show_repo = repos.len() > 1;
        if total > 0. {
            if self.prefs.colour == Colour::Worker && self.multi() {
                page = page.child(shares(
                    workers.into_iter().map(|(worker, totals)| {
                        let label = worker.unwrap_or(NO_WORKER);
                        Share {
                            label,
                            title: label,
                            colour: self.worker_colour(worker),
                            totals,
                        }
                    }),
                    total,
                ));
            } else if show_repo {
                page = page.child(shares(
                    repos.into_iter().map(|(repo, totals)| {
                        let title = repo.to_str().unwrap_or_default();
                        Share {
                            label: names.label(title),
                            title,
                            colour: self.palette.colour(repo),
                            totals,
                        }
                    }),
                    total,
                ));
            }
        }
        let selection = match self.selected() {
            Some(entry) => {
                let summary = entry.summary(self.multi());
                let title = entry.title(&summary);
                html::button(summary)
                    .class(format!("cal-selected {}", self.colour(entry)))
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
        let window = self.prefs.window();
        let scale = self.scale(cols);
        let mut axis = html::div().class("cal-axis").key("axis");
        for tick in 0..window.minutes().div_ceil(scale.tick) {
            let minute = window.from + tick * scale.tick;
            let portion =
                f64::from(scale.tick.min(window.until - minute)) / f64::from(window.minutes());
            axis = axis.child(
                html::button(format!("{:02}:{:02}", minute / 60, minute % 60))
                    .basis(portion)
                    .shrink(0.)
                    .key(format!("t{tick}"))
                    .title("Zoom in here · Shift-click to zoom out")
                    .actions(Actions::new().click(format!("calendar-time:{minute}"))),
            );
        }
        let mut grid = html::div()
            .key("grid")
            .class("cal-cols cal-grid")
            .child(axis);
        // Reserve the gutter, then a readable width per label. Tern's cell
        // size is in device pixels, not the logical pixels used by the grid.
        let columns = days.len() * split.len().max(1);
        let width = cols.saturating_sub(GUTTER_COLS) as usize / columns;
        let placement = Placement {
            scale,
            limit: (width / LANE_COLS).clamp(1, 6),
            split: !split.is_empty(),
            names: show_repo.then_some(&names),
        };
        let now_minute = f64::from(today.num_seconds_from_midnight()) / 60.;
        let now_fraction = (now_minute - f64::from(window.from)) / f64::from(window.minutes());
        for i in range {
            let date = first + TimeDelta::days(i as i64);
            let mut day = self
                .column(&self.days[i], &split, &placement)
                .key(format!("day{i}"));
            if date == today.date_naive() && (0.0..1.0).contains(&now_fraction) {
                day = day.child(
                    html::div()
                        .class("cal-now")
                        .key("now")
                        .child(spacer(now_fraction))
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
                .class(match self.period(cols) {
                    Period::Day => "cal-frame cal-day",
                    Period::Three => "cal-frame cal-three",
                    Period::Week => "cal-frame",
                })
                .grow(1.)
                .shrink(1.)
                .child(selection)
                .child(head)
                .child(html::div().class("cal-scroll").key("scroll").child(grid)),
        )
    }

    fn column(&self, day: &Day, split: &[Option<&str>], placement: &Placement<'_>) -> El<()> {
        if split.is_empty() {
            return self.lay_out(
                html::div().class("cal-column"),
                day.rows(&day.visible),
                placement,
            );
        }
        html::div()
            .class("cal-column cal-split")
            .children(split.iter().map(|&worker| {
                let visible = day.of_worker(worker);
                self.lay_out(
                    html::div().class("cal-worker"),
                    day.rows(&visible),
                    placement,
                )
            }))
    }

    fn lay_out(&self, mut column: El<()>, rows: Rows<'_>, placement: &Placement<'_>) -> El<()> {
        let mut cursor = 0.;
        let selected = (0..rows.visible.len()).find(|&i| rows.at(i).id == self.filters.selected);
        for band in rows.bands(placement.scale, placement.limit) {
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
                    lane = lane.child(
                        self.card(rows, &block, active, placement)
                            .basis(fraction)
                            .shrink(0.),
                    );
                    y = block.bottom;
                }
                row = row.child(lane);
            }
            cursor = band.bottom;
            column = column.child(row);
        }
        column
    }

    /// The machines of a group in the calendar's order, with their entries.
    fn mix<'a>(&self, rows: Rows<'a>, block: &Block) -> Vec<(Option<&'a str>, usize)> {
        let mut mix = BTreeMap::<Option<&str>, usize>::new();
        for index in block.rows.clone() {
            *mix.entry(rows.at(index).source.worker.as_deref())
                .or_default() += 1;
        }
        let mut mix: Vec<_> = mix.into_iter().collect();
        mix.sort_by_key(|(worker, _)| self.lane_order(*worker));
        mix
    }

    fn card(
        &self,
        rows: Rows<'_>,
        block: &Block,
        selected: bool,
        placement: &Placement<'_>,
    ) -> El<()> {
        let scale = placement.scale;
        let entry = rows.at(block.rows.start);
        let active = if selected { " cal-active" } else { "" };
        if block.rows.len() > 1 {
            let count = block.rows.len();
            let mut failed = 0;
            let mut warning = 0;
            for index in block.rows.clone() {
                match rows.at(index).subset() {
                    Some(Subset::Failures) => failed += 1,
                    Some(Subset::Warnings) => warning += 1,
                    _ => (),
                }
            }
            let time = entry.slice.start.with_timezone(&Local).format("%H:%M");
            let mix = if self.multi() {
                self.mix(rows, block)
            } else {
                Vec::new()
            };
            let mut title =
                format!("{time} · {count} entries · {failed} failed · {warning} warnings");
            for (worker, count) in &mix {
                title.push_str(&format!(" · {} {count}", worker.unwrap_or(NO_WORKER)));
            }
            title.push_str(" · Open group");
            let (class, label) = match (failed, warning) {
                (0, 0) => ("", format!("{time} · {count} entries")),
                (0, _) => (" cal-warning", format!("{warning} warn · {count} entries")),
                (_, 0) => (" cal-failed", format!("{failed} fail · {count} entries")),
                _ => (
                    " cal-failed",
                    format!("{failed} fail · {warning} warn · {count} entries"),
                ),
            };
            let act = if placement.split {
                "calendar-lane"
            } else {
                "calendar-more"
            };
            let mut card = html::button("")
                .class(format!("cal-card cal-cluster{active}{class}"))
                .child(html::strong(label))
                .aria(&title)
                .title(title)
                .actions(Actions::new().click(format!("{act}:{count}:{}", entry.id)));
            // A column of its own already names the machine, and only the
            // worker colours have a legend for this strip.
            if !placement.split && self.prefs.colour == Colour::Worker && !mix.is_empty() {
                card = card.child(html::div().class("cal-mix").children(mix.iter().map(
                    |&(worker, part)| {
                        html::div()
                            .class(format!("cal-part {}", self.worker_colour(worker)))
                            .basis(part as f64 / count as f64)
                    },
                )));
            }
            return card;
        }
        let source = &entry.source;
        let dashed = matches!(source.kind, Kind::Plan { .. })
            || self.prefs.colour == Colour::Status
                && matches!(
                    source.kind,
                    Kind::Run {
                        status: RunStatus::Queued,
                        ..
                    }
                );
        let style = if dashed { "cal-dashed" } else { "cal-run" };
        let pixels = (entry.slice.bottom - entry.slice.top) * f64::from(scale.height);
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
        let summary = entry.summary(self.multi());
        let mut card = html::button("")
            .actions(Actions::new().click(format!("calendar-open:{}", entry.id)))
            .title(entry.title(&summary))
            .aria(summary);
        let colour = self.colour(entry);
        if pixels < f64::from(LABEL_PX) {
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
        if let Some(names) = placement.names.filter(|_| pixels >= 54.) {
            card = card.child(html::span(
                names.label(source.repo.to_str().unwrap_or_default()),
            ));
        }
        if pixels >= 37. {
            card = card.child(html::span(entry.duration()).class("cal-duration"));
        }
        card
    }

    fn agenda_summary(&self, agenda: &Agenda) -> ui::Row<()> {
        let day = self.day();
        let shown = day.visible.len();
        if let Some(drill) = &agenda.drill {
            let title = if drill.group_position.is_some() {
                format!("{} · Selected group", drill.kind.title())
            } else {
                drill.kind.title().into()
            };
            let scope = if drill.kind == Subset::Due {
                "occurrences"
            } else {
                "calendar slices"
            };
            return layout::toolbar().child(
                ui::text(format!("{title} · {shown} of {} {scope}", drill.ids.len()))
                    .tone(if drill.kind == Subset::Failures {
                        Tone::Error
                    } else {
                        Tone::Muted
                    })
                    .title("Entries behind the count in the displayed local-time window"),
            );
        }
        if let Some(ids) = &agenda.group {
            let mut summary = layout::toolbar().child(
                ui::text(format!("Selected group · {shown} of {} entries", ids.len()))
                    .tone(Tone::Muted),
            );
            let failed = day
                .matching()
                .filter(|e| e.subset() == Some(Subset::Failures))
                .count();
            if failed > 0 {
                summary = summary.child(
                    ui::button(format!("Failure history · {failed}"))
                        .key("cal-group-failures")
                        .on_click(())
                        .tone(Tone::Error)
                        .title("Show only failed and timed-out slices from this group"),
                );
            }
            return summary;
        }
        layout::toolbar().child(ui::text("Day agenda").tone(Tone::Muted))
    }

    fn agenda_view(&self, mut page: ui::Col<()>, names: &Repositories<'_>) -> ui::Col<()> {
        let day = self.day();
        let count = day.visible.len();
        if count == 0 {
            return page.child(
                if self.has_filters()
                    || !self.filters.text().is_empty()
                    || self.agenda.as_ref().and_then(Agenda::ids).is_some()
                {
                    layout::no_matches("No matching entries").frame(true)
                } else {
                    layout::empty("No entries on this day", Icon::History, "").frame(true)
                },
            );
        }
        let first = day.position(&self.filters.selected).unwrap_or(0) / PAGE * PAGE;
        let end = (first + PAGE).min(count);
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
            let time = TextCell::new(
                e.slice
                    .start
                    .with_timezone(&Local)
                    .format("%H:%M:%S %:z")
                    .to_string(),
            )
            .title(format!(
                "Calendar slice: {} – {}",
                local_time_tz(e.slice.start),
                local_time_tz(e.slice.end),
            ));
            let mut status = TextCell::new(e.source.label());
            if matches!(e.source.kind, Kind::Plan { .. }) {
                status = status.dot(Tone::Pending);
            }
            let mut row = TableRow::new(&e.id)
                .cell("time", time)
                .cell("task", e.source.task.as_str())
                .cell("duration", e.duration())
                .cell(
                    "repo",
                    TextCell::new(names.label(e.source.repo.to_str().unwrap_or_default()))
                        .title(e.source.repo.display().to_string()),
                );
            if self.multi() {
                let worker = e.source.worker_label();
                row = row.cell(
                    "worker",
                    match e.source.kind {
                        Kind::Plan { prefers: true, .. } => {
                            TextCell::new(format!("{worker} (preferred)"))
                                .title("The machine is chosen when the run starts.")
                        }
                        _ => TextCell::new(worker),
                    },
                );
            }
            if let Kind::Run {
                id,
                segment,
                status: run_status,
                ..
            } = &e.source.kind
            {
                status = status.dot(status_tone(*run_status));
                row = row.cell(
                    "segment",
                    TextCell::new(segment.to_string()).title(format!(
                        "{id} · Segment {segment}\nStarted {}",
                        local_time_tz(e.at)
                    )),
                );
            }
            row.cell("status", status)
        });
        let mut table = ui::table()
            .key("calendar-agenda")
            .selectable(true)
            .selected(&self.filters.selected)
            .col(Column::new("time", "Slice start").priority(5.))
            .col(Column::new("task", "Task").grow(1.).priority(6.))
            .col(Column::new("status", "Status").priority(4.));
        if self.multi() {
            table = table.col(Column::new("worker", "Machine").priority(3.5));
        }
        let table = table
            .col(Column::new("segment", "Segment").priority(3.))
            .col(Column::new("duration", "Duration").priority(2.))
            .col(Column::new("repo", "Repository").priority(1.))
            .rows(rows.collect::<Vec<_>>());
        page.child(self.filters.table(table))
    }
}
