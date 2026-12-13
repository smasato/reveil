use super::*;

impl Suspension {
    pub(super) fn message(&self) -> String {
        let selector = match self.scope {
            Scope::Global => String::new(),
            Scope::Task => format!(" --task {}", self.key),
            Scope::Repo => format!(" --repo '{}'", self.key.replace('\'', "'\\''")),
        };
        format!(
            "automatic dispatch suspended ({}); fix the cause, then run `reveil daemon resume{selector}`",
            self.reason
        )
    }

    fn notice(&self) -> Notice {
        match self.scope {
            Scope::Global => Notice::Suspended,
            scope => Notice::ScopedSuspended {
                scope: scope.name().into(),
                key: self.key.clone(),
            },
        }
    }

    pub(super) fn matches_notice(&self, notice: &Notice) -> bool {
        match notice {
            Notice::Suspended => self.scope == Scope::Global,
            Notice::ScopedSuspended { scope, key } => {
                self.scope.name() == scope && &self.key == key
            }
            _ => false,
        }
    }
}

impl Engine {
    pub(super) fn global_stop(&self) -> Option<&Suspension> {
        self.suspensions
            .iter()
            .find(|stop| stop.scope == Scope::Global)
    }

    pub(super) fn task_stop(&self, task: &Task) -> Option<&Suspension> {
        self.suspensions
            .iter()
            .find(|stop| stop.affects(&task.id, &task.repo))
    }

    pub(super) fn suspension_status(&self) -> Vec<Value> {
        self.suspensions
            .iter()
            .map(|stop| {
                let mut value = json!({
                    "scope": stop.scope.name(), "key": stop.key, "since": stop.since,
                    "reason": stop.reason, "failures": stop.failures,
                });
                if stop.scope == Scope::Repo {
                    value["tasks"] = self
                        .config
                        .tasks
                        .values()
                        .filter(|task| stop.affects(&task.id, &task.repo))
                        .map(|task| Value::from(task.id.as_str()))
                        .collect();
                }
                value
            })
            .collect()
    }

    pub(super) fn startup_failed(
        &mut self,
        run: &mut RunRecord,
        scope: Scope,
        reason: &str,
    ) -> Result<()> {
        let paused = self.atomically(|engine| {
            engine.persist_event(run, reason, RunEvent::State)?;
            engine.store.enqueue_notice(&Notice::run(run))?;
            let key = scope.key(run)?;
            if engine
                .suspensions
                .iter()
                .any(|stop| stop.scope == scope && stop.key == key)
            {
                return Ok(None);
            }
            let summary = shorten(run.summary.as_deref().unwrap_or("no summary"));
            let Some(stop) =
                engine
                    .store
                    .startup_failure(scope, run, STARTUP_FAILURE_LIMIT, &summary)?
            else {
                return Ok(None);
            };
            let message = stop.message();
            engine.cancel_matching_queue(&message, Some(&stop))?;
            engine.store.enqueue_notice(&stop.notice())?;
            Ok(Some(stop))
        })?;
        if let Some(stop) = paused {
            tracing::error!(scope = scope.name(), key = %stop.key, reason = %stop.reason, "dispatch suspended");
            self.suspensions.push(stop);
        }
        Ok(())
    }

    pub(super) fn resume_dispatch(&mut self, scope: Scope, key: &str) -> Result<Value> {
        let Some(index) = self
            .suspensions
            .iter()
            .position(|stop| stop.scope == scope && stop.key == key)
        else {
            return Ok(json!({"resumed":false, "reason":null}));
        };
        let notice = self.suspensions[index].notice();
        self.atomically(|engine| {
            engine.store.resume_dispatch(scope, key)?;
            engine.store.cancel_notice(&notice)
        })?;
        let stop = self.suspensions.remove(index);
        Ok(json!({"resumed":true, "reason":stop.reason}))
    }
}
