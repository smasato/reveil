# Concurrency and locks

reveil does not run the same task twice at once. If a task already has a queued or active run, a run waiting for human action, or a failure that hasn't been cleared, reveil marks the next scheduled run `skipped` and rejects manual `run` requests. To prevent conflicts between different tasks, choose one of the following options based on how long you need to prevent overlap.

## Global and resource limits

Edit the existing `[settings]` section in `config.toml`. This example allows up to four runs in total, two runs that execute tests, and one run that takes measurements.

```toml
[settings]
max_concurrent = 4

[settings.resource_limits]
tests = 2
measurement = 1
```

Set `resources = ["tests"]` for tasks that only run tests, or `resources = ["tests", "measurement"]` for tasks that also take measurements. Names can contain ASCII letters, digits, and `._-`. Undefined names and duplicates in the array are configuration errors.

- reveil starts tasks in scheduled order among those with room under both the global limit and every required resource limit. Other tasks can proceed while a task waits for a particular resource. When `max_preflight_concurrent` is at least 1, reveil uses dedicated slots to run [`probe`, `preflight` without `resources`, and `sources` comparisons](preflight.md) even when all global run slots are full. This lets reveil clear unnecessary runs from the queue.
- `run` waits for a slot. `resume` returns an error if no slot is available. Try resuming later.
- A run waiting for human action releases its global and resource slots but keeps the task lock. If someone continues working in the tab, reveil counts the run again and does not start new automatic runs while at the limit.

## Named locks

To give a run exclusive access to a shared browser only while it uses it, for example, instruct the running omp session to acquire a lock. `RUN_ID` is the run ID that reveil includes in its instructions. You don't need to declare lock names in advance, and only one run can hold a given name at a time.

```sh
reveil lock acquire ui-verify --run RUN_ID --wait 30m
```

Use the shared resource only after acquiring the lock, then release it with `reveil lock release ui-verify --run RUN_ID`. Use `reveil lock list` to see who holds the lock.

Only runs in `starting` or `working` can use `acquire`. If the run already holds the lock, acquiring it again succeeds. Without `--wait`, reveil tries once. With `--wait`, it retries every five seconds. The exit code is 0 on success or 3 if the wait expires while another run still holds the lock. Acquisition order is not guaranteed.

reveil releases named locks automatically when a run gives up its slot, for example when it finishes or pauses for human action. An interrupted run keeps its locks while `awaiting_stop` is `true`. On restart, reveil also releases locks held by runs that are no longer active. To release a lock on behalf of another run, first make sure it isn't using the shared resource, then use `reveil lock release NAME --force`. This is separate from `clear`, which unblocks the task itself.

## Claims on work items

When several tasks pick work from the same list, such as an issue tracker, two runs could pick the same item. A named lock cannot prevent this for long: it ends with the run's slot, while a changed issue stays changed. Instruct omp to claim the item before it changes anything outside the worktree:

```sh
reveil claim acquire issue:PRC-12 --run RUN_ID --note '{"status":"Todo","assignee":null}'
```

The item name is up to you: 1 to 200 printable ASCII characters without spaces. Every task must write it the same way. reveil does not read or change the item itself. The optional note, up to 4 KiB, tells a later run how to undo or continue the work. If the run already has the claim, `acquire` succeeds and keeps the first note, so ask again after a `resume`. If another run has the claim, the exit code is 3.

| What happens to the run | What happens to the claim |
| --- | --- |
| It reports `success` | reveil releases the claim. Leave the item in a state that other tasks do not pick |
| It reports `no_changes` while still holding the claim | reveil marks the claim abandoned. It still blocks other runs |
| It undoes its changes | The run releases it with `reveil claim release issue:PRC-12 --run RUN_ID` |
| It waits for a person, fails, or is interrupted | It stays with the run, which may still continue |
| It ends without `success`, for example after `clear` | The claim is abandoned. It still keeps other runs away |

A later run can find and take over what others left behind:

```sh
reveil --json claim list --abandoned
reveil claim acquire issue:PRC-12 --run RUN_ID --take-over OLD_RUN_ID
```

`OLD_RUN_ID` is the `run_id` in the list. `--take-over` keeps the previous note unless you supply `--note` to replace it. If that run no longer has the claim, for example because another run dealt with it first, the exit code is 3 and nothing changes. Check the current state of the item before you change it, because a person may have continued the work. To drop a claim yourself, use `reveil claim release ITEM --force`.

[Delegated runs](../delegation.md) claim items and acquire locks listed in `shared_locks` on the origin. If the origin is unreachable, `acquire` fails. Leave the item or shared resource untouched. Overriding `--config`, `--state-dir`, `REVEIL_CONFIG`, or `REVEIL_STATE_DIR` cannot switch these operations to local claims or locks on the worker.
