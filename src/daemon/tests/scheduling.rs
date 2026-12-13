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
