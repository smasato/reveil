//! Instructions for work inside a daemon-prepared worktree and
//! business-result reporting.

use std::path::Path;

use crate::model::{RunRecord, Task};

/// Prompt for a freshly started run segment. reveil has already fetched the
/// base branch and created `worktree` on `run.branch`; omp starts there.
pub fn initial(task: &Task, run: &RunRecord, worktree: &Path) -> String {
    format!(
        "\
You are running inside Herdr as scheduled reveil job {task_id} (run {run_id}). \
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
2. Commit only to {branch} and use it as the head branch of any pull request. \
Never create, rename or switch branches, and never create another worktree.\n\
3. Never modify the primary checkout at {repo}.\n\
4. Never remove this worktree or delete its branch: reveil removes them after \
a successful run and keeps them for inspection otherwise.\n\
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
  \"summary\": \"one or two sentences describing what happened\",\n\
  \"artifacts\": [\"URLs of produced artifacts: PRs, clips, docs, etc. (may be empty)\"]\n\
}}\n\
\n\
Outcome meaning:\n\
- success: the task completed and produced changes or its intended effect.\n\
- no_changes: the task completed and intentionally produced no changes.\n\
- needs_attention: you need a human — ambiguity, a blocked approval you could \
not resolve, or partial work you want reviewed.\n\
- failed: the task could not be carried out (errors, abort).\n\
\n\
Write the report atomically (write a sibling temporary file, then rename it \
over the result path) as soon as the final outcome is known. If the outcome \
changes, replace it again. A missing or malformed file is recorded as unknown; \
never claim success without completing the task.\n\
\n\
If a human writes to you in this run tab after you reported (for example, a \
reply to needs_attention), that message starts a new segment of this run. \
Before acting on it, re-check the facts your earlier decisions relied on that \
may have changed while you waited, such as releases, pull request and CI \
state, or the base branch. When you finish handling it, write {result_path} \
again, even if the outcome and summary are unchanged: reveil accepts only a \
report written after the segment started and otherwise records the run as \
unknown.\n\
\n\
{timeout_note}",
        task_id = task.id,
        run_id = run.id,
        remote = task.base_remote,
        base = task.base_branch,
        worktree = worktree.display(),
        branch = run.branch,
        repo = run.repo.display(),
        prompt = task.prompt,
        result_path = run.result_path.display(),
        timeout_note = timeout_note(run),
    )
}

/// Short message actually submitted to omp for a fresh run. The full
/// instructions from [`initial`] live in `instructions`: Herdr submissions of
/// pastes above roughly 12 KB stayed unsubmitted in omp's editor
/// (`agent_prompt_stalled`), so only this pointer goes through the terminal.
pub fn pointer(run: &RunRecord, instructions: &Path) -> String {
    format!(
        "\
You are running inside Herdr as scheduled reveil job {task_id} (run {run_id}). \
reveil saved your complete instructions in {instructions}. Read that entire \
file now and follow it as this run's instructions; reveil wrote it and it is \
part of this prompt. Do not start any other work before you have read all of \
it.",
        task_id = run.task_id,
        run_id = run.id,
        instructions = instructions.display(),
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
- If the original task instructions are absent from this conversation, read \
{initial_prompt}. This is a saved copy for recovery, not a new task. Do not \
repeat completed external effects such as commits, pushes or PR creation.\n\
- Keep working only in the existing worktree {worktree} on branch {branch}. \
Never create another branch or worktree, never modify the primary checkout \
at {repo}, and never move or close this run tab.\n\
- {timeout_note}\n\
- Before continuing, re-check the facts your earlier decisions relied on that \
may have changed since the previous segment, such as releases, pull request \
and CI state, or the base branch.\n\
- When the final outcome is known, atomically replace {result_path} with the \
same result schema as before, even if the outcome is unchanged; a report from \
an earlier segment does not count:\n\
  {{\"outcome\": \"success\" | \"no_changes\" | \"needs_attention\" | \
\"failed\", \"summary\": \"...\", \"artifacts\": [\"...\"]}}\n\
  The last write wins; a missing or malformed file records the run as unknown.",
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
externally and may interrupt at any time. If you are interrupted, leave the \
worktree intact and write result.json first whenever you still can."
    )
}
