use super::*;
use tern_sdk::{View, ui};

fn monday() -> Week {
    Week::new(NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(), &Utc)
}

fn source(estimate: Option<Estimate>) -> Rc<Source> {
    Rc::new(Source {
        task: "check".into(),
        repo: "/repo".into(),
        kind: Kind::Plan {
            origin: Origin::Regular,
            reason: None,
            estimate,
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
    let bands = calendar.days[0].bands(calendar.scale(160), 3);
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
    let compact = day.bands(calendar.scale(160), 3);
    assert_eq!(compact.len(), 24);
    assert_eq!(compact[0].lanes[0][0].rows, 0..15);
    let rows = compact
        .iter()
        .flat_map(|band| &band.lanes)
        .flatten()
        .flat_map(|block| block.rows.clone());
    assert!(rows.eq(0..360));
    assert!(
        day.matching()
            .all(|e| e.seconds() == 0. && e.duration() == "No estimate")
    );
    let id = day.at(300).id.clone();
    calendar.filters.selected = day.at(301).id.clone();
    calendar.key(&Key::named("+"));
    assert!(calendar.day().bands(calendar.scale(160), 3).len() > compact.len());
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
    assert!(!calendar.agenda);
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
    assert!(all.contains("2 fail · 1 ok · 1 skip"));
    assert!(all.contains("40m actual"));
    calendar.event(&change("cal-status", "failures"));
    calendar.move_by(0);
    assert!(text(&calendar).contains("20m actual"));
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
    assert_eq!(calendar.day().visible.len(), 5);
    calendar.event(&change("cal-status", "hide-routine"));
    assert_eq!(calendar.day().visible.len(), 4);
    for status in ["skipped", "no_changes"] {
        calendar.event(&Event::Action(tern_sdk::wire::Action {
            id: format!("main.cal-chips.cal-chip-{status}"),
            act: "click".into(),
            ..Default::default()
        }));
        assert_eq!(calendar.day().visible.len(), 5);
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
    assert!(restored.prefs.by_status);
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
