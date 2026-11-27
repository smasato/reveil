//! Daemon-side worktree preparation and cleanup through git and wt.
//!
//! The daemon, not the agent, fetches the base branch, picks a run-unique
//! work branch and creates the worktree. Setup therefore never depends on
//! model behavior, and omp starts inside fresh code with that code's project
//! context. Commands run without a terminal: wt refuses unapproved project
//! hooks instead of prompting, and reveil never passes `--yes`.

use eyre::{Context, Result, bail, eyre};
use serde::Deserialize;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::OwnedMutexGuard;

/// Scheduled runs use the `<agent>/<unix seconds>-<slug>` shape of
/// interactive omp branches, so their pull requests look like the rest.
const BRANCH_PREFIX: &str = "omp";
const SLUG_LIMIT: usize = 40;
/// Names tried per run: the base name, then `-2` through `-100`.
const MAX_CANDIDATES: u32 = 100;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(600);
/// Pause before the single retry of a failed base fetch.
const FETCH_RETRY_DELAY: Duration = Duration::from_secs(10);

/// External programs, resolved through `PATH` unless a test substitutes them,
/// and the pause before retrying a failed base fetch.
#[derive(Clone, Debug)]
pub struct Tools {
    pub git: PathBuf,
    pub wt: PathBuf,
    pub fetch_retry_delay: Duration,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            git: "git".into(),
            wt: "wt".into(),
            fetch_retry_delay: FETCH_RETRY_DELAY,
        }
    }
}

/// Exclusive access to one repository's base refs.
///
/// Base fetches and task preflight checks hold it, so they never overlap:
/// two concurrent fetches of the same remote-tracking ref fail with
/// `cannot lock ref`, and preflight checks may fetch that ref themselves.
/// Waiters are served in order; the guard ends when dropped.
pub async fn repository_guard(repo: &Path) -> OwnedMutexGuard<()> {
    static GATES: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let gate = Arc::clone(
        GATES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(repo.to_path_buf())
            .or_default(),
    );
    gate.lock_owned().await
}

/// Branch-safe form of a task key. Distinct keys can share a slug (`a.b` and
/// `a-b`, or a common first 40 characters), so slugs alone are not unique.
pub fn branch_slug(task_id: &str) -> String {
    task_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .take(SLUG_LIMIT)
        .collect()
}

/// Work branch names in preference order for a run created at `seconds`.
pub fn branch_candidates(seconds: i64, task_id: &str) -> impl Iterator<Item = String> {
    let base = format!("{BRANCH_PREFIX}/{seconds}-{}", branch_slug(task_id));
    (1..=MAX_CANDIDATES).map(move |n| {
        if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        }
    })
}

/// Where a setup or cleanup command writes its evidence.
pub struct CommandFiles<'a> {
    /// Every command line, its output and exit status.
    pub log: &'a Path,
    /// wt's JSON result, kept apart from the log so it can be parsed.
    pub wt_output: &'a Path,
}

pub struct Prepared {
    pub branch: String,
    pub path: PathBuf,
}

/// The primary checkout and the remote branch a run starts from.
pub struct Base<'a> {
    pub repo: &'a Path,
    pub remote: &'a str,
    pub branch: &'a str,
}

/// Fetch the base branch, reserve a free work branch and create its worktree.
///
/// `reserve` claims a name durably and returns `false` when another run
/// already owns it. Names that exist locally or on the remote are skipped
/// before reserving, so a branch created outside reveil is never reused.
pub async fn prepare<F>(
    tools: &Tools,
    base: &Base<'_>,
    task_id: &str,
    seconds: i64,
    files: &CommandFiles<'_>,
    mut reserve: impl FnMut(String) -> F,
) -> Result<Prepared>
where
    F: Future<Output = Result<bool>>,
{
    let Base {
        repo,
        remote,
        branch: base_branch,
    } = *base;
    let remote_ref = format!("refs/remotes/{remote}/{base_branch}");
    let status = refresh_base(tools, base, files.log).await?;
    if !status.success() {
        bail!(
            "git fetch of {remote}/{base_branch} failed ({status}) after one retry; stale refs are never used. See {}",
            files.log.display()
        );
    }
    let mut branch = None;
    for candidate in branch_candidates(seconds, task_id) {
        if branch_exists(tools, repo, remote, &candidate, files.log).await? {
            continue;
        }
        if reserve(candidate.clone()).await? {
            branch = Some(candidate);
            break;
        }
    }
    let Some(branch) = branch else {
        bail!("no free work branch name after {MAX_CANDIDATES} candidates");
    };
    let status = run(
        &tools.wt,
        &[
            "switch".as_ref(),
            "--create".as_ref(),
            branch.as_ref(),
            "--base".as_ref(),
            remote_ref.as_ref(),
            "--no-cd".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        repo,
        files.log,
        Some(files.wt_output),
    )
    .await?;
    if !status.success() {
        bail!(
            "wt switch --create {branch} failed ({status}); unapproved hooks need `wt config approvals add`. See {}",
            files.log.display()
        );
    }
    #[derive(Deserialize)]
    struct Switched {
        path: PathBuf,
    }
    let switched: Switched = serde_json::from_slice(
        &std::fs::read(files.wt_output)
            .wrap_err_with(|| format!("read {}", files.wt_output.display()))?,
    )
    .wrap_err("wt switch did not report the worktree path")?;
    if !switched.path.is_absolute() || !switched.path.is_dir() {
        bail!(
            "wt switch reported an unusable worktree path {}",
            switched.path.display()
        );
    }
    Ok(Prepared {
        branch,
        path: switched.path,
    })
}

async fn branch_exists(
    tools: &Tools,
    repo: &Path,
    remote: &str,
    branch: &str,
    log: &Path,
) -> Result<bool> {
    let local = format!("refs/heads/{branch}");
    let status = run(
        &tools.git,
        &[
            "show-ref".as_ref(),
            "--verify".as_ref(),
            "--quiet".as_ref(),
            local.as_ref(),
        ],
        repo,
        log,
        None,
    )
    .await?;
    match status.code() {
        Some(0) => return Ok(true),
        Some(1) => {}
        _ => bail!("git show-ref {local} failed ({status})"),
    }
    let status = run(
        &tools.git,
        &[
            "ls-remote".as_ref(),
            "--exit-code".as_ref(),
            "--heads".as_ref(),
            remote.as_ref(),
            local.as_ref(),
        ],
        repo,
        log,
        None,
    )
    .await?;
    match status.code() {
        Some(0) => Ok(true),
        Some(2) => Ok(false),
        _ => bail!("git ls-remote {remote} {local} failed ({status})"),
    }
}

/// Fetch exactly `remote`/`branch` into its remote-tracking ref while holding
/// the repository guard.
async fn fetch_base(tools: &Tools, base: &Base<'_>, log: &Path) -> Result<ExitStatus> {
    for (field, value) in [("base_remote", base.remote), ("base_branch", base.branch)] {
        if value.starts_with('-') {
            bail!("{field} {value:?} must not start with '-'");
        }
    }
    let refspec = format!(
        "+refs/heads/{}:refs/remotes/{}/{}",
        base.branch, base.remote, base.branch
    );
    let _guard = repository_guard(base.repo).await;
    run(
        &tools.git,
        &[
            "fetch".as_ref(),
            "--".as_ref(),
            base.remote.as_ref(),
            refspec.as_ref(),
        ],
        base.repo,
        log,
        None,
    )
    .await
}

/// [`fetch_base`], retried once after `tools.fetch_retry_delay` when git
/// exits unsuccessfully. Such failures are often transient: git processes
/// outside reveil, such as an agent fetching in a run worktree, share the
/// primary checkout's refs and can hold the remote-tracking ref's lock, and
/// the network can drop briefly. The repository guard is released while
/// waiting.
async fn refresh_base(tools: &Tools, base: &Base<'_>, log: &Path) -> Result<ExitStatus> {
    let status = fetch_base(tools, base, log).await?;
    if status.success() {
        return Ok(status);
    }
    writeln!(
        append(log)?,
        "[retrying the fetch once in {:?}]",
        tools.fetch_retry_delay
    )?;
    tokio::time::sleep(tools.fetch_retry_delay).await;
    fetch_base(tools, base, log).await
}

/// Remove a successful run's worktree without forcing anything. Returns a
/// short description of what wt did with the branch.
///
/// `base`, when known, is fetched again first: the run's pull request was
/// usually merged after setup, and wt only recognizes a squash-merged branch
/// as integrated against an up-to-date remote ref. A failed refresh does not
/// stop the removal; it is noted in the result and the log.
pub async fn remove(
    tools: &Tools,
    repo: &Path,
    base: Option<&Base<'_>>,
    branch: &str,
    files: &CommandFiles<'_>,
) -> Result<String> {
    let mut note = "";
    if let Some(base) = base {
        let refreshed = tokio::time::timeout(CLEANUP_TIMEOUT, refresh_base(tools, base, files.log))
            .await
            .map_err(|_| eyre!("timed out"))
            .and_then(|status| status);
        if !matches!(refreshed, Ok(status) if status.success()) {
            if let Err(error) = &refreshed {
                writeln!(append(files.log)?, "[base refresh failed: {error:#}]")?;
            }
            note = "; base refresh failed, so wt judged it against the setup-time ref";
        }
    }
    let status = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        run(
            &tools.wt,
            &[
                "remove".as_ref(),
                "--foreground".as_ref(),
                "--format".as_ref(),
                "json".as_ref(),
                branch.as_ref(),
            ],
            repo,
            files.log,
            Some(files.wt_output),
        ),
    )
    .await
    .map_err(|_| eyre!("wt remove timed out after {CLEANUP_TIMEOUT:?}"))??;
    if !status.success() {
        bail!(
            "wt remove {branch} failed ({status}); worktree retained. See {}",
            files.log.display()
        );
    }
    #[derive(Deserialize)]
    struct Removed {
        branch_outcome: String,
    }
    let removed: Vec<Removed> = serde_json::from_slice(
        &std::fs::read(files.wt_output)
            .wrap_err_with(|| format!("read {}", files.wt_output.display()))?,
    )
    .wrap_err("wt remove did not report its result")?;
    let outcome = removed
        .first()
        .map(|entry| entry.branch_outcome.as_str())
        .unwrap_or("unknown");
    Ok(format!("worktree removed; branch {outcome}{note}"))
}

/// Environment variable set to `1` on every command run here, so a wt hook
/// can tell a run's worktree from one a person made and skip what only a
/// person needs, such as opening it in a terminal workspace.
const RUN_ENV: &str = "REVEIL_RUN";

/// Run one command non-interactively in `cwd`, appending its command line,
/// output and status to `log`. Output goes to files rather than pipes, so
/// background hook processes that inherit them cannot stall the daemon.
async fn run(
    program: &Path,
    arguments: &[&OsStr],
    cwd: &Path,
    log: &Path,
    stdout: Option<&Path>,
) -> Result<ExitStatus> {
    let mut sink = append(log)?;
    writeln!(
        sink,
        "$ {} {}",
        program.display(),
        arguments
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    )?;
    let out = match stdout {
        Some(path) => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .wrap_err_with(|| format!("open {}", path.display()))?,
        None => sink.try_clone()?,
    };
    let status = tokio::process::Command::new(program)
        .args(arguments)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(RUN_ENV, "1")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(sink.try_clone()?)
        .kill_on_drop(true)
        .spawn()
        .wrap_err_with(|| format!("execute {}", program.display()))?
        .wait()
        .await
        .wrap_err_with(|| format!("wait for {}", program.display()))?;
    writeln!(sink, "[{status}]")?;
    Ok(status)
}

fn append(path: &Path) -> Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .wrap_err_with(|| format!("open {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashSet, os::unix::fs::PermissionsExt};

    fn git(cwd: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A checkout whose `origin` holds `main` with one commit.
    fn repo_with_origin(root: &Path) -> PathBuf {
        let origin = root.join("origin.git");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        std::fs::write(repo.join("file"), "x\n").unwrap();
        git(&repo, &["add", "file"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        git(&repo, &["push", "-q", "origin", "main"]);
        repo
    }

    /// Stand-in for wt: `switch` creates the branch and a directory and
    /// prints wt's JSON; `remove` prints a deleted outcome. `fail` makes
    /// every call exit 1 the way an unapproved hook does without a TTY.
    fn fake_wt(root: &Path, fail: bool) -> PathBuf {
        let path = root.join(if fail { "wt-fail" } else { "wt-ok" });
        let script = if fail {
            "#!/bin/sh\necho 'Cannot prompt for approval in non-interactive environment' >&2\nexit 1\n".to_string()
        } else {
            r#"#!/bin/sh
cmd="$1"; shift
branch=""; base=""
while [ $# -gt 0 ]; do
  case "$1" in
    --create) branch="$2"; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --format) shift 2 ;;
    --*) shift ;;
    *) branch="$1"; shift ;;
  esac
done
dir="$PWD/../wt-$(printf %s "$branch" | tr / -)"
case "$cmd" in
  switch) git branch --no-track "$branch" "$base" >/dev/null && mkdir -p "$dir" && printf '{"path":"%s"}\n' "$dir" ;;
  remove) rm -rf "$dir" && printf '[{"branch":"%s","branch_outcome":"deleted"}]\n' "$branch" ;;
esac
"#
            .to_string()
        };
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn tools(wt: PathBuf) -> Tools {
        Tools {
            git: "git".into(),
            wt,
            fetch_retry_delay: Duration::ZERO,
        }
    }

    fn fetch_attempts(log: &Path) -> usize {
        std::fs::read_to_string(log)
            .unwrap()
            .matches(" fetch -- origin ")
            .count()
    }

    async fn prepare_in(
        root: &Path,
        repo: &Path,
        tools: &Tools,
        task: &str,
        seconds: i64,
        taken: &RefCell<HashSet<String>>,
    ) -> Result<Prepared> {
        let log = root.join(format!("{task}.log"));
        let output = root.join(format!("{task}.json"));
        let files = CommandFiles {
            log: &log,
            wt_output: &output,
        };
        let base = Base {
            repo,
            remote: "origin",
            branch: "main",
        };
        prepare(tools, &base, task, seconds, &files, |name| {
            let fresh = taken.borrow_mut().insert(name);
            async move { Ok(fresh) }
        })
        .await
    }

    #[tokio::test]
    async fn task_keys_sharing_a_slug_get_distinct_branches_in_the_same_second() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let tools = tools(fake_wt(root.path(), false));
        let taken = RefCell::new(HashSet::new());
        let long = "x".repeat(SLUG_LIMIT);
        let mut branches = Vec::new();
        for task in [
            "a.b",
            "a-b",
            &format!("{long}-first"),
            &format!("{long}-second"),
        ] {
            let prepared = prepare_in(root.path(), &repo, &tools, task, 1_791_000_000, &taken)
                .await
                .unwrap();
            assert!(prepared.path.is_dir());
            branches.push(prepared.branch);
        }
        assert_eq!(
            branches,
            [
                "omp/1791000000-a-b".to_string(),
                "omp/1791000000-a-b-2".to_string(),
                format!("omp/1791000000-{long}"),
                format!("omp/1791000000-{long}-2"),
            ]
        );
    }

    #[tokio::test]
    async fn names_existing_locally_or_on_the_remote_are_never_reused() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git(&repo, &["branch", "omp/1791000000-review"]);
        git(
            &repo,
            &[
                "push",
                "-q",
                "origin",
                "main:refs/heads/omp/1791000000-review-2",
            ],
        );
        let tools = tools(fake_wt(root.path(), false));
        let taken = RefCell::new(HashSet::new());
        let prepared = prepare_in(root.path(), &repo, &tools, "review", 1_791_000_000, &taken)
            .await
            .unwrap();
        assert_eq!(prepared.branch, "omp/1791000000-review-3");
    }

    #[tokio::test]
    async fn fetch_failure_stops_before_reserving_or_creating_anything() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        std::fs::remove_dir_all(root.path().join("origin.git")).unwrap();
        let tools = tools(fake_wt(root.path(), false));
        let taken = RefCell::new(HashSet::new());
        let error = prepare_in(root.path(), &repo, &tools, "review", 1, &taken)
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("git fetch"), "{error:#}");
        assert_eq!(fetch_attempts(&root.path().join("review.log")), 2);
        assert!(taken.borrow().is_empty());
        assert!(!root.path().join("wt-omp-1-review").exists());
    }

    #[tokio::test]
    async fn a_failed_fetch_is_retried_once_before_setup_gives_up() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        // git that fails its first call the way a concurrent fetch holding
        // the remote-tracking ref's lock does, then behaves normally.
        let flaky = root.path().join("git-flaky");
        let marker = root.path().join("failed-once");
        std::fs::write(
            &flaky,
            format!(
                "#!/bin/sh\nif [ ! -e '{0}' ]; then touch '{0}'; echo 'error: cannot lock ref' >&2; exit 1; fi\nexec git \"$@\"\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&flaky, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            git: flaky,
            ..tools(fake_wt(root.path(), false))
        };
        let taken = RefCell::new(HashSet::new());
        let prepared = prepare_in(root.path(), &repo, &tools, "review", 1, &taken)
            .await
            .unwrap();
        assert!(prepared.path.is_dir());
        assert_eq!(fetch_attempts(&root.path().join("review.log")), 2);
    }

    #[tokio::test]
    async fn base_fetch_waits_while_a_preflight_holds_the_repository() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let tools = tools(fake_wt(root.path(), false));
        let log = root.path().join("fetch.log");
        let base = Base {
            repo: &repo,
            remote: "origin",
            branch: "main",
        };
        let preflight = repository_guard(&repo).await;
        let waited =
            tokio::time::timeout(Duration::from_millis(300), fetch_base(&tools, &base, &log)).await;
        assert!(waited.is_err(), "the fetch must wait for the holder");
        assert!(!log.exists(), "git ran while the repository was held");
        drop(preflight);
        assert!(fetch_base(&tools, &base, &log).await.unwrap().success());
    }

    #[tokio::test]
    async fn refused_wt_setup_fails_with_its_log() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let tools = tools(fake_wt(root.path(), true));
        let taken = RefCell::new(HashSet::new());
        let error = prepare_in(root.path(), &repo, &tools, "review", 1, &taken)
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("wt switch"), "{error:#}");
        let log = std::fs::read_to_string(root.path().join("review.log")).unwrap();
        assert!(log.contains("Cannot prompt for approval"), "{log}");
    }

    #[tokio::test]
    async fn cleanup_reports_the_branch_outcome_or_the_failure() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let ok = tools(fake_wt(root.path(), false));
        let taken = RefCell::new(HashSet::new());
        let prepared = prepare_in(root.path(), &repo, &ok, "review", 1, &taken)
            .await
            .unwrap();
        let log = root.path().join("cleanup.log");
        let output = root.path().join("cleanup.json");
        let files = CommandFiles {
            log: &log,
            wt_output: &output,
        };
        let failing = tools(fake_wt(root.path(), true));
        assert!(
            remove(&failing, &repo, None, &prepared.branch, &files)
                .await
                .is_err()
        );
        assert!(
            prepared.path.is_dir(),
            "a failed cleanup keeps the worktree"
        );
        assert_eq!(
            remove(&ok, &repo, None, &prepared.branch, &files)
                .await
                .unwrap(),
            "worktree removed; branch deleted"
        );
        assert!(!prepared.path.exists());
    }

    #[tokio::test]
    async fn cleanup_refreshes_the_base_first_and_still_removes_when_that_fails() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let ok = tools(fake_wt(root.path(), false));
        let taken = RefCell::new(HashSet::new());
        let merged = prepare_in(root.path(), &repo, &ok, "merged", 1, &taken)
            .await
            .unwrap();
        let offline = prepare_in(root.path(), &repo, &ok, "offline", 1, &taken)
            .await
            .unwrap();
        // The pull request lands on origin after setup fetched the base.
        let other = root.path().join("other");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                root.path().join("origin.git").to_str().unwrap(),
                "other",
            ],
        );
        git(
            &other,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "squash merge",
            ],
        );
        git(&other, &["push", "-q", "origin", "main"]);
        let rev = |cwd: &Path, name: &str| {
            let output = std::process::Command::new("git")
                .args(["rev-parse", name])
                .current_dir(cwd)
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        let log = root.path().join("cleanup.log");
        let output = root.path().join("cleanup.json");
        let files = CommandFiles {
            log: &log,
            wt_output: &output,
        };
        let base = Base {
            repo: &repo,
            remote: "origin",
            branch: "main",
        };
        assert_eq!(
            remove(&ok, &repo, Some(&base), &merged.branch, &files)
                .await
                .unwrap(),
            "worktree removed; branch deleted"
        );
        assert_eq!(
            rev(&repo, "refs/remotes/origin/main"),
            rev(&other, "HEAD"),
            "wt must judge the branch against the merged base"
        );
        std::fs::remove_dir_all(root.path().join("origin.git")).unwrap();
        let removed = remove(&ok, &repo, Some(&base), &offline.branch, &files)
            .await
            .unwrap();
        assert!(
            removed.starts_with("worktree removed; branch deleted; base refresh failed"),
            "{removed}"
        );
        assert!(!offline.path.exists());
    }
}
