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

reveil releases named locks automatically when a run gives up its slot, for example when it finishes, pauses for human action, or is interrupted. On restart, reveil also releases locks held by runs that are no longer active. To release a lock on behalf of another run, first make sure it isn't using the shared resource, then use `reveil lock release NAME --force`. This is separate from `clear`, which unblocks the task itself.
