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
    let day = &mut calendar.days[0];
    day.filter(&Filters::default());
    let bands = day.bands(calendar.zoom, 3);
    assert_eq!(bands.len(), 2);
    assert_eq!(bands[0].lanes.len(), 2);
    assert_eq!(bands[0].lanes[1][0].rows, 1..2);
    assert_eq!(bands[0].lanes[1][1].rows, 2..3);
    assert_eq!(bands[1].lanes.len(), 1);
    assert_eq!(bands[0].bottom, bands[1].top);
}

#[test]
fn dense_markers_expand_to_the_selected_page_without_inventing_run_time() {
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
    calendar.days[0].filter(&calendar.filters);
    let day = calendar.day();
    let compact = day.bands(calendar.zoom, 3);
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
    let id = day.at(301).id.clone();
    calendar.key(&Key::named("+"));
    assert!(calendar.day().bands(calendar.zoom, 3).len() > compact.len());
    let more = Event::Action(tern_sdk::wire::Action {
        act: format!("calendar-more:{id}"),
        ..Default::default()
    });
    assert_eq!(calendar.event(&more), Effect::Redraw);
    let view = calendar.view(ui::col(), 160, week.start);
    assert!(View::new().main(view).plain(160).contains("241–320 of 360"));
    assert_eq!(
        calendar.task_row(&calendar.filters.selected),
        Some(("check", Some(week.start + TimeDelta::minutes(301))))
    );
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
    calendar.days[0].filter(&calendar.filters);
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
    calendar.days[0].filter(&calendar.filters);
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
    calendar.days[0].filter(&calendar.filters);
    assert_eq!(calendar.day().at(0).slice.end, now);
    assert_eq!(calendar.day().at(1).slice.end, week.start);
    assert_eq!(calendar.run_row(&calendar.day().at(1).id), Some("skip"));
    let view = calendar.view(ui::col(), 80, now);
    assert!(View::new().main(view).plain(80).contains("35m actual"));
}
