use super::*;

#[tokio::test]
async fn one_shot_is_durable_and_visible_before_the_observer_returns() {
    let (_root, mut engine, mut task) = fixture();
    let due = recurring_from(&mut task, Utc::now(), "FREQ=DAILY;COUNT=1");
    let cursor = due - TimeDelta::seconds(1);
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.store.set_cursor(&task.id, cursor).unwrap();
    engine.last_tick = cursor;
    engine.next_due.insert(task.id.clone(), Some(due));
    let (queries, rx) = mpsc::channel(1);
    engine.query_rx = rx;
    let database = engine.paths.database.clone();
    // The external call cannot finish until the timer has run and committed.
    let waiting = async {
        loop {
            let (reply, response) = oneshot::channel();
            queries
                .send(Incoming {
                    command: Command::Status,
                    include_freshness_inputs: false,
                    reply,
                })
                .await
                .unwrap();
            let view = response.await.unwrap().unwrap();
            assert!(view["observing_since"].is_string());
            if view["runs"].as_array().unwrap().is_empty() {
                tokio::task::yield_now().await;
                continue;
            }
            let store = Store::open_readonly(&database).unwrap();
            let queued = store.history(Some(&task.id), 3).unwrap();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].status, RunStatus::Queued);
            assert_eq!(queued[0].scheduled_at, due);
            assert_eq!(wait_kinds(&view, &queued[0]), ["observing"]);
            break queued[0].id.clone();
        }
    };
    let id = tokio::time::timeout(Duration::from_secs(3), engine.during_tern(waiting))
        .await
        .unwrap()
        .unwrap();
    assert!(engine.workers.is_empty());
    assert_eq!(engine.next_due[&task.id], None);
    engine.tick().unwrap();
    engine.dispatch().await.unwrap();
    engine.tick().unwrap();
    engine.dispatch().await.unwrap();
    let history = engine.store.history(Some(&task.id), 3).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, id);
    assert_eq!(history[0].status, RunStatus::Starting);
    assert!(engine.status().unwrap()["observing_since"].is_null());
    assert!(engine.status().unwrap()["last_observed_at"].is_string());
}

#[test]
fn a_real_gap_still_consumes_a_one_shot_as_missed() {
    let (_root, mut engine, mut task) = fixture();
    task.max_unchecked_secs = Some(8);
    let due = recurring_from(&mut task, fixed_time(), "FREQ=DAILY;COUNT=1");
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.last_tick = due - TimeDelta::seconds(2);
    engine.store.set_cursor(&task.id, engine.last_tick).unwrap();
    engine.next_due.insert(task.id.clone(), Some(due));
    engine.tick_at(due + TimeDelta::seconds(6)).unwrap();
    engine.tick_at(due + TimeDelta::seconds(7)).unwrap();
    let history = engine.store.history(Some(&task.id), 3).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, RunStatus::Missed);
    assert_eq!(history[0].scheduled_at, due);
    assert_eq!(engine.next_due[&task.id], None);

    let at = |seconds| due + TimeDelta::seconds(seconds);
    let missed = &engine.task_freshness(at(7)).unwrap()[&task.id];
    assert_eq!(missed["last_due_at"], json!(due));
    assert_eq!(missed["unfulfilled"], true);
    assert_eq!(missed["overdue"], false);
    assert!(missed["last_checked_at"].is_null());
    assert!(engine.store.freshness_alerts().unwrap().is_empty());

    engine.tick_at(at(8)).unwrap();
    engine.tick_at(at(9)).unwrap();
    assert_eq!(
        engine.task_freshness(at(9)).unwrap()[&task.id]["overdue"],
        true
    );
    assert_eq!(
        engine.store.outbox_status(Utc::now()).unwrap()["pending"],
        1
    );

    // A changed tolerance removes a warning before delivery. It never replays the task.
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .max_unchecked_secs = Some(3600);
    engine.tick_at(at(10)).unwrap();
    assert_eq!(
        engine.store.outbox_status(Utc::now()).unwrap()["pending"],
        0
    );
    assert_eq!(engine.store.history(Some(&task.id), 3).unwrap().len(), 1);
}

fn write_schedule_config(engine: &Engine, task: &Task) {
    std::fs::write(
        &engine.paths.config,
        format!(
            "[defaults]\nrepo = \"{}\"\nbase_branch = \"main\"\ntimezone = \"{}\"\n\
             [tasks.{}]\nprompt = \"x\"\nenabled = true\nrrule = \"{}\"\ndtstart = \"{}\"\n",
            task.repo.display(),
            task.timezone,
            task.id,
            task.rrule,
            task.dtstart,
        ),
    )
    .unwrap();
}

fn assert_schedule_changed(error: &eyre::Report) {
    assert!(matches!(
        error.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::StateChanged
    ));
}

#[tokio::test]
async fn a_review_reads_disk_without_reloading_and_applies_both_actions() {
    let (_root, mut engine, mut task) = fixture();
    let first = recurring_from(
        &mut task,
        Utc::now() + TimeDelta::days(2),
        "FREQ=DAILY;COUNT=5",
    );
    let due = first + TimeDelta::days(2);
    write_schedule_config(&engine, &task);
    let cursor = fixed_time();
    engine.store.set_cursor(&task.id, cursor).unwrap();

    let preview = |engine: &Engine, due_at| -> ReschedulePreview {
        serde_json::from_value(
            engine
                .query(Command::PreviewReschedule {
                    task_id: task.id.clone(),
                    due_at,
                })
                .unwrap(),
        )
        .unwrap()
    };
    let replacement = preview(&engine, Some(due));
    assert_eq!(replacement.timezone, task.timezone);
    assert_eq!(replacement.current_at, Some(first));
    assert_eq!(replacement.proposed_at, Some(due));
    assert_eq!(
        replacement.skipped,
        [first, first + TimeDelta::days(1), due]
    );
    assert!(!replacement.more_skipped);
    assert!(replacement.current_override.is_none());
    assert!(engine.store.overrides().unwrap().is_empty());
    assert_eq!(engine.store.cursor(&task.id).unwrap(), Some(cursor));

    let result = engine
        .command(Command::RescheduleIfCurrent {
            task_id: task.id.clone(),
            due_at: Some(due),
            reason: Some("  deploy freeze  ".into()),
            expected: replacement.guard,
        })
        .await
        .unwrap();
    assert_eq!(result["task"], task.id);
    assert_eq!(result["override"]["due_at"], json!(due));
    assert_eq!(result["override"]["reason"], "deploy freeze");
    assert_eq!(engine.store.overrides().unwrap()[0].due_at, due);

    let restoration = preview(&engine, None);
    assert_eq!(restoration.current_at, Some(due));
    assert_eq!(restoration.proposed_at, Some(first));
    assert_eq!(
        restoration.current_override.unwrap().reason.as_deref(),
        Some("deploy freeze")
    );
    assert!(restoration.skipped.is_empty());
    let result = engine
        .command(Command::RescheduleIfCurrent {
            task_id: task.id.clone(),
            due_at: None,
            reason: None,
            expected: restoration.guard,
        })
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"task": task.id, "cleared": true, "next_due": first})
    );
    assert!(engine.store.overrides().unwrap().is_empty());
    assert_eq!(engine.next_due[&task.id], Some(first));

    let legacy = engine
        .command(Command::Reschedule {
            task_id: task.id.clone(),
            due_at: None,
            reason: None,
        })
        .await
        .unwrap();
    assert_eq!(
        legacy,
        json!({"task": task.id, "cleared": false, "next_due": first})
    );
}

#[test]
fn an_edited_schedule_does_not_let_a_review_overwrite_or_discard_the_reservation() {
    let (_root, mut engine, mut task) = fixture();
    let now = fixed_time();
    let first = recurring_from(&mut task, now + TimeDelta::days(1), "FREQ=DAILY;COUNT=5");
    let proposed = first + TimeDelta::hours(1);
    write_schedule_config(&engine, &task);
    let reserved = human_override(&task, first + TimeDelta::days(2));
    engine.set_override(reserved.clone()).unwrap();
    engine.store.set_cursor(&task.id, now).unwrap();
    let shown = engine
        .preview_reschedule(&task.id, Some(proposed), || now)
        .unwrap();

    task.rrule = "FREQ=DAILY;COUNT=4".into();
    write_schedule_config(&engine, &task);
    let error = engine
        .reschedule_if_current(&task.id, Some(proposed), None, &shown.guard, || now)
        .unwrap_err();
    assert_schedule_changed(&error);
    let new = engine
        .preview_reschedule(&task.id, Some(proposed), || now)
        .unwrap();
    assert_eq!(new.current_at, Some(first));
    assert_eq!(new.skipped, shown.skipped);
    assert!(new.current_override.is_none());
    assert_eq!(engine.store.cursor(&task.id).unwrap(), Some(now));
    assert_eq!(engine.store.overrides().unwrap(), [reserved]);
}

#[tokio::test]
async fn restoration_will_not_clear_a_different_override_with_the_same_due_time() {
    let (_root, mut engine, mut task) = fixture();
    let first = recurring_from(
        &mut task,
        Utc::now() + TimeDelta::days(2),
        "FREQ=DAILY;COUNT=3",
    );
    let due = first + TimeDelta::hours(1);
    write_schedule_config(&engine, &task);
    engine.set_override(human_override(&task, due)).unwrap();
    let shown = engine.preview_reschedule(&task.id, None, Utc::now).unwrap();

    engine
        .command(Command::Reschedule {
            task_id: task.id.clone(),
            due_at: Some(due),
            reason: None,
        })
        .await
        .unwrap();
    let confirm = |expected| Command::RescheduleIfCurrent {
        task_id: task.id.clone(),
        due_at: None,
        reason: None,
        expected,
    };
    let error = engine.command(confirm(shown.guard)).await.unwrap_err();
    assert_schedule_changed(&error);
    assert_eq!(engine.store.overrides().unwrap()[0].due_at, due);

    let replacement = engine.preview_reschedule(&task.id, None, Utc::now).unwrap();
    engine
        .command(Command::Reschedule {
            task_id: task.id.clone(),
            due_at: None,
            reason: None,
        })
        .await
        .unwrap();
    let error = engine
        .command(confirm(replacement.guard))
        .await
        .unwrap_err();
    assert_schedule_changed(&error);
    let no_override = engine
        .preview_reschedule(&task.id, None, Utc::now)
        .unwrap_err();
    assert!(matches!(
        no_override.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::InvalidArguments
    ));
    assert!(no_override.to_string().contains("no pending override"));
}

#[test]
fn a_proposed_time_must_still_be_future_at_the_write_boundary() {
    let (_root, mut engine, mut task) = fixture();
    let now = fixed_time();
    let due = now + TimeDelta::minutes(1);
    recurring_from(&mut task, now + TimeDelta::days(1), "FREQ=DAILY;COUNT=1");
    write_schedule_config(&engine, &task);
    let shown = engine
        .preview_reschedule(&task.id, Some(due), || now)
        .unwrap();

    for elapsed in [due, due + TimeDelta::nanoseconds(1)] {
        let past = engine
            .preview_reschedule(&task.id, Some(due), || elapsed)
            .unwrap_err();
        assert!(matches!(
            past.downcast_ref::<CommandError>().unwrap().code,
            ErrorCode::InvalidArguments
        ));
        assert!(past.to_string().contains("must be in the future"));

        let mut clock = [now, elapsed].into_iter();
        let stale = engine
            .reschedule_if_current(&task.id, Some(due), None, &shown.guard, || {
                clock.next().unwrap()
            })
            .unwrap_err();
        assert_schedule_changed(&stale);
        assert!(engine.store.overrides().unwrap().is_empty());
    }

    let mut clock = [now, due - TimeDelta::nanoseconds(1)].into_iter();
    engine
        .reschedule_if_current(&task.id, Some(due), None, &shown.guard, || {
            clock.next().unwrap()
        })
        .unwrap();
    assert_eq!(engine.store.overrides().unwrap()[0].due_at, due);

    let restoration = engine
        .preview_reschedule(&task.id, None, || due - TimeDelta::nanoseconds(1))
        .unwrap();
    let expired = engine
        .preview_reschedule(&task.id, None, || due)
        .unwrap_err();
    assert!(matches!(
        expired.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::InvalidArguments
    ));
    let stale = engine
        .reschedule_if_current(&task.id, None, None, &restoration.guard, || due)
        .unwrap_err();
    assert_schedule_changed(&stale);
    assert_eq!(engine.store.overrides().unwrap()[0].due_at, due);
}

#[test]
fn regular_dates_advance_under_an_unchanged_override() {
    let (_root, mut engine, mut task) = fixture();
    let now = fixed_time();
    let first = recurring_from(&mut task, now + TimeDelta::hours(1), "FREQ=DAILY;COUNT=5");
    let proposed = first + TimeDelta::days(3);
    write_schedule_config(&engine, &task);
    let reserved = human_override(&task, first + TimeDelta::days(6));
    engine.set_override(reserved.clone()).unwrap();
    let before = engine
        .preview_reschedule(&task.id, Some(proposed), || now)
        .unwrap();
    let after = engine
        .preview_reschedule(&task.id, Some(proposed), || first)
        .unwrap();
    assert_eq!(after.current_at, before.current_at);
    assert_eq!(after.proposed_at, before.proposed_at);
    assert_eq!(before.skipped[0], first);
    assert!(before.more_skipped);
    assert_eq!(
        after.skipped,
        [
            first + TimeDelta::days(1),
            first + TimeDelta::days(2),
            proposed
        ]
    );
    assert!(!after.more_skipped);

    let stale = engine
        .reschedule_if_current(&task.id, Some(proposed), None, &before.guard, || first)
        .unwrap_err();
    assert_schedule_changed(&stale);
    assert_eq!(engine.store.overrides().unwrap(), [reserved]);
}

#[test]
fn restoration_can_return_to_an_exhausted_rule() {
    let (_root, mut engine, mut task) = fixture();
    let now = fixed_time();
    recurring_from(&mut task, now - TimeDelta::days(1), "FREQ=DAILY;COUNT=1");
    write_schedule_config(&engine, &task);
    let due = now + TimeDelta::days(1);
    engine.set_override(human_override(&task, due)).unwrap();

    let preview = engine.preview_reschedule(&task.id, None, || now).unwrap();
    assert_eq!(preview.current_at, Some(due));
    assert_eq!(preview.proposed_at, None);
    let restored = engine
        .reschedule_if_current(&task.id, None, None, &preview.guard, || now)
        .unwrap();
    assert_eq!(
        restored,
        json!({"task": task.id, "cleared": true, "next_due": null})
    );
    assert!(engine.store.overrides().unwrap().is_empty());
}

#[test]
fn a_dense_rule_samples_only_the_first_dates_in_a_long_window() {
    let (_root, engine, mut task) = fixture();
    let now = fixed_time();
    recurring_from(&mut task, now - TimeDelta::days(365), "FREQ=SECONDLY");
    write_schedule_config(&engine, &task);

    let shown = engine
        .preview_reschedule(&task.id, Some(now + TimeDelta::days(3650)), || now)
        .unwrap();
    assert_eq!(
        shown.skipped,
        [
            now + TimeDelta::seconds(1),
            now + TimeDelta::seconds(2),
            now + TimeDelta::seconds(3),
        ]
    );
    assert!(shown.more_skipped);
}

#[test]
fn skipped_dates_respect_local_time_and_include_the_replacement_endpoint() {
    let (_root, engine, mut task) = fixture();
    task.timezone = "America/New_York".into();
    task.dtstart = "2026-03-07T08:15:20".into();
    task.rrule = "FREQ=DAILY;COUNT=3".into();
    write_schedule_config(&engine, &task);
    let now = "2026-03-07T13:15:20Z".parse().unwrap();
    let first = "2026-03-08T12:15:20Z".parse().unwrap();
    let due = "2026-03-09T12:15:20Z".parse().unwrap();

    let shown = engine
        .preview_reschedule(&task.id, Some(due), || now)
        .unwrap();
    assert_eq!(shown.timezone, "America/New_York");
    assert_eq!(shown.current_at, Some(first));
    assert_eq!(shown.skipped, [first, due]);
    assert!(!shown.more_skipped);
}
