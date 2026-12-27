//! Daemon-side worktree preparation and cleanup through git and wt.
//!
//! The daemon, not the agent, fetches the base branch, picks a run-unique
//! work branch and creates the worktree. Setup therefore never depends on
//! model behavior, and omp starts inside fresh code with that code's project
//! context. Commands run without a terminal: wt refuses unapproved project
//! hooks instead of prompting, and reveil never passes `--yes`.

use eyre::{Context, Result, bail, eyre};
use fs2::FileExt;
use globset::{Candidate, GlobBuilder, GlobSet};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{File, OpenOptions},
    future::Future,
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, SystemTime},
};
use tokio::{process::Command, sync::OwnedMutexGuard};

/// Scheduled runs use the `<agent>/<unix seconds>-<slug>` shape of
/// interactive omp branches, so their pull requests look like the rest.
const BRANCH_PREFIX: &str = "omp";
const SLUG_LIMIT: usize = 40;
/// Names tried per run: the base name, then `-2` through `-100`.
const MAX_CANDIDATES: u32 = 100;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(600);
const CLEANUP_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// Lines of wt's output quoted when it cannot create a worktree. wt ends with
/// the failed hook and a retry hint; the line above them is the hook's own
/// error. Few lines, because suspension reasons keep only a summary's start.
const SETUP_ERROR_LINES: usize = 3;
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
fn repository_gate(repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    Arc::clone(
        GATES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(repo.to_path_buf())
            .or_default(),
    )
}

pub async fn repository_guard(repo: &Path) -> OwnedMutexGuard<()> {
    repository_gate(repo).lock_owned().await
}

/// Acquire the repository guard immediately, returning `None` when another
/// fetch or check already holds it.
pub fn try_repository_guard(repo: &Path) -> Option<OwnedMutexGuard<()>> {
    repository_gate(repo).try_lock_owned().ok()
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

/// Fetch the base branch and return the exact commit to compare and check out.
pub async fn fetch_revision(tools: &Tools, base: &Base<'_>, log: &Path) -> Result<String> {
    fetch_revision_with_guard(tools, base, log, None).await
}

/// Deletes the per-fetch snapshot ref if `fetch_revision_with_guard` is
/// cancelled or timed out before its normal async cleanup finishes.
struct SnapshotGuard {
    git: PathBuf,
    repo: PathBuf,
    snapshot: Option<String>,
}

impl SnapshotGuard {
    fn new(git: &Path, repo: &Path, snapshot: String) -> Self {
        Self {
            git: git.to_path_buf(),
            repo: repo.to_path_buf(),
            snapshot: Some(snapshot),
        }
    }

    fn disarm(&mut self) {
        self.snapshot = None;
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        let Some(snapshot) = self.snapshot.take() else {
            return;
        };
        let git = self.git.clone();
        let repo = self.repo.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut command = Command::new(&git);
                command
                    .args(["update-ref", "-d", &snapshot])
                    .current_dir(&repo)
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                if let Ok(mut child) = command.spawn() {
                    let _ = tokio::time::timeout(CLEANUP_CHECK_TIMEOUT, child.wait()).await;
                }
            });
        }
    }
}

/// Like [`fetch_revision`], using an already-held repository guard for the
/// initial fetch so callers holding the guard do not deadlock on re-entry.
pub async fn fetch_revision_with_guard(
    tools: &Tools,
    base: &Base<'_>,
    log: &Path,
    guard: Option<OwnedMutexGuard<()>>,
) -> Result<String> {
    // Fetch into both refs in one request. Other git processes can change
    // the tracking ref or FETCH_HEAD before we read it; this ref is ours.
    let snapshot = format!("refs/reveil/fetch/{}", ulid::Ulid::generate());
    let mut cleanup = SnapshotGuard::new(&tools.git, base.repo, snapshot.clone());
    let revision = async {
        let status = refresh_base_with_guard(tools, base, log, Some(&snapshot), guard).await?;
        if !status.success() {
            bail!(
                "git fetch of {}/{} failed ({status}) after one retry; stale refs are never used. See {}",
                base.remote,
                base.branch,
                log.display()
            );
        }
        let commit = format!("{snapshot}^{{commit}}");
        let output = git_output(
            tools,
            &["rev-parse", "--verify", &commit],
            base.repo,
            log,
        )
        .await?;
        let mut revision = String::from_utf8(output)?;
        if revision.ends_with('\n') {
            revision.pop();
        }
        if !is_object_id(&revision) {
            bail!("git rev-parse did not report a full commit SHA");
        }
        Ok(revision)
    }
    .await;
    // A failed fetch can still have updated refs, so remove the snapshot on
    // failure as well. Keep the original error if both operations failed.
    let removed = run(
        &tools.git,
        &["update-ref".as_ref(), "-d".as_ref(), snapshot.as_ref()],
        base.repo,
        log,
        None,
    )
    .await;
    cleanup.disarm();
    let revision = revision?;
    let status = removed?;
    if !status.success() {
        bail!("git update-ref could not remove the fetch snapshot ({status})");
    }
    Ok(revision)
}

pub(crate) fn compile_sources(patterns: &[String]) -> Result<GlobSet> {
    let mut sources = GlobSet::builder();
    for pattern in patterns {
        sources.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .wrap_err_with(|| format!("invalid source glob {pattern:?}"))?,
        );
    }
    sources.build().wrap_err("compile source globs")
}

/// Compare two commit trees by repo-relative paths, never by the working copy.
pub(crate) async fn sources_unchanged(
    tools: &Tools,
    repo: &Path,
    previous: &str,
    revision: &str,
    patterns: &[String],
    log: &Path,
) -> Result<bool> {
    if !is_object_id(previous) || !is_object_id(revision) {
        bail!("source comparison requires full commit SHAs");
    }
    let sources = compile_sources(patterns)?;
    // Treat a rename as a deletion plus an addition: both paths matter, and
    // Git need not read file contents to detect renames.
    let output = git_output(
        tools,
        &[
            "diff-tree",
            "-r",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-relative",
            "--ignore-submodules=none",
            previous,
            revision,
            "--",
        ],
        repo,
        log,
    )
    .await?;
    let mut paths = output.split(|&byte| byte == b'\0');
    if paths.next_back() != Some(b"".as_slice()) {
        bail!("git diff-tree did not return NUL-terminated paths");
    }
    Ok(!paths.any(|path| sources.is_match_candidate(&Candidate::from_bytes(path))))
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Reserve a free work branch and create its worktree at `revision`.
///
/// `reserve` claims a name durably and returns `false` when another run
/// already owns it. Names that exist locally or on the remote are skipped
/// before reserving, so a branch created outside reveil is never reused.
pub async fn prepare<F>(
    tools: &Tools,
    base: &Base<'_>,
    revision: &str,
    task_id: &str,
    seconds: i64,
    files: &CommandFiles<'_>,
    mut reserve: impl FnMut(String) -> F,
) -> Result<Prepared>
where
    F: Future<Output = Result<bool>>,
{
    let Base { repo, remote, .. } = *base;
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
    let (command, sink) = logged_command(
        &tools.wt,
        &[
            "switch",
            "--create",
            branch.as_str(),
            "--base",
            revision,
            "--no-cd",
            "--format",
            "json",
        ],
        repo,
        files.log,
    )?;
    let start = sink.metadata()?.len();
    let status = wait_logged(command, sink, &tools.wt, Some(files.wt_output)).await?;
    if !status.success() {
        let mut reason = format!("wt switch --create {branch} failed ({status})");
        let tail = crate::preflight::output_tail(files.log, start, SETUP_ERROR_LINES)?;
        if !tail.is_empty() {
            reason.push_str(": ");
            reason.push_str(&tail);
        }
        bail!("{reason}; see {}", files.log.display());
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

/// Fetch the base into the tracking ref and any setup snapshot while holding
/// the repository guard.
async fn fetch_base(
    tools: &Tools,
    base: &Base<'_>,
    log: &Path,
    snapshot: Option<&str>,
    guard: Option<OwnedMutexGuard<()>>,
) -> Result<ExitStatus> {
    for (field, value) in [("base_remote", base.remote), ("base_branch", base.branch)] {
        if value.starts_with('-') {
            bail!("{field} {value:?} must not start with '-'");
        }
    }
    let source = format!("refs/heads/{}", base.branch);
    let refspec = format!("+{source}:refs/remotes/{}/{}", base.remote, base.branch);
    let snapshot_spec = snapshot.map(|snapshot| format!("+{source}:{snapshot}"));
    let args = [
        "fetch".as_ref(),
        "--".as_ref(),
        base.remote.as_ref(),
        refspec.as_ref(),
        snapshot_spec.as_deref().unwrap_or("").as_ref(),
    ];
    let args = if snapshot.is_some() {
        &args[..]
    } else {
        &args[..4]
    };
    let _guard = match guard {
        Some(guard) => guard,
        None => repository_guard(base.repo).await,
    };
    run(&tools.git, args, base.repo, log, None).await
}

/// [`fetch_base`], retried once after `tools.fetch_retry_delay` when git
/// exits unsuccessfully. Such failures are often transient: git processes
/// outside reveil, such as an agent fetching in a run worktree, share the
/// primary checkout's refs and can hold the remote-tracking ref's lock, and
/// the network can drop briefly. The repository guard is released while
/// waiting.
async fn refresh_base(
    tools: &Tools,
    base: &Base<'_>,
    log: &Path,
    snapshot: Option<&str>,
) -> Result<ExitStatus> {
    refresh_base_with_guard(tools, base, log, snapshot, None).await
}

async fn refresh_base_with_guard(
    tools: &Tools,
    base: &Base<'_>,
    log: &Path,
    snapshot: Option<&str>,
    guard: Option<OwnedMutexGuard<()>>,
) -> Result<ExitStatus> {
    let status = fetch_base(tools, base, log, snapshot, guard).await?;
    if status.success() {
        return Ok(status);
    }
    writeln!(
        append(log)?,
        "[retrying the fetch once in {:?}]",
        tools.fetch_retry_delay
    )?;
    tokio::time::sleep(tools.fetch_retry_delay).await;
    fetch_base(tools, base, log, snapshot, None).await
}

/// The checkout and its Git pointer must still be the ones reveil created,
/// not a replacement at the same branch and path.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CheckoutIdentity {
    repo_device: u64,
    repo_inode: u64,
    dir_device: u64,
    dir_inode: u64,
    git_device: u64,
    git_inode: u64,
    git_created: Option<SystemTime>,
}

impl CheckoutIdentity {
    pub(crate) fn read(repo: &Path, path: &Path) -> Result<Self> {
        let dir = std::fs::symlink_metadata(path)
            .wrap_err_with(|| format!("cannot read worktree path {}", path.display()))?;
        if !dir.is_dir() {
            bail!(
                "worktree path is not a directory or is a symlink: {}",
                path.display()
            );
        }
        let git = std::fs::symlink_metadata(path.join(".git"))
            .wrap_err("cannot read the worktree's Git pointer")?;
        if !git.is_file() {
            bail!("worktree is not a linked Git checkout");
        }
        let repo = std::fs::metadata(repo).wrap_err("cannot read the run's repository")?;
        if !repo.is_dir() {
            bail!("the run's repository is not a directory");
        }
        Ok(Self {
            repo_device: repo.dev(),
            repo_inode: repo.ino(),
            dir_device: dir.dev(),
            dir_inode: dir.ino(),
            git_device: git.dev(),
            git_inode: git.ino(),
            git_created: git.created().ok(),
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CleanupOwner {
    Recorded(CheckoutIdentity),
    /// v8 runs from before checkout identities were recorded. A Git pointer
    /// newer than the saved creation event cannot belong to that run.
    Legacy {
        recorded_at: i64,
    },
}

/// Before removal, a rejected attempt must release the lock immediately,
/// even if a concurrent fork briefly inherited its descriptor. After handoff
/// don't unlock until we have observed the foreground command exit.
pub(crate) struct CleanupLease(Option<File>);

impl CleanupLease {
    pub(crate) fn acquire(directory: &Path) -> Result<Self> {
        crate::paths::private_dir(directory)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("cleanup.lock"))
            .wrap_err("open the worktree cleanup lease")?;
        file.try_lock_exclusive().wrap_err(
            "a previous cleanup may still be running; wait for it to finish before retrying",
        )?;
        Ok(Self(Some(file)))
    }

    fn handoff(mut self) -> File {
        self.0.take().expect("cleanup lease is consumed only once")
    }
}

impl Drop for CleanupLease {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

pub(crate) struct Cleanup<'a> {
    pub repo: &'a Path,
    pub worktree: &'a Path,
    pub branch: &'a str,
    pub owner: CleanupOwner,
    /// Retained checkouts may contain private files added after the run.
    pub protect_ignored: bool,
}

struct Checkout {
    repo: PathBuf,
    path: PathBuf,
}

impl Cleanup<'_> {
    pub(crate) async fn check(&self, tools: &Tools, log: &Path) -> Result<()> {
        self.verify(tools, log).await.map(drop)
    }

    async fn verify(&self, tools: &Tools, log: &Path) -> Result<Checkout> {
        tokio::time::timeout(CLEANUP_CHECK_TIMEOUT, self.verify_checkout(tools, log))
            .await
            .wrap_err("timed out verifying worktree ownership and cleanliness")?
    }

    async fn verify_checkout(&self, tools: &Tools, log: &Path) -> Result<Checkout> {
        if !self.repo.is_absolute() || !self.worktree.is_absolute() || self.branch.is_empty() {
            bail!("run does not record an absolute repository, worktree path and branch");
        }
        let identity = CheckoutIdentity::read(self.repo, self.worktree)?;
        let owned = match self.owner {
            CleanupOwner::Recorded(expected) => identity == expected,
            CleanupOwner::Legacy { recorded_at } => identity.git_created.is_some_and(|created| {
                chrono::DateTime::<chrono::Utc>::from(created).timestamp_micros() <= recorded_at
            }),
        };
        if !owned {
            bail!(
                "worktree ownership cannot be confirmed; checkout or Git pointer was replaced or cannot be dated"
            );
        }
        let repo = std::fs::canonicalize(self.repo).wrap_err_with(|| {
            format!(
                "cannot resolve the run's repository {}",
                self.repo.display()
            )
        })?;
        let path =
            std::fs::canonicalize(self.worktree).wrap_err("cannot resolve the run's worktree")?;
        if path == repo {
            bail!("run worktree points to its base checkout; refusing removal");
        }
        let (repo_root, _, common) = cleanup_git_paths(tools, &repo, log).await?;
        let (root, git_dir, worktree_common) = cleanup_git_paths(tools, &path, log).await?;
        if repo_root != repo
            || root != path
            || worktree_common != common
            || git_dir.parent() != Some(common.join("worktrees").as_path())
        {
            bail!("worktree path or repository does not match the run's recorded checkout");
        }
        let backlink = std::fs::read(git_dir.join("gitdir"))
            .wrap_err("cannot read the repository's worktree registration")?;
        let backlink = Path::new(OsStr::from_bytes(
            backlink.strip_suffix(b"\n").unwrap_or(&backlink),
        ));
        if std::fs::canonicalize(git_dir.join(backlink))
            .ok()
            .as_deref()
            != Some(path.join(".git").as_path())
        {
            bail!("repository does not register this worktree path");
        }
        let head = cleanup_git(tools, &["symbolic-ref", "-q", "HEAD"], &path, log)
            .await
            .wrap_err("worktree is detached or its current branch cannot be verified")?;
        let expected = format!("refs/heads/{}\n", self.branch);
        if head != expected.as_bytes() {
            bail!(
                "worktree is no longer on the run's branch {}; restore the recorded checkout before retrying",
                self.branch
            );
        }
        for operation in [
            "locked",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-apply",
            "rebase-merge",
            "BISECT_START",
            "sequencer",
        ] {
            if git_dir.join(operation).try_exists()? {
                bail!(
                    "worktree is locked or has an unfinished Git operation ({operation}); resolve it before retrying"
                );
            }
        }
        let status = cleanup_git(
            tools,
            &[
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=normal",
                if self.protect_ignored {
                    "--ignored=matching"
                } else {
                    "--ignored=no"
                },
                "--ignore-submodules=none",
            ],
            &path,
            log,
        )
        .await
        .wrap_err("cannot check whether the worktree has local changes")?;
        if status.starts_with(b"!! ") {
            bail!("worktree contains ignored files; move them to a safe location before retrying");
        }
        if !status.is_empty() {
            bail!(
                "worktree has uncommitted or untracked changes; save or remove them before retrying"
            );
        }
        if CheckoutIdentity::read(self.repo, self.worktree)? != identity {
            bail!(
                "worktree or repository changed while its cleanup was being verified; inspect it before retrying"
            );
        }
        Ok(Checkout { repo, path })
    }
}

/// Using the paths Git resolved also detects moved, nested and foreign
/// checkouts. A worktree must have its own git-dir under this repo's common
/// directory, and the registration must point back to this checkout.
async fn cleanup_git_paths(
    tools: &Tools,
    path: &Path,
    log: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let output = cleanup_git(
        tools,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
        path,
        log,
    )
    .await
    .wrap_err_with(|| format!("cannot verify Git checkout {}", path.display()))?;
    let mut parts = output
        .strip_suffix(b"\n")
        .unwrap_or(&output)
        .split(|&byte| byte == b'\n');
    let mut next = || -> Result<PathBuf> {
        let raw = parts
            .next()
            .ok_or_else(|| eyre!("git did not report checkout paths"))?;
        let path = Path::new(OsStr::from_bytes(raw));
        if !path.is_absolute() {
            bail!("git did not report absolute checkout paths");
        }
        Ok(std::fs::canonicalize(path)?)
    };
    let paths = (next()?, next()?, next()?);
    if parts.next().is_some() {
        bail!("git reported ambiguous checkout paths");
    }
    Ok(paths)
}

fn local_checkout(command: &mut Command) {
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(key);
    }
    command.env("GIT_OPTIONAL_LOCKS", "0");
}

async fn cleanup_git(tools: &Tools, args: &[&str], cwd: &Path, log: &Path) -> Result<Vec<u8>> {
    let (mut command, sink) = logged_command(&tools.git, args, cwd, log)?;
    local_checkout(&mut command);
    git_stdout(command, sink, args[0], log).await
}

/// Recheck after the base refresh and target the verified path, never just
/// the branch name. wt keeps unmerged branches and independently refuses
/// dirty worktrees. The lease follows wt through daemon shutdown/restart.
pub(crate) async fn remove(
    tools: &Tools,
    cleanup: &Cleanup<'_>,
    base: Option<&Base<'_>>,
    files: &CommandFiles<'_>,
    lease: CleanupLease,
    authorize: impl Future<Output = Result<()>>,
) -> Result<String> {
    let mut note = "";
    if let Some(base) = base {
        let checked = cleanup.verify(tools, files.log).await?;
        let base = Base {
            repo: &checked.repo,
            remote: base.remote,
            branch: base.branch,
        };
        let refreshed =
            tokio::time::timeout(CLEANUP_TIMEOUT, refresh_base(tools, &base, files.log, None))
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
    authorize.await?;
    let checked = cleanup.verify(tools, files.log).await?;
    let args = [
        OsStr::new("remove"),
        OsStr::new("--foreground"),
        OsStr::new("--format"),
        OsStr::new("json"),
        OsStr::new("--"),
        checked.path.as_os_str(),
    ];
    let (mut command, sink) = logged_command(&tools.wt, &args, &checked.repo, files.log)?;
    local_checkout(&mut command);
    // A nonterminal, empty stdin keeps the file lock held even if the
    // daemon dies while wt or one of its foreground hooks is still running.
    let lease = lease.handoff();
    command.stdin(Stdio::from(lease.try_clone()?));
    let status = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        wait_logged(command, sink, &tools.wt, Some(files.wt_output)),
    )
    .await
    .wrap_err("wt remove timed out")??;
    // On timeout or cancellation the child may still hold stdin. Only a
    // confirmed exit (including nonzero) makes an immediate retry safe.
    let _ = lease.unlock();
    if !status.success() {
        bail!("wt remove failed ({status}); see {}", files.log.display());
    }
    match std::fs::symlink_metadata(&checked.path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => bail!(
            "wt reported success but the worktree path still exists; inspect it before retrying"
        ),
        Err(error) => return Err(error).wrap_err("cannot verify that wt removed the worktree"),
    }
    #[derive(Deserialize)]
    struct Removed {
        branch_outcome: String,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Removal {
        Single(Removed),
        Multiple(Vec<Removed>),
    }
    let removed: Removal = serde_json::from_slice(
        &std::fs::read(files.wt_output)
            .wrap_err_with(|| format!("read {}", files.wt_output.display()))?,
    )
    .wrap_err("wt remove did not report its result")?;
    let outcome = match &removed {
        Removal::Single(entry) => &entry.branch_outcome,
        Removal::Multiple(entries) => match entries.as_slice() {
            [entry] => &entry.branch_outcome,
            _ => bail!("wt remove did not report one worktree result"),
        },
    };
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
    let (command, sink) = logged_command(program, arguments, cwd, log)?;
    wait_logged(command, sink, program, stdout).await
}

async fn wait_logged(
    mut command: Command,
    mut sink: File,
    program: &Path,
    stdout: Option<&Path>,
) -> Result<ExitStatus> {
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
    let status = command
        .stdout(out)
        .spawn()
        .wrap_err_with(|| format!("execute {}", program.display()))?
        .wait()
        .await
        .wrap_err_with(|| format!("wait for {}", program.display()))?;
    writeln!(sink, "[{status}]")?;
    Ok(status)
}

/// Capture stdout only for local git plumbing; stderr stays in the log.
async fn git_output(tools: &Tools, args: &[&str], repo: &Path, log: &Path) -> Result<Vec<u8>> {
    let (command, sink) = logged_command(&tools.git, args, repo, log)?;
    git_stdout(command, sink, args[0], log).await
}

async fn git_stdout(
    mut command: Command,
    mut sink: File,
    subcommand: &str,
    log: &Path,
) -> Result<Vec<u8>> {
    let output = command
        .stdout(Stdio::piped())
        .spawn()
        .wrap_err("execute git")?
        .wait_with_output()
        .await
        .wrap_err("wait for git")?;
    writeln!(sink, "[{}]", output.status)?;
    if !output.status.success() {
        bail!(
            "git {} failed ({}); see {}",
            subcommand,
            output.status,
            log.display()
        );
    }
    Ok(output.stdout)
}

fn logged_command(
    program: &Path,
    arguments: &[impl AsRef<OsStr>],
    cwd: &Path,
    log: &Path,
) -> Result<(Command, File)> {
    let mut sink = append(log)?;
    writeln!(
        sink,
        "$ {} {}",
        program.display(),
        arguments
            .iter()
            .map(|argument| argument.as_ref().to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    )?;
    let mut command = Command::new(program);
    command
        .args(arguments)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(RUN_ENV, "1")
        .stdin(Stdio::null())
        .stderr(sink.try_clone()?)
        .kill_on_drop(true);
    Ok((command, sink))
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
pub(crate) mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        collections::HashSet,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    };

    fn git_command(cwd: &Path) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    fn git(cwd: &Path, args: &[impl AsRef<OsStr> + std::fmt::Debug]) {
        let status = git_command(cwd)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn git_revision(repo: &Path, name: &str) -> String {
        let output = git_command(repo)
            .args(["rev-parse", name])
            .output()
            .unwrap();
        assert!(output.status.success(), "git rev-parse {name}");
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn commit(repo: &Path, message: &str) {
        git(
            repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                message,
            ],
        );
    }

    /// A checkout whose `origin` holds `main` with one commit.
    pub(crate) fn repo_with_origin(root: &Path) -> PathBuf {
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
        commit(&repo, "init");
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
  remove)
    case "$branch" in "${PWD%/*}"/wt-*) ;; *) exit 1 ;; esac
    rm -rf "$branch" && printf '[{"branch_outcome":"deleted"}]\n'
    ;;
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
        let revision = fetch_revision(tools, &base, &log).await?;
        prepare(tools, &base, &revision, task, seconds, &files, |name| {
            let fresh = taken.borrow_mut().insert(name);
            async move { Ok(fresh) }
        })
        .await
    }

    #[tokio::test]
    async fn sources_match_additions_deletions_and_both_rename_paths() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let tools = Tools::default();
        let log = root.path().join("sources.log");
        let previous = git_revision(&repo, "HEAD");
        let old_path = "src/nested/old name.rs";
        let new_path = "new name.rs";
        std::fs::create_dir_all(repo.join("src/nested")).unwrap();
        std::fs::write(repo.join(old_path), "source\n").unwrap();
        git(&repo, &["add", "--", old_path]);
        commit(&repo, "add source");
        let added = git_revision(&repo, "HEAD");
        git(&repo, &["mv", "--", old_path, new_path]);
        commit(&repo, "rename source");
        let renamed = git_revision(&repo, "HEAD");
        git(&repo, &["rm", "--", new_path]);
        commit(&repo, "delete source");
        let deleted = git_revision(&repo, "HEAD");

        for (before, after, pattern, unchanged) in [
            (&previous, &added, "src/*.rs", true),
            (&previous, &added, "src/**/*.rs", false),
            (&previous, &added, "docs/**", true),
            (&added, &renamed, old_path, false),
            (&added, &renamed, new_path, false),
            (&renamed, &deleted, new_path, false),
        ] {
            assert_eq!(
                sources_unchanged(&tools, &repo, before, after, &[pattern.into()], &log)
                    .await
                    .unwrap(),
                unchanged,
                "{before}..{after} with sources {pattern:?}"
            );
        }
    }

    #[tokio::test]
    async fn source_paths_are_matched_as_bytes() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let previous = git_revision(&repo, "HEAD");
        let blob = git_revision(&repo, "HEAD:file");
        // Put this path straight into the index: not every filesystem permits
        // a non-UTF-8 name, but Git trees can contain one.
        git(
            &repo,
            &[
                "update-index".as_ref(),
                "--add".as_ref(),
                "--cacheinfo".as_ref(),
                "100644".as_ref(),
                blob.as_ref(),
                OsStr::from_bytes(b"source name\n\xff.rs"),
            ],
        );
        commit(&repo, "add a non-UTF-8 path");
        assert!(
            !sources_unchanged(
                &Tools::default(),
                &repo,
                &previous,
                &git_revision(&repo, "HEAD"),
                &["source name\n?.rs".into()],
                &root.path().join("sources.log"),
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn a_missing_previous_commit_cannot_skip_a_run() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let previous = git_revision(&repo, "HEAD");
        std::fs::write(repo.join("file"), "updated\n").unwrap();
        git(&repo, &["add", "file"]);
        commit(&repo, "update source");
        git(&repo, &["push", "-q", "origin", "main"]);
        let origin = format!("file://{}", root.path().join("origin.git").display());
        git(
            root.path(),
            &["clone", "-q", "--depth=1", &origin, "shallow"],
        );
        let shallow = root.path().join("shallow");
        assert!(
            sources_unchanged(
                &Tools::default(),
                &shallow,
                &previous,
                &git_revision(&shallow, "HEAD"),
                &["file".into()],
                &root.path().join("sources.log"),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn prepare_uses_the_compared_commit_after_the_base_ref_moves() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let tools = tools(fake_wt(root.path(), false));
        let log = root.path().join("setup.log");
        let output = root.path().join("wt-switch.json");
        let base = Base {
            repo: &repo,
            remote: "origin",
            branch: "main",
        };
        let previous = git_revision(&repo, "HEAD");
        std::fs::write(repo.join("unrelated"), "x\n").unwrap();
        git(&repo, &["add", "unrelated"]);
        commit(&repo, "add unrelated file");
        git(&repo, &["push", "-q", "origin", "main"]);
        let revision = fetch_revision(&tools, &base, &log).await.unwrap();
        assert_eq!(revision, git_revision(&repo, "HEAD"));
        assert!(
            sources_unchanged(&tools, &repo, &previous, &revision, &["file".into()], &log)
                .await
                .unwrap()
        );

        std::fs::write(repo.join("file"), "updated\n").unwrap();
        git(&repo, &["add", "file"]);
        commit(&repo, "update source");
        git(&repo, &["push", "-q", "origin", "main"]);
        assert_ne!(revision, git_revision(&repo, "refs/remotes/origin/main"));

        let prepared = prepare(
            &tools,
            &base,
            &revision,
            "review",
            1,
            &CommandFiles {
                log: &log,
                wt_output: &output,
            },
            |_| async { Ok(true) },
        )
        .await
        .unwrap();
        assert_eq!(git_revision(&repo, &prepared.branch), revision);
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
        let waited = tokio::time::timeout(
            Duration::from_millis(300),
            fetch_revision(&tools, &base, &log),
        )
        .await;
        assert!(waited.is_err(), "the fetch must wait for the holder");
        assert!(!log.exists(), "git ran while the repository was held");
        drop(preflight);
        assert_eq!(
            fetch_revision(&tools, &base, &log).await.unwrap(),
            git_revision(&repo, "HEAD")
        );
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
        assert_eq!(
            format!("{error:#}"),
            format!(
                "wt switch --create omp/1-review failed (exit status: 1): Cannot prompt for approval in non-interactive environment; see {}",
                root.path().join("review.log").display()
            )
        );
    }

    #[tokio::test]
    async fn failed_wt_hook_is_reported_by_its_own_error() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = root.path().join("wt-hook-fail");
        std::fs::write(
            &wt,
            "#!/bin/sh\ncat >&2 <<'END'\nRunning pre-start project:install\n  mise run install\nsh: mise: command not found\n✗ pre-start project:install failed (exit code 127)\n↳ To retry setup, run wt hook pre-start\nEND\nexit 4\n",
        )
        .unwrap();
        std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o755)).unwrap();
        let taken = RefCell::new(HashSet::new());
        let error = prepare_in(root.path(), &repo, &tools(wt), "review", 1, &taken)
            .await
            .err()
            .unwrap();
        let message = format!("{error:#}");
        assert!(
            message.starts_with(
                "wt switch --create omp/1-review failed (exit status: 4): sh: mise: command not found / ✗ pre-start project:install failed (exit code 127) / "
            ),
            "{message}"
        );
        assert!(!message.contains("approvals"), "{message}");
    }

    #[tokio::test]
    async fn silent_wt_failure_still_names_its_status_and_log() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let taken = RefCell::new(HashSet::new());
        let error = prepare_in(
            root.path(),
            &repo,
            &tools("/usr/bin/false".into()),
            "review",
            1,
            &taken,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "wt switch --create omp/1-review failed (exit status: 1); see {}",
                root.path().join("review.log").display()
            )
        );
    }

    fn link_prepared<'a>(repo: &'a Path, prepared: &'a Prepared) -> Cleanup<'a> {
        // Only fixture setup: the stand-in wt creates the branch and an
        // empty dir, so give cleanup a real linked Git checkout to verify.
        std::fs::remove_dir(&prepared.path).unwrap();
        git(
            repo,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "-q",
                "--",
                prepared.path.to_str().unwrap(),
                &prepared.branch,
            ],
        );
        Cleanup {
            repo,
            worktree: &prepared.path,
            branch: &prepared.branch,
            owner: CleanupOwner::Recorded(CheckoutIdentity::read(repo, &prepared.path).unwrap()),
            protect_ignored: false,
        }
    }

    #[test]
    fn rejected_cleanup_releases_the_lease_but_running_wt_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let lease = CleanupLease::acquire(dir.path()).unwrap();
        let inherited = lease.0.as_ref().unwrap().try_clone().unwrap();
        drop(lease);

        // A descriptor inherited before exec must not block the next retry.
        let wt_stdin = CleanupLease::acquire(dir.path()).unwrap().handoff();
        drop(inherited);
        let blocked = CleanupLease::acquire(dir.path()).err().unwrap();
        assert!(
            blocked
                .to_string()
                .contains("previous cleanup may still be running")
        );
        drop(wt_stdin);

        // Handing the lease off leaves it locked until every descriptor is
        // closed. A process another test is spawning may hold a copy until it
        // calls exec, so wait for that instead of expecting it at once.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while let Err(error) = CleanupLease::acquire(dir.path()) {
            assert!(std::time::Instant::now() < deadline, "{error:#}");
            std::thread::sleep(Duration::from_millis(1));
        }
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
        let cleanup = link_prepared(&repo, &prepared);
        let lease = || CleanupLease::acquire(root.path()).unwrap();
        let failing = tools(fake_wt(root.path(), true));
        let first = lease();
        let _inherited = first.0.as_ref().unwrap().try_clone().unwrap();
        let error = remove(&failing, &cleanup, None, &files, first, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("wt remove failed"), "{error:#}");
        assert!(
            prepared.path.is_dir(),
            "a failed cleanup keeps the worktree"
        );
        assert_eq!(
            remove(&ok, &cleanup, None, &files, lease(), async { Ok(()) })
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
        let merged_cleanup = link_prepared(&repo, &merged);
        let offline_cleanup = link_prepared(&repo, &offline);
        let lease = || CleanupLease::acquire(root.path()).unwrap();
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
            remove(&ok, &merged_cleanup, Some(&base), &files, lease(), async {
                Ok(())
            })
            .await
            .unwrap(),
            "worktree removed; branch deleted"
        );
        assert_eq!(
            git_revision(&repo, "refs/remotes/origin/main"),
            git_revision(&other, "HEAD"),
            "wt must judge the branch against the merged base"
        );
        std::fs::remove_dir_all(root.path().join("origin.git")).unwrap();
        let removed = remove(&ok, &offline_cleanup, Some(&base), &files, lease(), async {
            Ok(())
        })
        .await
        .unwrap();
        assert!(
            removed.starts_with("worktree removed; branch deleted; base refresh failed"),
            "{removed}"
        );
        assert!(!offline.path.exists());
    }

    #[tokio::test]
    async fn cancelling_fetch_revision_after_fetch_removes_its_snapshot_ref() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let marker = root.path().join("in-rev-parse");
        let wrapper = root.path().join("stall-rev-parse-git.sh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"rev-parse\" ]; then\n  : > '{}'\n  exec sleep 30\nfi\nexec git \"$@\"\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            git: wrapper,
            ..Tools::default()
        };
        let log = root.path().join("fetch.log");
        let repo_for_task = repo.clone();
        let task = tokio::spawn(async move {
            let base = Base {
                repo: &repo_for_task,
                remote: "origin",
                branch: "main",
            };
            let guard = try_repository_guard(&repo_for_task);
            fetch_revision_with_guard(&tools, &base, &log, guard).await
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "git rev-parse was never reached"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let snapshot_refs = || {
            let output = std::process::Command::new("git")
                .args(["for-each-ref", "--format=%(refname)", "refs/reveil/fetch"])
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        assert!(
            !snapshot_refs().trim().is_empty(),
            "fetch should have created a temporary snapshot ref before rev-parse"
        );

        task.abort();
        let _ = task.await;

        let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !snapshot_refs().trim().is_empty() {
            assert!(
                tokio::time::Instant::now() < cleanup_deadline,
                "cancelling fetch_revision must delete its refs/reveil/fetch/* snapshot ref"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
