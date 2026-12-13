use super::*;
use crate::costs::fixtures::reply;
use crate::model::FOLLOW_UP_LIFETIME;
use crate::store::{RunEvent, timeline::testing::run};
use serde_json::json;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + TimeDelta::seconds(seconds)
}

fn database(dir: &tempfile::TempDir) -> (PathBuf, Store) {
    let path = dir.path().join("state.sqlite3");
    let store = Store::open(&path).unwrap();
    (path, store)
}

fn request(source: &str, attempt: u32, due: DateTime<Utc>) -> FollowUp {
    FollowUp {
        task_id: "job".into(),
        key: "ci".into(),
        source_run: source.into(),
        due_at: due,
        expires_at: at(0) + FOLLOW_UP_LIFETIME + TimeDelta::nanoseconds(123),
        attempt,
        reason: "CI pending".into(),
        reference: None,
    }
}

fn schedule(store: &mut Store, check: &FollowUp, requested: DateTime<Utc>) {
    store.conn.execute(
        "INSERT INTO follow_ups(task_id, key, fingerprint, source_run, due_at, expires_at, attempt, reason)
         VALUES (?1, ?2, 'definition', ?3, ?4, ?5, ?6, ?7)",
        params![check.task_id, check.key, check.source_run, encode_time(check.due_at),
            encode_time(check.expires_at), check.attempt, check.reason],
    ).unwrap();
    store
        .note(
            &check.source_run,
            requested,
            SCHEDULED,
            json!({"follow_up": check}),
        )
        .unwrap();
}

fn launch(store: &mut Store, id: &str, check: &FollowUp) -> RunRecord {
    let check = store.due_follow_ups(check.due_at).unwrap().remove(0);
    assert!(store.delete_follow_up(&check.task_id, &check.key).unwrap());
    let run = run(id, "job", check.due_at, RunStatus::Queued);
    store
        .save_event(
            &run,
            "Follow-up queued",
            RunEvent::FollowUpQueued { follow_up: &check },
        )
        .unwrap();
    run
}

fn ids(case: &Case) -> Vec<&str> {
    case.members
        .iter()
        .map(|member| member.id.as_str())
        .collect()
}

#[test]
fn any_member_finds_the_same_case_without_crossing_a_reused_key() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut store) = database(&dir);
    let mut original = run("original", "job", at(0), RunStatus::Success);
    original
        .artifacts
        .push("https://example.test/first-report".into());
    store.save(&original, "CI pending").unwrap();
    let first = request("original", 1, at(20) + TimeDelta::nanoseconds(987));
    schedule(&mut store, &first, at(5));
    let middle = launch(&mut store, "middle", &first);
    let next = request(&middle.id, 2, at(40));
    schedule(&mut store, &next, at(30));
    let tail = launch(&mut store, "tail", &next);

    let unrelated = run("unrelated", "job", at(10), RunStatus::Success);
    store.save(&unrelated, "Another CI request").unwrap();
    schedule(&mut store, &request(&unrelated.id, 1, at(60)), at(50));
    let unrelated_check = launch(
        &mut store,
        "other-check",
        &request(&unrelated.id, 1, at(60)),
    );
    schedule(&mut store, &request(&unrelated_check.id, 2, at(80)), at(70));

    let assert_cases = |store: &Store| {
        for id in [&original.id, &middle.id, &tail.id] {
            let case = store.follow_timeline(id, at(75)).unwrap();
            assert_eq!(ids(&case), ["original", "middle", "tail"]);
            assert!(case.members.iter().all(|member| member.checks.is_empty()));
            assert!(
                case.members[0]
                    .artifacts
                    .contains("https://example.test/first-report")
            );
            assert_eq!(case.members[2].origin.as_ref().unwrap().attempt, 2);
        }
        let other = store.follow_timeline(&unrelated_check.id, at(75)).unwrap();
        assert_eq!(ids(&other), ["unrelated", "other-check"]);
        assert_eq!(other.members[1].checks[0].state, CheckState::Pending);
    };
    assert_cases(&store);
    store
        .conn
        .execute_batch(&format!("DROP INDEX {INDEX}"))
        .unwrap();
    drop(store);
    assert_cases(&Store::open_readonly(&path).unwrap());
}

#[test]
fn identical_timers_keep_only_one_current_reservation_and_expiry_survives_removal() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut store) = database(&dir);
    store
        .save(&run("source", "job", at(0), RunStatus::Success), "Done")
        .unwrap();
    let check = request("source", 1, at(20) + TimeDelta::nanoseconds(321));
    schedule(&mut store, &check, at(1));
    assert!(store.delete_follow_up("job", "ci").unwrap());
    schedule(&mut store, &check, at(2));

    let case = store.follow_timeline("source", at(5)).unwrap();
    let checks = &case.members[0].checks;
    assert_eq!(
        checks.iter().map(|check| check.state).collect::<Vec<_>>(),
        [CheckState::Cancelled, CheckState::Pending,]
    );
    assert_eq!(checks[1].requested_at, Some(at(2)));
    assert_eq!(checks[1].request.due_at, check.due_at);

    let expiry = decode_time(encode_time(check.expires_at)).unwrap();
    let states = |store: &Store| {
        store.follow_timeline("source", expiry).unwrap().members[0]
            .checks
            .iter()
            .map(|check| check.state)
            .collect::<Vec<_>>()
    };
    assert_eq!(states(&store), [CheckState::Cancelled, CheckState::Expired]);
    store.expire_follow_ups(expiry).unwrap();
    let case = store.follow_timeline("source", expiry).unwrap();
    let checks = &case.members[0].checks;
    assert_eq!(checks[0].state, CheckState::Cancelled);
    assert_eq!(checks[0].ended, None);
    assert_eq!(checks[1].ended, Some((CheckEnd::Expired, expiry)));
}

#[test]
fn legacy_expiry_notes_do_not_claim_an_already_launched_request() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut store) = database(&dir);
    store
        .save(&run("source", "job", at(0), RunStatus::Success), "Done")
        .unwrap();
    let check = request("source", 1, at(20));
    schedule(&mut store, &check, at(1));
    launch(&mut store, "started", &check);
    // v8 expiry notes need not carry a reservation ID. An unattributed
    // old expiry cannot turn the earlier launch into a cancellation.
    store
        .note("source", at(30), EXPIRED, json!({"key":"ci"}))
        .unwrap();
    schedule(&mut store, &check, at(31));
    assert!(store.delete_follow_up("job", "ci").unwrap());
    store
        .note("source", at(40), EXPIRED, json!({"key":"ci"}))
        .unwrap();
    drop(store);

    let reader = Store::open_readonly(&path).unwrap();
    let case = reader.follow_timeline("started", at(41)).unwrap();
    assert_eq!(ids(&case), ["source", "started"]);
    let [check] = case.members[0].checks.as_slice() else {
        panic!("only the second request expired")
    };
    assert_eq!(check.requested_at, Some(at(31)));
    assert_eq!(check.ended, Some((CheckEnd::Expired, at(40))));
}

#[test]
fn a_resumed_check_cannot_inherit_resolution_and_reports_the_real_attempt_limit() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut store) = database(&dir);
    store
        .save(&run("source", "job", at(0), RunStatus::Success), "Done")
        .unwrap();
    let check = request("source", 3, at(20));
    schedule(&mut store, &check, at(1));
    let mut follow = launch(&mut store, "third", &check);
    follow.status = RunStatus::Success;
    follow.updated_at = at(25);
    follow.finished_at = Some(at(25));
    store
        .save_event(&follow, "Checks passed", RunEvent::AgentResult)
        .unwrap();
    store
        .note(
            &follow.id,
            at(25),
            "follow-up resolved",
            json!({"follow_up_resolved": true}),
        )
        .unwrap();
    let case = store.follow_timeline("source", at(30)).unwrap();
    assert_eq!(case.members[1].end, Some(End::Resolved));

    follow.segment = 1;
    follow.status = RunStatus::Working;
    follow.updated_at = at(35);
    follow.finished_at = None;
    store
        .save(&follow, "Resumed to check another result")
        .unwrap();
    let case = store.follow_timeline("third", at(36)).unwrap();
    assert!(case.members[1].end.is_none());

    follow.status = RunStatus::Success;
    follow.updated_at = at(38);
    follow.finished_at = Some(at(38));
    store
        .save_event(&follow, "More results pending", RunEvent::AgentResult)
        .unwrap();
    let reason = "the limit of three consecutive checks was reached";
    store
        .note(&follow.id, at(38), &format!("{IGNORED}{reason}"), json!({}))
        .unwrap();
    store.save(&follow, "Cleanup finished").unwrap();
    let case = store.follow_timeline("source", at(40)).unwrap();
    assert_eq!(case.members[1].end, Some(End::AttemptLimit));
    assert_eq!(case.members[1].reason.as_deref(), Some(reason));
}

#[test]
fn execution_and_human_waits_use_each_segment_boundary_without_counting_merge_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mut store) = database(&dir);
    let mut run = run("report", "job", at(0), RunStatus::Working);
    run.released = false;
    run.started_at = Some(at(0));
    run.first_started_at = run.started_at;
    run.artifacts.push("https://example.test/initial".into());
    store.save(&run, "Started").unwrap();
    run.status = RunStatus::Attention;
    run.updated_at = at(10);
    store
        .save_event(&run, "Question asked", RunEvent::HumanWait)
        .unwrap();

    run.segment = 1;
    run.status = RunStatus::Working;
    run.started_at = Some(at(25));
    run.updated_at = at(27);
    run.artifacts.clear();
    store.save(&run, "Answer received").unwrap();
    run.status = RunStatus::Attention;
    run.updated_at = at(35);
    run.finished_at = Some(at(35));
    run.artifacts.push("https://example.test/pull/7".into());
    store
        .save_event(&run, "Waiting for merge", RunEvent::MergeWait)
        .unwrap();
    run.updated_at = at(45);
    store
        .save_event(&run, "Closed without merge", RunEvent::PrClosed)
        .unwrap();
    run.updated_at = at(50);
    store
        .save_event(&run, "Reopened", RunEvent::PrReopened)
        .unwrap();

    run.segment = 2;
    run.status = RunStatus::Working;
    run.started_at = Some(at(70));
    run.updated_at = at(73);
    run.finished_at = None;
    run.artifacts.clear();
    store.save(&run, "Resumed").unwrap();
    let case = store.follow_timeline(&run.id, at(77)).unwrap();
    assert_eq!(case.active, TimeDelta::seconds(27));
    assert_eq!(case.human_wait, TimeDelta::seconds(20));
    assert_eq!(case.unclassified_wait, TimeDelta::zero());
    assert_eq!(
        case.members[0].artifacts,
        BTreeSet::from([
            "https://example.test/initial".into(),
            "https://example.test/pull/7".into(),
        ])
    );

    run.status = RunStatus::TimedOut;
    run.finished_at = Some(at(77));
    run.updated_at = at(77);
    run.awaiting_stop = true;
    store.save(&run, "Interrupt requested").unwrap();
    assert_eq!(
        store.follow_timeline(&run.id, at(80)).unwrap().active,
        case.active
    );
    run.awaiting_stop = false;
    run.updated_at = at(90);
    store.save(&run, "Interrupt settled").unwrap();
    assert_eq!(
        store.follow_timeline(&run.id, at(90)).unwrap().active,
        case.active
    );
}

#[test]
fn total_cost_distinguishes_free_unknown_unpriced_and_partial_without_double_counting() {
    fn session(path: &Path) -> NativeSession {
        NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: "path".into(),
            value: path.display().to_string(),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (_, mut store) = database(&dir);
    let mut run = run("usage", "job", at(0), RunStatus::Working);
    run.prompt_submitted = true;
    store.save(&run, "Awaiting session identity").unwrap();
    let mut cache = CostCache::default();
    let first = store
        .follow_timeline(&run.id, at(0))
        .unwrap()
        .cost(&mut cache);
    assert_eq!(first.known_usd, None);
    assert!(first.unavailable);

    let transcript = dir.path().join("main.jsonl");
    std::fs::write(&transcript, reply("p/free", 0, 0.0)).unwrap();
    run.native_session = Some(session(&transcript));
    store.save(&run, "Conversation identified").unwrap();
    let case = store.follow_timeline(&run.id, at(0)).unwrap();
    let free = case.cost(&mut cache);
    assert_eq!(free.known_usd, Some(0.0));
    assert!(!free.partial);

    let unpriced = reply("p/unpriced-model", 10, 0.0);
    std::fs::write(&transcript, &unpriced).unwrap();
    let price = case.cost(&mut cache);
    assert_eq!(price.known_usd, None);
    assert_eq!(price.unpriced_requests, 1);
    assert!(!price.unavailable);

    std::fs::write(&transcript, unpriced + &reply("p/paid", 5, 0.75)).unwrap();
    run.segment = 1;
    run.updated_at = at(10);
    store.save(&run, "Continued the same conversation").unwrap();
    run.segment = 2;
    run.updated_at = at(20);
    run.native_session = Some(session(&dir.path().join("missing.jsonl")));
    store
        .save(&run, "Alternate conversation was archived")
        .unwrap();
    let case = store.follow_timeline(&run.id, at(25)).unwrap();
    assert_eq!(
        case.cost(&mut cache),
        Cost {
            known_usd: Some(0.75),
            partial: true,
            unpriced_requests: 1,
            unavailable: true,
        }
    );
}

#[test]
fn an_old_readonly_database_with_no_follow_ups_keeps_unclassified_waits_separate() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut store) = database(&dir);
    let mut old = run("legacy", "job", at(0), RunStatus::Attention);
    old.released = false;
    old.started_at = Some(at(0));
    old.updated_at = at(3);
    old.finished_at = Some(at(3));
    store.save(&old, "Unknown kind of wait").unwrap();
    store
        .conn
        .execute_batch(&format!(
            "DROP INDEX {INDEX}; DROP TABLE task_memory; DROP TABLE follow_ups;
         ALTER TABLE runs DROP COLUMN approval;"
        ))
        .unwrap();
    drop(store);

    let case = Store::open_readonly(&path)
        .unwrap()
        .follow_timeline("legacy", at(8))
        .unwrap();
    assert_eq!(ids(&case), ["legacy"]);
    assert!(case.members[0].checks.is_empty());
    assert_eq!(case.active, TimeDelta::seconds(3));
    assert_eq!(case.human_wait, TimeDelta::zero());
    assert_eq!(case.unclassified_wait, TimeDelta::seconds(5));
}
