//! A confirmed operation outlives the view that submitted it. Navigation can
//! replace an in-flight read, but never owns or cancels this single writer.
use super::{
    Dashboard, Event, Input, Paths, Tone,
    actions::{Conflict, Outcome},
    run_detail,
};
use eyre::{Result, eyre};
use tokio::sync::oneshot;

pub(super) const REASON: &str = "layer.confirm-sheet.reason";

pub(super) struct Mutation {
    pub label: String,
    reply: oneshot::Receiver<Result<Outcome>>,
    refresh: bool,
    schedule_task: Option<String>,
}

impl Dashboard {
    pub(super) fn visible_conflict(&self) -> Option<&Conflict> {
        let conflict = self.conflict.as_deref()?;
        if self.dialog.is_some()
            || self.picker.is_some()
            || self.searching
            || (self.reports_open() && self.reports.focus().is_some())
        {
            return None;
        }
        Some(conflict)
    }

    pub(super) fn confirmation_input(&mut self, paths: &Paths, input: &Input<()>) -> bool {
        let clicked = match input {
            Input::Event(Event::Action(a)) if a.act == "click" => a.id.as_str(),
            _ => "",
        };
        let escape = matches!(input, Input::Key(k) if k.is("escape"));
        if self.visible_conflict().is_some() {
            if escape || clicked == "layer.changed.foot.close" {
                self.conflict = None;
                self.reason.clear();
            } else if (clicked == "layer.changed.foot.review"
                || matches!(input, Input::Key(k) if k.is("enter")))
                && let Some(action) = self
                    .conflict
                    .as_mut()
                    .and_then(|conflict| conflict.latest.take())
            {
                self.conflict = None;
                self.pending = Some(action);
            }
            return true;
        }
        let Some(action) = &mut self.pending else {
            return false;
        };
        // A saved edit stays intact until the daemon accepts the one-run preview.
        if self.reads.checking() {
            if escape || clicked == "layer.confirm-sheet.foot.cancel" {
                self.reads.cancel();
            }
            return true;
        }
        if action.model_subview() {
            if let Err(error) = action.model_input(paths, input) {
                self.error = Some(format!("{error:#}"));
            }
        } else if clicked == "layer.confirm-sheet.use-once"
            || matches!(input, Input::Key(k) if k.is("ctrl+o"))
        {
            if let Some(settings) = action.once_from_edit() {
                let id = action.target().expect("task edit has an ID").to_owned();
                self.run_with(paths, id, settings);
            }
        } else if escape || clicked == "layer.confirm-sheet.foot.cancel" {
            self.pending = None;
            self.reason.clear();
        } else if clicked == "layer.confirm-sheet.foot.confirm"
            || matches!(input, Input::Key(k) if k.is("ctrl+enter"))
        {
            if let Some((edit, false)) = action.timing() {
                let edit = std::sync::Arc::clone(edit);
                self.preview_timing(paths, edit);
                return true;
            }
            if action.model_issue().is_some() {
                return true;
            }
            let action = self.pending.take().expect("confirmation open");
            let reason = self.reason.text().trim();
            let reason = (action.accepts_reason() && !reason.is_empty()).then(|| reason.to_owned());
            let label = match action.target() {
                Some(id) => format!("{} · {id}", action.label()),
                None => action.label().into(),
            };
            let schedule_task = if action.schedule().is_some() || action.timing().is_some() {
                action.target().map(str::to_owned)
            } else {
                None
            };
            let paths = paths.clone();
            let (_, reply) = self
                .reads
                .spawn(async move { action.execute(&paths, reason).await });
            self.mutation = Some(Mutation {
                label,
                reply,
                refresh: true,
                schedule_task,
            });
        } else if action.timing().is_some() {
            action.timing_input(input);
            self.notice = None;
        } else if action.accepts_reason() {
            match input {
                Input::Event(Event::Edit(e)) if e.id == REASON => {
                    self.reason.edit(e);
                }
                Input::Event(Event::Action(a)) if a.id == REASON && a.act == "clear" => {
                    self.reason.clear();
                }
                Input::Key(key) => {
                    self.reason.key(key);
                }
                _ => (),
            }
        } else if let Err(error) = action.model_input(paths, input) {
            self.error = Some(format!("{error:#}"));
        }
        true
    }

    pub(super) fn check_now(&mut self, paths: &Paths) {
        if !self.online() || self.mutation.is_some() || self.conflict.is_some() {
            return;
        }
        let Some(task) = self.task.as_ref().map(|detail| &detail.value["task"]) else {
            return;
        };
        let Some(id) = task["id"]
            .as_str()
            .filter(|_| super::detail::detector(task).is_some())
        else {
            return;
        };
        let label = format!("Check now · {id}");
        let id = id.to_owned();
        let paths = paths.clone();
        self.reads.cancel();
        self.clear_feedback();
        let (_, reply) = self.reads.spawn(async move {
            let result = crate::cli::check_task(&paths, &id).await?;
            let outcome = super::field(&result, "result");
            let tone = match outcome.as_str() {
                "empty" | "work" => Tone::Success,
                "inconclusive" => Tone::Warning,
                _ => Tone::Error,
            };
            Ok(Outcome::Done(
                tone,
                format!(
                    "Check now · {id}: {outcome} · {}. No run started.",
                    super::field(&result, "summary")
                ),
            ))
        });
        self.mutation = Some(Mutation {
            label,
            reply,
            refresh: false,
            schedule_task: None,
        });
    }

    pub(super) fn open_tab(&mut self, paths: &Paths) {
        if self.mutation.is_some() || self.conflict.is_some() {
            return;
        }
        let Some(shown) = &self.run else { return };
        let Some(id) = shown["run"]["id"]
            .as_str()
            .filter(|_| run_detail::has_tab(&shown["run"]))
        else {
            return;
        };
        let label = format!("Open tab · {id}");
        let id = id.to_owned();
        let paths = paths.clone();
        self.clear_feedback();
        let (_, reply) = self.reads.spawn(async move {
            let (tone, message) = run_detail::open_tab(&paths, &id).await;
            Ok(Outcome::Done(tone, message))
        });
        self.mutation = Some(Mutation {
            label,
            reply,
            refresh: false,
            schedule_task: None,
        });
    }

    pub(super) fn poll_write(&mut self, paths: &Paths) -> bool {
        let Some(work) = &mut self.mutation else {
            return false;
        };
        let result = match work.reply.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err(eyre!(
                "Operation ended unexpectedly. Check the current state before retrying."
            )),
        };
        self.complete_write(paths, result);
        true
    }

    fn complete_write(&mut self, paths: &Paths, result: Result<Outcome>) {
        let work = self.mutation.take().expect("one active writer");
        match result {
            Ok(Outcome::Changed(conflict)) => self.conflict = Some(conflict),
            Ok(Outcome::Queued { id, warning }) => {
                self.queued_run = Some(id);
                self.notice = warning.map(|message| (Tone::Warning, message));
            }
            Ok(Outcome::Done(tone, message)) => {
                if tone == Tone::Success
                    && let Some(id) = work.schedule_task
                    && let Some(task) = &mut self.task
                    && task.value["task"]["id"] == id
                {
                    task.next_run.reset_form();
                }
                self.notice = Some((tone, message));
            }
            Err(error) => self.notice = Some((Tone::Error, format!("Action failed: {error:#}"))),
        }
        if self.conflict.is_none() {
            self.reason.clear();
        }
        // Never replace a navigation or paged read started after submission.
        if work.refresh && self.reads.label().is_none() && !self.reading_older() {
            self.reload(paths);
        }
    }

    pub(super) async fn drain_write(&mut self) {
        if let Some(work) = self.mutation.take() {
            let _ = work.reply.await;
        }
    }

    #[cfg(test)]
    pub(super) async fn finish_write(&mut self, paths: &Paths) {
        let work = self.mutation.as_mut().expect("submitted operation");
        let result = (&mut work.reply)
            .await
            .expect("write worker returned its result");
        self.complete_write(paths, result);
    }
}
