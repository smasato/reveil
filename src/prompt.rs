//! Instructions for isolated worktree execution and business-result reporting.

use std::borrow::Cow;

use crate::model::{RunRecord, Task};

/// Shell-quoted form for embedding user-configured values in commands.
/// Remote, branch, and path values come from config/run state and are
/// interpolated into `git fetch` / `wt` commands the agent will run.
fn sh(s: &str) -> Cow<'_, str> {
    if s.is_empty() {
        Cow::Borrowed("''")
    } else if s.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '/' | '_' | '-' | '.' | ':' | '=' | '@' | '+' | ',' | '%')
    }) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(format!("'{}'", s.replace('\'', "'\\''")))
    }
}

/// Prompt for a freshly started run segment.
pub fn initial(task: &Task, run: &RunRecord) -> String {
    let remote_ref = format!("refs/remotes/{}/{}", task.base_remote, task.base_branch);
    let fetch_refspec = format!("+refs/heads/{}:{remote_ref}", task.base_branch);
    format!(
        "\
You are running inside Herdr as scheduled reveil job {task_id} (run {run_id}). \
You work autonomously: a human reviews results afterwards and is NOT watching \
this conversation live. Ask for approval only through normal tool prompts; \
never assume an answer.\n\
\n\
## Workspace setup (mandatory, in this order)\n\
\n\
1. In {repo} run `git fetch -- {remote} {fetch_refspec}`. This must update the \
explicit remote-tracking ref used below, even if the repository has a narrow \
fetch refspec. If the fetch fails, STOP: do \
not fall back to a stale local ref and do not continue the task. Go straight \
to reporting with outcome \"failed\".\n\
2. Then run `wt switch --create {work_branch} --base {remote_ref} --no-cd` and note the \
worktree path wt prints. wt owns worktree placement, hooks, and cleanup — \
never use `git worktree`, `git branch -d`, or checkout commands in its place. \
If wt reports the branch or worktree already exists, STOP and report \
\"failed\" rather than reusing or deleting anything.\n\
3. Do ALL work — file edits, builds, tests, commits — exclusively inside the \
worktree wt returned, using absolute worktree paths or an explicit tool cwd. \
Changing a subprocess directory does not change this conversation's cwd. \
Keep omp in this parent run tab; never move or close it yourself. Never \
modify the primary checkout at {repo}.\n\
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
- failed: the task could not be carried out (setup failure, errors, abort).\n\
\n\
Write the report atomically (write a sibling temporary file, then rename it \
over the result path) as soon as the final outcome is known. If the outcome \
changes, replace it again. A missing or malformed file is recorded as unknown; \
never claim success without completing the task.\n\
\n\
{timeout_note}",
        task_id = task.id,
        run_id = run.id,
        repo = run.repo.display(),
        remote = sh(&task.base_remote),
        fetch_refspec = sh(&fetch_refspec),
        work_branch = sh(&run.branch),
        remote_ref = sh(&remote_ref),
        prompt = task.prompt,
        result_path = run.result_path.display(),
        timeout_note = timeout_note(run),
    )
}

/// Continue a saved conversation without replaying completed setup or work.
pub fn resume(
    run: &RunRecord,
    initial_prompt: &std::path::Path,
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
- Use wt to locate the exact run branch {work_branch} (from {repo}). If its \
worktree already exists, continue only there; do not repeat fetch/creation.\n\
- If the conversation establishes that initial setup was interrupted BEFORE \
the first worktree was created, finish the original setup: strict fetch first, \
then create that SAME run-unique branch with wt. Never create a second branch \
or a second worktree. If a previously created checkout is now missing or \
damaged, report \"failed\" instead of recreating it. If setup state is \
ambiguous, request human attention rather than guessing.\n\
- Never modify the primary checkout or move/close this parent run tab.\n\
- {timeout_note}\n\
- When the final outcome is known, atomically replace {result_path} with the \
same result schema as before:\n\
  {{\"outcome\": \"success\" | \"no_changes\" | \"needs_attention\" | \
\"failed\", \"summary\": \"...\", \"artifacts\": [\"...\"]}}\n\
  The last write wins; a missing or malformed file records the run as unknown.",
        run_id = run.id,
        task_id = run.task_id,
        segment = run.segment,
        work_branch = run.branch,
        repo = run.repo.display(),
        timeout_note = timeout_note(run),
        result_path = run.result_path.display(),
        initial_prompt = initial_prompt.display(),
        submission_evidence = if initial_not_submitted {
            "Scheduler evidence: the initial task prompt was never authorized for submission. Read the saved instructions and perform first-time setup if the conversation contains no intervening manual setup. Still inspect the exact branch first; never recreate an existing or lost checkout."
        } else {
            "Submission may have occurred in an earlier segment. Use the saved conversation and existing worktree as evidence; do not infer that setup never ran."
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_shell_values_remain_literal_arguments() {
        let literal = "a'b; printf injected; # $(printf substitution) `printf backtick`\n~/$HOME";
        let script = format!("printf '%s' {}", sh(literal));
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, literal.as_bytes());
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("printf '%s' {}", sh("~"))])
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"~");
    }
}
