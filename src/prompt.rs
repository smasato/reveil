//! Instructions for work inside a daemon-prepared worktree and
//! business-result reporting.

use std::path::Path;

use crate::model::{RunRecord, Task};

/// Prompt for a freshly started run segment. reveil has already fetched the
/// base branch and created `worktree` on `run.branch`; omp starts there.
pub fn initial(task: &Task, run: &RunRecord, worktree: &Path) -> String {
    format!(
        "\
You are running inside {terminal} as scheduled reveil job {task_id} (run {run_id}). \
You work autonomously: a human reviews results afterwards and is NOT watching \
this conversation live. Ask for approval only through normal tool prompts; \
never assume an answer.\n\
\n\
## Workspace (prepared by reveil)\n\
\n\
reveil fetched {remote}/{base} and created this run's worktree before \
starting you:\n\
\n\
- worktree: {worktree} (your working directory)\n\
- branch: {branch}, created from refs/remotes/{remote}/{base}\n\
\n\
1. Do ALL work — file edits, builds, tests, commits — inside this worktree.\n\
2. Commit only to {branch} and use it as the head branch of any pull request \
you create. Never create, rename or switch branches, and never create another \
worktree. The only exception: when the Task explicitly names an existing pull \
request branch to update, push to that branch exactly as the Task describes.\n\
3. Never modify the primary checkout at {repo}.\n\
4. Never remove this worktree or delete its branch: after a successful run \
reveil removes the worktree and deletes the branch only when wt can tell it \
was merged; otherwise both stay for inspection.\n\
5. Keep omp in this run tab; never move or close it yourself.\n\
\n\
## Task\n\
\n\
{prompt}\n\
\n\
## Reporting (mandatory before you finish)\n\
\n\
Write the file {result_path} (absolute path, outside the worktree; its \
directory already exists) with this exact JSON shape:\n\
\n\
{{\n\
  \"outcome\": \"success\" | \"no_changes\" | \"needs_attention\" | \"failed\",\n\
  \"summary\": \"what happened, in the Task's language; include everything the Task asks the summary to contain\",\n\
  \"artifacts\": [\"URLs of produced artifacts such as pull requests or issues (may be empty)\"]\n\
}}\n\
\n\
Outcome meaning:\n\
- success: the task completed and produced changes or its intended effect.\n\
- no_changes: the task completed and intentionally produced no changes.\n\
- needs_attention: you need a human — ambiguity, a blocked approval you could \
not resolve, or partial work you want reviewed.\n\
- failed: the task could not be carried out (errors, abort).\n\
\n\
Write the report exactly once, when the final outcome is known, and \
atomically (write a sibling temporary file, then rename it over the result \
path). Never write a provisional or interim report while work is still \
pending, such as CI, reviews or a merge queue: reveil takes whatever report \
exists as final as soon as you stop. A missing or malformed file is recorded \
as unknown; never claim success without completing the task.\n\
\n\
If a human writes to you in this run tab after you reported (for example, a \
reply to needs_attention), that message starts a new segment of this run. \
Before acting on it, re-check the facts your earlier decisions relied on that \
may have changed while you waited, such as releases, pull request and CI \
state, or the base branch. When you finish handling it, write {result_path} \
again, even if the outcome and summary are unchanged: reveil accepts only a \
report written after the segment started and otherwise records the run as \
unknown.\n\
{next_run_note}\
\n\
{timeout_note}",
        terminal = run.backend.title(),
        task_id = task.id,
        run_id = run.id,
        remote = task.base_remote,
        base = task.base_branch,
        worktree = worktree.display(),
        branch = run.branch,
        repo = run.repo.display(),
        prompt = task.prompt,
        result_path = run.result_path.display(),
        next_run_note = next_run_note(task),
        timeout_note = timeout_note(run),
    )
}

/// How the agent may choose the next run, for tasks that allow it.
fn next_run_note(task: &Task) -> String {
    let Some(bounds) = task.reschedule else {
        return String::new();
    };
    let format = |secs| humantime::format_duration(std::time::Duration::from_secs(secs));
    format!(
        "\n\
Next run (optional): this task lets you choose when reveil starts it next. \
To do so, add this field to the report object:\n\
\n\
  \"next_run\": {{\"after\": \"6h\", \"reason\": \"one short sentence on why\"}}\n\
\n\
- after: a duration such as 30m, 6h or 2d, counted from when reveil reads \
your report. reveil keeps it between {min} and {max}.\n\
- reveil skips the regular schedule until that time, starts this task once, \
and then returns to the regular schedule.\n\
- It takes effect only with outcome success or no_changes. Omit the field to \
keep the regular schedule.\n\
- Follow the Task's guidance on when to set it; without guidance, omit it.\n",
        min = format(bounds.min_secs),
        max = format(bounds.max_secs),
    )
}

/// Short message actually submitted to omp for a fresh run. The full
/// instructions from [`initial`] live in `instructions`: Herdr submissions of
/// pastes above roughly 12 KB stayed unsubmitted in omp's editor
/// (`agent_prompt_stalled`), so only this pointer goes through the terminal.
pub fn pointer(run: &RunRecord, instructions: &Path) -> String {
    format!(
        "\
You are running inside {terminal} as scheduled reveil job {task_id} (run {run_id}). \
reveil saved your complete instructions in {instructions}. Read that entire \
file now and follow it as this run's instructions; reveil wrote it and it is \
part of this prompt. If the read output stops early and offers to continue \
(for example \"Use :N to continue\"), keep reading until the end. Do not start \
any other work before you have read all of it. If you later lose track of \
these instructions, for example after context compaction, read the file \
again. Your final report goes to {result_path} as the file's Reporting \
section describes.",
        terminal = run.backend.title(),
        task_id = run.task_id,
        run_id = run.id,
        instructions = instructions.display(),
        result_path = run.result_path.display(),
    )
}

/// Continue a saved conversation without replaying completed work.
pub fn resume(
    run: &RunRecord,
    worktree: &Path,
    initial_prompt: &Path,
    initial_not_submitted: bool,
) -> String {
    format!(
        "\
This is a manual resume of reveil run {run_id} (task {task_id}, segment \
{segment}). Continue the saved conversation; do not replay completed work.\n\
\n\
{submission_evidence}\n\
- Unless this conversation already contains the complete text of \
{initial_prompt} (a short pointer to it, or a read that stopped early, does \
not count), read the whole file. It is a saved copy for recovery, not a new \
task. Do not repeat completed external effects such as commits, pushes or PR \
creation. The report path inside it belongs to the first segment: ignore it \
and report only to {result_path}, also after any later human reply.\n\
- Keep working only in the existing worktree {worktree} on branch {branch}. \
Never create another branch or worktree, never modify the primary checkout \
at {repo}, and never move or close this run tab.\n\
- {timeout_note}\n\
- Before continuing, re-check the facts your earlier decisions relied on that \
may have changed since the previous segment, such as releases, pull request \
and CI state, or the base branch.\n\
- Write {result_path} once, when the final outcome is known, atomically and \
with the same result schema as before, even if the outcome is unchanged; a \
report from an earlier segment does not count, and an interim report while \
work is still pending is taken as final once you stop:\n\
  {{\"outcome\": \"success\" | \"no_changes\" | \"needs_attention\" | \
\"failed\", \"summary\": \"...\", \"artifacts\": [\"...\"]}}\n\
  A missing or malformed file records the run as unknown.",
        run_id = run.id,
        task_id = run.task_id,
        segment = run.segment,
        worktree = worktree.display(),
        branch = run.branch,
        repo = run.repo.display(),
        timeout_note = timeout_note(run),
        result_path = run.result_path.display(),
        initial_prompt = initial_prompt.display(),
        submission_evidence = if initial_not_submitted {
            "Scheduler evidence: the initial task prompt was never authorized for submission. Read the saved instructions and start the task in the existing worktree unless this conversation shows it already began."
        } else {
            "Submission may have occurred in an earlier segment. Use the saved conversation and the worktree as evidence; do not infer that the task never started."
        },
    )
}

fn timeout_note(run: &RunRecord) -> String {
    let budget = humantime::format_duration(std::time::Duration::from_secs(run.timeout_secs));
    format!(
        "The scheduler enforces a {budget} budget for this segment \
externally and may interrupt at any time. If you receive an interrupt or \
timeout notice before the final outcome is known, leave the worktree intact \
and, if you still can, write result.json with outcome needs_attention, \
summarizing what is done and what remains."
    )
}
