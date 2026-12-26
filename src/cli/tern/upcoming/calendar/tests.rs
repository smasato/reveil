use super::*;
use tern_sdk::{View, ui};

fn monday() -> Week {
    Week::new(NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(), &Utc)
}

fn source(estimate: Option<Estimate>) -> Rc<Source> {
    Rc::new(Source {
        task: "check".into(),
        repo: "/repo".into(),
        worker: None,
        kind: Kind::Plan {
            origin: Origin::Regular,
            reason: None,
            estimate,
            prefers: false,
        },
    })
}

#[test]
fn concurrent_runs_share_width_only_while_they_overlap() {
    let week = monday();
    let mut calendar = Calendar::default();
    let plan = source(None);
    for (from, until) in [(0, 90), (30, 60), (60, 90), (90, 150)] {
        calendar.push(
            &week,
            &plan,
            week.start + TimeDelta::minutes(from),
            week.start + TimeDelta::minutes(until),
        );
    }
    calendar.refilter(false);
    let bands = calendar.days[0]
        .rows(&calendar.days[0].visible)
        .bands(calendar.scale(160), 3);
    assert_eq!(bands.len(), 2);
    assert_eq!(bands[0].lanes.len(), 2);
    assert_eq!(bands[0].lanes[1][0].rows, 1..2);
    assert_eq!(bands[0].lanes[1][1].rows, 2..3);
    assert_eq!(bands[1].lanes.len(), 1);
    assert_eq!(bands[0].bottom, bands[1].top);
}

#[test]
fn dense_markers_open_only_the_group_and_keep_day_pagination_separate() {
    let week = monday();
    let mut calendar = Calendar {
        focus: Some(week.first),
        ..Default::default()
    };
    let plan = source(None);
    for minute in 0..360 {
        let at = week.start + TimeDelta::minutes(minute);
        calendar.push(&week, &plan, at, at);
    }
    calendar.refilter(false);
    let day = calendar.day();
    let groups = |day: &Day, scale| {
        day.rows(&day.visible)
            .bands(scale, 3)
            .into_iter()
            .flat_map(|band| band.lanes.into_iter().flatten())
            .map(|block| block.rows)
            .collect::<Vec<_>>()
    };
    let mut compact = groups(day, calendar.scale(160));
    compact.sort_unstable_by_key(|rows| rows.start);
    assert_eq!(compact.len(), 24);
    assert_eq!(compact[0], 0..15);
    assert!(compact.iter().cloned().flatten().eq(0..360));
    assert!(
        day.matching()
            .all(|e| e.seconds() == 0. && e.duration() == "No estimate")
    );
    let id = day.at(300).id.clone();
    calendar.filters.selected = day.at(301).id.clone();
    calendar.key(&Key::named("+"));
    assert!(groups(calendar.day(), calendar.scale(160)).len() > compact.len());
    let more = Event::Action(tern_sdk::wire::Action {
        act: format!("calendar-more:10:{id}"),
        ..Default::default()
    });
    assert_eq!(calendar.event(&more), Effect::Redraw);
    let view = calendar.view(ui::col(), 160, week.start);
    assert!(
        View::new()
            .main(view)
            .plain(160)
            .contains("Selected group · 10 of 10 entries")
    );
    assert_eq!(
        calendar.task_row(&calendar.filters.selected),
        Some(("check", Some(week.start + TimeDelta::minutes(301))))
    );
    calendar.key(&Key::named("page_down"));
    assert_eq!(
        calendar.selected().unwrap().at,
        week.start + TimeDelta::minutes(309)
    );
    calendar.key(&Key::named("escape"));
    calendar.key(&Key::named("space"));
    let view = calendar.view(ui::col(), 160, week.start);
    assert!(View::new().main(view).plain(160).contains("241–320 of 360"));
    calendar.key(&Key::named("page_down"));
    assert_eq!(
        calendar.selected().unwrap().at,
        week.start + TimeDelta::minutes(359)
    );
    calendar.key(&Key::named("escape"));
    assert!(!calendar.in_agenda());
}

#[test]
fn a_zero_launch_rate_is_a_known_zero_not_a_missing_estimate() {
    let week = monday();
    let mut calendar = Calendar {
        focus: Some(week.first),
        ..Default::default()
    };
    let skipped = source(Some(Estimate {
        occurrences: 5,
        launched: 0,
        rate: 0.,
        run_secs: 0.,
        ..Default::default()
    }));
    calendar.push(&week, &skipped, week.start, week.start);
    calendar.refilter(false);
    calendar.move_by(0);
    assert_eq!(calendar.selected().unwrap().duration(), "No launches");
    let view = calendar.view(ui::col(), 160, week.start);
    assert!(View::new().main(view).plain(160).contains("0s est. load"));
}

#[test]
fn a_plan_carrying_into_monday_keeps_its_original_time_and_prorates_expected_load() {
    let week = monday();
    let config = crate::config::parse(
        r#"
[tasks.check]
repo = "/tmp"
base_branch = "main"
enabled = true
timezone = "UTC"
prompt = "Check"
dtstart = "2026-12-06T23:30:00"
rrule = "FREQ=DAILY;COUNT=1"
"#,
    )
    .unwrap();
    let mut calendar = Calendar {
        focus: Some(week.first),
        now: week.start - TimeDelta::hours(1),
        ..Default::default()
    };
    let estimate = Estimate {
        occurrences: 4,
        launched: 1,
        rate: 0.25,
        run_secs: 3600.,
        ..Default::default()
    };
    calendar
        .add_plans(&week, &config.tasks["check"], None, Some(estimate))
        .unwrap();
    calendar.refilter(false);
    calendar.move_by(0);
    let entry = calendar.selected().unwrap();
    assert_eq!(entry.slice.start, week.start);
    assert_eq!(entry.seconds(), 1800.);
    assert_eq!(
        calendar.task_row(&entry.id),
        Some(("check", Some(week.start - TimeDelta::minutes(30))))
    );
    let view = calendar.view(ui::col(), 160, week.start);
    assert!(View::new().main(view).plain(160).contains("8m est. load"));
}

#[test]
fn live_time_stops_at_now_and_skips_contribute_no_slot_time() {
    let week = monday();
    let now = week.start + TimeDelta::minutes(35);
    let mut calendar = Calendar {
        focus: Some(week.first),
        now,
        ..Default::default()
    };
    for (id, status, end) in [
        ("live", RunStatus::Working, None),
        ("skip", RunStatus::Skipped, Some(week.start)),
    ] {
        calendar.add_run(
            &week,
            CalendarRun {
                id: id.into(),
                task: "check".into(),
                repo: "/tmp".into(),
                status,
                segment: 0,
                worker: None,
                start: week.start,
                end,
            },
        );
    }
    calendar.refilter(false);
    assert_eq!(calendar.day().at(0).slice.end, now);
    assert_eq!(calendar.day().at(1).slice.end, week.start);
    assert_eq!(calendar.run_row(&calendar.day().at(1).id), Some("skip"));
    let view = calendar.view(ui::col(), 80, now);
    assert!(View::new().main(view).plain(80).contains("35m actual"));
}

/// Two machines on one Monday: this one, `mini`, and `studio`.
fn two_machines() -> (Week, Calendar) {
    let week = monday();
    let mut calendar = Calendar {
        focus: Some(week.first),
        now: week.end,
        own: Some("mini".into()),
        ..Default::default()
    };
    calendar.add_worker("mini");
    for (id, worker, status) in [
        ("a", Some("mini"), RunStatus::Success),
        ("b", Some("studio"), RunStatus::Success),
        ("c", Some("mini"), RunStatus::Success),
        ("d", Some("studio"), RunStatus::Failed),
        ("old", None, RunStatus::Success),
        ("skip", None, RunStatus::Skipped),
    ] {
        calendar.add_run(
            &week,
            CalendarRun {
                id: id.into(),
                task: format!("task-{id}"),
                repo: "/tmp".into(),
                status,
                segment: 0,
                worker: worker.map(str::to_owned),
                start: week.start,
                end: Some(if status == RunStatus::Skipped {
                    week.start
                } else {
                    week.start + TimeDelta::minutes(10)
                }),
            },
        );
    }
    calendar.refilter(false);
    (week, calendar)
}

#[test]
fn each_machine_gets_a_column_where_there_is_room() {
    let (week, mut calendar) = two_machines();
    assert!(calendar.worker_lanes(200).is_empty(), "a week stays whole");
    calendar.prefs.period = Period::Day;
    assert_eq!(
        calendar.worker_lanes(120),
        [Some("mini"), Some("studio"), None]
    );
    assert!(calendar.worker_lanes(40).is_empty());
    calendar.prefs.period = Period::Three;
    assert!(calendar.worker_lanes(100).is_empty());
    assert_eq!(calendar.worker_lanes(130).len(), 3);
    calendar.prefs.period = Period::Day;
    let text = View::new()
        .main(calendar.view(ui::col(), 120, week.end))
        .plain(120);
    for head in ["mini · 20m", "studio · 20m", "Not recorded · 10m"] {
        assert!(text.contains(head), "{head}: {text}");
    }

    // The entries of the other machines between the two do not join the group.
    let day = calendar.day();
    let first = day.of_worker(Some("studio"))[0];
    let id = day.entries[first].id.clone();
    assert_eq!(
        calendar.event(&click(&format!("calendar-lane:3:{id}"))),
        Effect::None
    );
    assert_eq!(
        calendar.event(&click(&format!("calendar-lane:2:{id}"))),
        Effect::Redraw
    );
    let shown: Vec<_> = calendar
        .day()
        .matching()
        .map(|entry| entry.source.task.as_str())
        .collect();
    assert_eq!(shown, ["task-b", "task-d"]);
}

#[test]
fn the_worker_filter_covers_unrecorded_runs_and_counts_skips_where_they_were_decided() {
    let (week, mut calendar) = two_machines();
    let shown = |calendar: &Calendar| -> Vec<String> {
        calendar
            .day()
            .matching()
            .map(|entry| entry.source.task.clone())
            .collect()
    };
    calendar.event(&change("cal-worker", "mini"));
    assert_eq!(shown(&calendar), ["task-a", "task-c", "task-skip"]);
    calendar.event(&change("cal-worker", "-"));
    assert_eq!(shown(&calendar), ["task-old"]);
    let text = View::new()
        .main(calendar.view(ui::col(), 160, week.end))
        .plain(160);
    assert!(text.contains("Machine: Not recorded"), "{text}");
    assert!(calendar.has_filters());
    calendar.event(&button_click("cal-chip-worker"));
    assert!(!calendar.has_filters());
    assert_eq!(shown(&calendar).len(), 6);
}

#[test]
fn a_plan_names_the_machine_it_prefers_without_promising_it() {
    let week = monday();
    let config = crate::config::parse(
        r#"
[settings]
worker_id = "mini"
[tasks.lent]
repo = "/tmp"
base_branch = "main"
enabled = true
timezone = "UTC"
prompt = "Check"
dtstart = "2026-12-07T01:00:00"
rrule = "FREQ=DAILY;COUNT=1"
workers = ["studio"]
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(None, Some(dir.path().join("state"))).unwrap();
    let mut calendar = Calendar {
        focus: Some(week.first),
        ..Default::default()
    };
    calendar.reload(
        &paths,
        &config,
        &BTreeMap::new(),
        &Estimates::default(),
        week.start - TimeDelta::days(1),
    );
    calendar.move_by(0);
    let text = View::new()
        .main(calendar.view(ui::col(), 160, week.start))
        .plain(160);
    assert!(text.contains(" · prefers studio"), "{text}");
}

#[test]
fn a_view_saved_before_worker_colours_keeps_its_colour() {
    for (saved, colour) in [
        (serde_json::json!({"by_status": true}), Colour::Status),
        (serde_json::json!({"by_status": false}), Colour::Repo),
        (serde_json::json!({"colour": "worker"}), Colour::Worker),
    ] {
        let mut calendar = Calendar::default();
        calendar.apply_view_settings(&saved).unwrap();
        assert_eq!(calendar.prefs.colour, colour);
    }
}

fn change(key: &str, value: &str) -> Event {
    Event::Change(tern_sdk::wire::Change {
        id: format!("main.filters.{key}"),
        value: value.into(),
        ..Default::default()
    })
}

fn click(act: &str) -> Event {
    Event::Action(tern_sdk::wire::Action {
        act: act.into(),
        ..Default::default()
    })
}

fn button_click(key: &str) -> Event {
    Event::Action(tern_sdk::wire::Action {
        id: format!("main.calendar.{key}"),
        act: "click".into(),
        ..Default::default()
    })
}

#[test]
fn date_picker_jumps_across_years_and_bounds_both_pointer_and_key_navigation() {
    let week = monday();
    let today = week.start.with_timezone(&Local).date_naive();
    let mut calendar = Calendar {
        now: week.start,
        ..Default::default()
    };
    let leap_day = NaiveDate::from_ymd_opt(2040, 2, 29).unwrap();
    assert_eq!(
        calendar.event(&change("cal-date", "2040-02-29")),
        Effect::Reload
    );
    assert_eq!(calendar.date(), leap_day);
    for invalid in ["", "2041-02-29", "2040-04-31", "0000-12-31", "+10000-01-01"] {
        assert_eq!(calendar.event(&change("cal-date", invalid)), Effect::None);
        assert_eq!(calendar.date(), leap_day);
    }

    assert_eq!(
        calendar.event(&change("cal-date", "0001-01-01")),
        Effect::Reload
    );
    assert_eq!(calendar.event(&button_click("cal-prev-week")), Effect::None);
    assert_eq!(calendar.key(&Key::named("left")), Effect::None);
    assert_eq!(calendar.date(), FIRST_DATE);
    assert_eq!(
        calendar.event(&change("cal-date", "9999-12-31")),
        Effect::Reload
    );
    assert_eq!(calendar.event(&button_click("cal-next-week")), Effect::None);
    assert_eq!(calendar.key(&Key::named("right")), Effect::None);
    assert_eq!(
        calendar.first() + TimeDelta::days(calendar.range(160).len() as i64 - 1),
        LAST_DATE
    );
    assert_eq!(calendar.event(&button_click("cal-today")), Effect::Reload);
    assert_eq!(calendar.date(), today);
    assert_eq!(calendar.focus, None);
}

#[test]
fn day_counts_open_exact_clipped_segments_and_restore_the_grid_cursor() {
    let week = monday().during(9 * 60, 18 * 60);
    let mut calendar = Calendar {
        focus: Some(week.first),
        now: week.end,
        pinned_minute: Some(10 * 60),
        ..Default::default()
    };
    let hour = |h| week.start + TimeDelta::hours(h);
    for (id, segment, status, from, end, repo) in [
        ("resumed", 0, RunStatus::Failed, 17, 34, "/work/app"),
        ("before-hours", 0, RunStatus::Failed, 28, 32, "/work/app"),
        ("resumed", 1, RunStatus::TimedOut, 35, 36, "/work/app"),
        ("resumed", 2, RunStatus::Success, 37, 38, "/work/app"),
        ("another", 0, RunStatus::Failed, 38, 39, "/work/others"),
        ("skipped", 0, RunStatus::Skipped, 39, 39, "/work/app"),
    ] {
        calendar.add_run(
            &week,
            CalendarRun {
                id: id.into(),
                task: id.into(),
                repo: repo.into(),
                status,
                segment,
                worker: None,
                start: hour(from),
                end: Some(hour(end)),
            },
        );
    }
    calendar.push(&week, &source(None), hour(40), hour(40));
    calendar.event(&change("cal-repo", "/work/app"));
    calendar.move_by(0);
    let origin = calendar.filters.selected.clone();
    let target = week.first.succ_opt().unwrap();
    let click_count =
        |c: &mut Calendar, kind| c.event(&click(&format!("calendar-count:{kind}:{target}")));

    assert_eq!(click_count(&mut calendar, "fail"), Effect::Redraw);
    assert_eq!(calendar.date(), target);
    let text = View::new()
        .main(calendar.view(ui::col(), 160, week.end))
        .plain(160);
    assert!(text.contains("Failure history · 2 of 2 calendar slices"));
    assert!(text.contains("Segment"));
    assert!(
        calendar
            .day()
            .matching()
            .map(|e| (e.at, e.slice.start, e.slice.end))
            .eq([
                (hour(17), hour(33), hour(34)),
                (hour(35), hour(35), hour(36)),
            ])
    );

    // Clearing the repo facet cannot add a failure that wasn't behind the count.
    calendar.event(&change("cal-repo", ""));
    assert_eq!(calendar.day().visible.len(), 2);
    let resume = calendar.day().at(1);
    let expected_id = format!(
        "r:resumed:1:{}:{}",
        hour(35).timestamp_micros(),
        hour(35).timestamp_micros()
    );
    assert_eq!(resume.id, expected_id);
    let select = Event::Select(tern_sdk::wire::Select {
        id: "main.body.calendar-agenda".into(),
        item: expected_id.clone(),
        ..Default::default()
    });
    assert_eq!(calendar.event(&select), Effect::Open);
    assert_eq!(calendar.filters.selected, expected_id);
    assert_eq!(calendar.run_row(&expected_id), Some("resumed"));
    assert_eq!(calendar.key(&Key::named("escape")), Effect::Redraw);
    assert!(!calendar.in_agenda());
    assert_eq!(calendar.date(), week.first);
    assert_eq!(calendar.filters.selected, origin);
    assert_eq!(calendar.pinned_minute, Some(10 * 60));

    for (kind, run, task) in [
        ("ok", Some("resumed"), None),
        ("skip", Some("skipped"), None),
        ("due", None, Some(("check", Some(hour(40))))),
    ] {
        assert_eq!(click_count(&mut calendar, kind), Effect::Redraw);
        assert_eq!(calendar.day().visible.len(), 1);
        assert_eq!(calendar.run_row(&calendar.filters.selected), run);
        assert_eq!(calendar.task_row(&calendar.filters.selected), task);
        assert_eq!(calendar.key(&Key::named("escape")), Effect::Redraw);
    }
}

#[test]
fn group_alerts_and_slot_totals_follow_status_repo_search_and_agenda() {
    let week = monday();
    let mut calendar = Calendar {
        focus: Some(week.first),
        now: week.end,
        ..Default::default()
    };
    for (id, status, repo, minute) in [
        ("alpha", RunStatus::Failed, "/a", 0),
        ("beta", RunStatus::TimedOut, "/b", 0),
        ("check", RunStatus::Attention, "/a", 0),
        ("skip", RunStatus::Skipped, "/a", 0),
        ("ok", RunStatus::Success, "/a", 60),
        ("late", RunStatus::Failed, "/b", 120),
    ] {
        let start = week.start + TimeDelta::minutes(minute);
        calendar.add_run(
            &week,
            CalendarRun {
                id: id.into(),
                task: id.into(),
                repo: repo.into(),
                status,
                segment: 0,
                worker: None,
                start,
                end: Some(if status == RunStatus::Skipped {
                    start
                } else {
                    start + TimeDelta::minutes(10)
                }),
            },
        );
    }
    calendar.refilter(false);
    calendar.move_by(0);
    let text = |c: &Calendar| {
        View::new()
            .main(c.view(ui::col(), 160, week.end))
            .plain(160)
    };
    let all = text(&calendar);
    assert!(all.contains("2 fail · 1 warn · 4 entries"), "{all}");
    assert!(all.contains("1 ok"));
    assert!(all.contains("1 skip"));
    assert!(all.contains("50m actual"));

    let attention = calendar.day().at(2).id.clone();
    calendar.filters.selected = attention.clone();
    calendar.pinned_minute = Some(15);
    let first = calendar.day().at(0).id.clone();
    assert_eq!(
        calendar.event(&click(&format!("calendar-more:4:{first}"))),
        Effect::Redraw
    );
    assert!(text(&calendar).contains("Failure history · 2"));
    assert_eq!(
        calendar.event(&button_click("cal-group-failures")),
        Effect::Redraw
    );
    assert!(text(&calendar).contains("Failure history · Selected group · 2 of 2 calendar slices"));
    assert!(
        calendar
            .day()
            .matching()
            .map(|e| e.source.task.as_str())
            .eq(["alpha", "beta"])
    );
    assert_eq!(calendar.key(&Key::named("escape")), Effect::Redraw);
    assert_eq!(calendar.filters.selected, attention);
    assert!(text(&calendar).contains("Selected group · 4 of 4 entries"));
    assert_eq!(
        calendar.event(&button_click("cal-group-failures")),
        Effect::Redraw
    );
    assert_eq!(
        calendar.event(&button_click("cal-whole-day")),
        Effect::Redraw
    );
    assert_eq!(calendar.day().visible.len(), 6);
    assert_eq!(calendar.key(&Key::named("escape")), Effect::Redraw);
    assert_eq!(calendar.filters.selected, attention);
    assert_eq!(calendar.pinned_minute, Some(15));

    calendar.event(&change("cal-status", "failures"));
    calendar.move_by(0);
    assert!(text(&calendar).contains("30m actual"));
    calendar.event(&change("cal-repo", "/a"));
    calendar.move_by(0);
    assert_eq!(calendar.day().visible.len(), 1);
    assert_eq!(calendar.run_row(&calendar.filters.selected), Some("alpha"));
    assert!(text(&calendar).contains("10m actual"));
    calendar.key(&Key::named("space"));
    calendar.filters.key(&Key {
        text: Some("beta".into()),
        ..Key::named("paste")
    });
    calendar.move_by(0);
    assert!(text(&calendar).contains("No matching entries"));
    calendar.filters.clear();
    calendar.move_by(0);
    assert!(text(&calendar).contains("alpha"));
    assert!(!text(&calendar).contains("beta"));
    calendar.clear_filters();
    assert_eq!(calendar.day().visible.len(), 6);
    calendar.event(&change("cal-status", "hide-routine"));
    assert_eq!(calendar.day().visible.len(), 5);
    for status in ["skipped", "no_changes"] {
        calendar.event(&Event::Action(tern_sdk::wire::Action {
            id: format!("main.cal-chips.cal-chip-{status}"),
            act: "click".into(),
            ..Default::default()
        }));
        assert_eq!(calendar.day().visible.len(), 6);
    }
    assert!(!calendar.has_filters());
}

#[test]
fn time_axis_zoom_and_range_preferences_survive_a_restart_across_sunday() {
    use chrono::TimeZone;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(None, Some(dir.path().join("state"))).unwrap();
    let now = Local
        .with_ymd_and_hms(2026, 12, 13, 0, 0, 0)
        .unwrap()
        .to_utc();
    let config = crate::config::parse(&format!(
        r#"
[tasks.clock]
repo = "/tmp"
base_branch = "main"
enabled = true
timezone = "UTC"
prompt = "Check"
dtstart = "{}"
rrule = "FREQ=HOURLY"
"#,
        now.format("%Y-%m-%dT%H:%M:%S")
    ))
    .unwrap();
    let load = |c: &mut Calendar| {
        let errors = c.reload(
            &paths,
            &config,
            &BTreeMap::new(),
            &Estimates::default(),
            now,
        );
        assert!(errors.is_empty(), "{errors:?}");
        c.move_by(0);
    };
    let mut calendar = Calendar::default();
    load(&mut calendar);
    calendar.event(&change("cal-zoom", "300%"));
    assert_eq!(calendar.key(&Key::named("t")), Effect::Reload);
    load(&mut calendar);
    assert_eq!(calendar.range(160), 0..3);
    assert_eq!(
        calendar.first(),
        NaiveDate::from_ymd_opt(2026, 12, 13).unwrap()
    );
    assert_eq!(
        calendar.days[2].at(0).slice.date,
        NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()
    );
    assert_eq!(calendar.key(&Key::named("right")), Effect::Redraw);
    assert_eq!(calendar.index(), 1);
    let first = calendar.first();
    assert_eq!(calendar.shift(3), Effect::Reload);
    load(&mut calendar);
    assert_eq!(calendar.first(), first + TimeDelta::days(3));
    assert_eq!(calendar.index(), 1);
    calendar.event(&click("calendar-time:600"));
    calendar.event(&change("cal-zoom", "600%"));
    let (_, _, _, tick) = calendar.anchor(160).unwrap();
    assert_eq!((tick + 1) * calendar.scale(160).tick, 600);
    calendar.key(&Key::named("t"));
    load(&mut calendar);
    calendar.event(&change("cal-zoom", "Fit day"));
    assert_eq!(calendar.dimensions(160).0, None);
    assert_eq!(calendar.anchor(160), None);
    calendar.event(&change("cal-colour", "status"));
    calendar.event(&change("cal-status", "scheduled"));
    calendar.event(&change("cal-repo", "/tmp"));
    calendar.event(&change("cal-hours", "work"));
    load(&mut calendar);
    assert_eq!(calendar.day().visible.len(), 9);
    calendar.event(&change("cal-hours", "custom"));
    calendar.event(&change("cal-from-minute", "17"));
    calendar.event(&change("cal-until-hour", "08"));
    assert!(calendar.invalid_window.is_some());
    assert_eq!(calendar.prefs.window().until, 18 * 60);
    calendar.event(&change("cal-until-hour", "12"));
    assert!(calendar.invalid_window.is_none());
    let mut restored = Calendar::default();
    load(&mut restored);
    assert!(restored.prefs.colour == Colour::Status);
    assert_eq!(restored.prefs.facets, calendar.prefs.facets);
    assert!(restored.prefs.facets.active());
    assert_eq!(
        restored.prefs.window(),
        Window {
            from: 557,
            until: 720
        }
    );
    assert_eq!(restored.day().visible.len(), 2);
    assert_eq!(restored.zoom(160), Zoom::Fit);
    restored.key(&Key::named("0"));
    assert_eq!(restored.zoom(160), Zoom::Pct100);
    restored.key(&Key::named("t"));
    assert_eq!(restored.zoom(160), Zoom::Pct300);
    restored.key(&Key::named("t"));
    load(&mut restored);
    assert_eq!(restored.zoom(160), Zoom::Pct600);
    assert_eq!(restored.clear_filters(), Effect::Reload);
    load(&mut restored);
    assert!(!restored.has_filters());
    assert_eq!(restored.prefs.window().minutes(), 1440);
    assert!(restored.day().visible.len() >= 23);
}

#[test]
fn named_calendar_preferences_apply_atomically_and_win_over_a_fresh_disk_load() {
    let week = monday();
    let mut saved = Calendar::default();
    saved.event(&change("cal-hours", "custom"));
    saved.event(&change("cal-from-hour", "10"));
    saved.event(&change("cal-zoom", "300%"));
    saved.event(&change("cal-colour", "status"));
    saved.event(&change("cal-status", "failures"));
    saved.event(&change("cal-repo", "/work/repo"));
    let settings = saved.view_settings();

    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(None, Some(dir.path().join("state"))).unwrap();
    let mut disk = Calendar::default();
    disk.load_preferences(&paths);
    disk.event(&change("cal-hours", "work"));

    let mut calendar = Calendar {
        focus: Some(week.first),
        pinned_minute: Some(60),
        ..Default::default()
    };
    calendar.push(&week, &source(None), week.start, week.start);
    calendar.refilter(false);
    calendar.key(&Key::named("space"));
    calendar.move_by(0);
    let selected = calendar.filters.selected.clone();
    let mut invalid = settings.clone();
    invalid["custom"]["until"] = 5000.into();
    assert!(calendar.apply_view_settings(&invalid).is_err());
    assert!(calendar.in_agenda());
    assert_eq!(
        calendar.task_row(&selected),
        Some(("check", Some(week.start)))
    );
    assert_eq!(calendar.filters.selected, selected);
    assert_eq!(calendar.prefs.window().minutes(), 1440);

    calendar.invalid_window = Some(Window {
        from: 600,
        until: 30,
    });
    calendar.apply_view_settings(&settings).unwrap();
    calendar.load_preferences(&paths);
    assert_eq!(calendar.view_settings(), settings);
    let mut reopened = Calendar::default();
    reopened.load_preferences(&paths);
    assert_eq!(reopened.view_settings(), settings);
    assert_eq!(calendar.date(), week.first);
    assert!(!calendar.in_agenda());
    assert_eq!(calendar.pinned_minute, None);
    assert!(calendar.invalid_window.is_none());
    assert_eq!(
        calendar.event(&button_click("cal-chip-hours")),
        Effect::Reload
    );
    assert_eq!(calendar.prefs.window().minutes(), 1440);
    assert!(calendar.prefs.facets.active());

    calendar.apply_view_settings(&settings).unwrap();
    let mut reopened = Calendar::default();
    reopened.load_preferences(&paths);
    assert_eq!(reopened.view_settings(), settings);
}
