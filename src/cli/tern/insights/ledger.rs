//! The usage of the sessions Insights shows.
//!
//! Reading every transcript takes long enough to be felt, so one thread
//! reads them and the dashboard only looks at what that thread has finished.
//! A session is read again only when one of its transcripts changed. What
//! finished runs spent is also kept in a file beside the database, so the
//! next launch starts with it. A report that is made once has no later look
//! to show a reading in, so it reads the transcripts itself: [`read_now`].

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};

use eyre::{Context, Result, eyre};
use serde::{Deserialize, Serialize, Serializer};

use super::usage::{self, Line, Stamp};

/// Format of the saved file. A file of another format is read as none.
const VERSION: u32 = 1;

/// A session whose usage is wanted.
pub(super) struct Want {
    pub transcript: PathBuf,
    /// The run has not ended, so omp is still writing.
    pub live: bool,
}

/// What is known of a session's usage.
pub(super) enum Reading<'a> {
    Known(&'a [Line]),
    /// The transcript is gone or cannot be read.
    Unavailable,
    /// Nobody has looked yet.
    Pending,
}

#[derive(Serialize, Deserialize)]
struct Session {
    /// The transcripts as they were when read; none when the session's own
    /// is gone.
    files: Vec<Stamp>,
    /// What they record, unless they could not be read.
    lines: Option<Vec<Line>>,
    #[serde(skip)]
    live: bool,
}

impl Session {
    /// Whether the saved file holds the session: its run has ended and its
    /// usage is read.
    fn settled(&self) -> bool {
        !self.live && self.lines.is_some()
    }
}

/// Sessions by their own transcript.
#[derive(Default)]
pub(super) struct Sessions(HashMap<PathBuf, Session>);

impl Sessions {
    pub fn reading(&self, transcript: &Path) -> Reading<'_> {
        match self.0.get(transcript) {
            Some(Session {
                lines: Some(lines), ..
            }) => Reading::Known(lines),
            Some(_) => Reading::Unavailable,
            None => Reading::Pending,
        }
    }
}

#[derive(Deserialize)]
struct Saved {
    version: u32,
    sessions: HashMap<PathBuf, Session>,
}

#[derive(Serialize)]
struct Saving<'a> {
    version: u32,
    sessions: Settled<'a>,
}

/// The settled sessions, written as [`Saved`] reads them.
struct Settled<'a>(&'a Sessions);

impl Serialize for Settled<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.0.iter().filter(|(_, session)| session.settled()))
    }
}

pub(super) struct Ledger {
    sessions: Arc<Mutex<Sessions>>,
    wanted: mpsc::Sender<Vec<Want>>,
}

impl Ledger {
    /// Start from what `cache` remembers, with a reader that keeps the
    /// sessions and `cache` current.
    pub fn open(cache: PathBuf) -> Result<Self> {
        let sessions = Arc::new(Mutex::new(load(&cache)));
        let (wanted, inbox) = mpsc::channel::<Vec<Want>>();
        let shared = Arc::clone(&sessions);
        std::thread::Builder::new()
            .name("insights-usage".into())
            .spawn(move || {
                while let Ok(mut latest) = inbox.recv() {
                    // Only the newest request says what the dashboard shows.
                    while let Ok(newer) = inbox.try_recv() {
                        latest = newer;
                    }
                    pass(&shared, &latest, &cache);
                }
            })
            .wrap_err("start the usage reader")?;
        Ok(Self { sessions, wanted })
    }

    /// Ask for the usage of `wanted` and of no other session, without
    /// waiting for it.
    pub fn request(&self, wanted: Vec<Want>) -> Result<()> {
        self.wanted
            .send(wanted)
            .map_err(|_| eyre!("the usage reader stopped"))
    }

    /// Look at what is read so far.
    pub fn read<R>(&self, look: impl FnOnce(&Sessions) -> R) -> R {
        look(&lock(&self.sessions))
    }
}

/// What `cache` remembers, brought up to date with `wanted` before this
/// returns. No session is left pending: one whose transcript is gone is
/// unavailable at once.
pub(super) fn read_now(
    cache: &Path,
    wanted: &[Want],
    dashboard_since: chrono::DateTime<chrono::Utc>,
) -> Sessions {
    if wanted.is_empty() {
        return Sessions::default();
    }
    let sessions = Mutex::new(load(cache));
    // A narrower CLI window should neither scan nor evict the dashboard's
    // recent transcripts. This cutoff only applies to unused cache entries.
    let since = dashboard_since
        .timestamp_nanos_opt()
        .and_then(|t| u64::try_from(t).ok());
    refresh(&sessions, wanted, cache, since);
    sessions
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
}

fn lock(sessions: &Mutex<Sessions>) -> MutexGuard<'_, Sessions> {
    sessions.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bring `sessions` up to date with `wanted`, forget every other session,
/// and write `cache` again when what it holds changed.
fn pass(sessions: &Mutex<Sessions>, wanted: &[Want], cache: &Path) {
    refresh(sessions, wanted, cache, None);
}

fn refresh(sessions: &Mutex<Sessions>, wanted: &[Want], cache: &Path, keep_since: Option<u64>) {
    let mut stale = false;
    for want in wanted {
        let files = usage::files(&want.transcript).ok().flatten();
        let current = match lock(sessions).0.get_mut(&want.transcript) {
            Some(session) if files.as_ref() == Some(&session.files) => {
                let settled = session.settled();
                session.live = want.live;
                stale |= settled != session.settled();
                true
            }
            _ => false,
        };
        if current {
            continue;
        }
        // Read without the lock: the dashboard must never wait for a file.
        let lines = files
            .as_deref()
            .and_then(|files| usage::read(&want.transcript, files).ok());
        let session = Session {
            files: files.unwrap_or_default(),
            lines,
            live: want.live,
        };
        stale |= session.settled();
        let replaced = lock(sessions).0.insert(want.transcript.clone(), session);
        stale |= replaced.is_some_and(|session| session.settled());
    }
    let keep: HashSet<&Path> = wanted
        .iter()
        .map(|want| want.transcript.as_path())
        .collect();
    let saving = {
        let mut sessions = lock(sessions);
        sessions.0.retain(|transcript, session| {
            let kept = keep.contains(transcript.as_path())
                || keep_since
                    .is_some_and(|since| session.files.iter().any(|file| file.modified >= since));
            stale |= !kept && session.settled();
            kept
        });
        stale.then(|| {
            serde_json::to_vec(&Saving {
                version: VERSION,
                sessions: Settled(&sessions),
            })
        })
    };
    // The file only spares the next launch a reading, and a state directory
    // that cannot be written still shows what was read.
    if let Some(Ok(text)) = saving
        && let Err(error) = save(cache, &text)
    {
        tracing::debug!(cache = %cache.display(), %error, "usage not saved");
    }
}

/// What `cache` remembers. A file that is missing, damaged or of another
/// format costs only a reading of every transcript.
fn load(cache: &Path) -> Sessions {
    let saved = std::fs::read(cache)
        .ok()
        .and_then(|text| serde_json::from_slice::<Saved>(&text).ok())
        .filter(|saved| saved.version == VERSION);
    Sessions(saved.map(|saved| saved.sessions).unwrap_or_default())
}

fn save(cache: &Path, text: &[u8]) -> std::io::Result<()> {
    // Renamed into place, so another dashboard never reads half a file.
    let partial = cache.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(text)?;
    drop(file);
    std::fs::rename(&partial, cache)
}

#[cfg(test)]
mod tests {
    use super::super::usage::fixtures::reply;
    use super::*;
    use serde_json::json;

    fn want(transcript: &Path, live: bool) -> Want {
        Want {
            transcript: transcript.to_owned(),
            live,
        }
    }

    /// The dollars `sessions` knows the session at `transcript` spent.
    fn spent(sessions: &Mutex<Sessions>, transcript: &Path) -> Result<f64, &'static str> {
        match lock(sessions).reading(transcript) {
            Reading::Known(lines) => Ok(lines.iter().map(|line| line.spend.cost).sum()),
            Reading::Unavailable => Err("unavailable"),
            Reading::Pending => Err("pending"),
        }
    }

    #[test]
    fn a_session_is_read_again_only_when_a_transcript_changed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("usage.json");
        let transcript = dir.path().join("session.jsonl");
        std::fs::write(&transcript, reply("anthropic/main", 100, 1.5)).unwrap();
        let sessions = Mutex::new(Sessions::default());
        assert_eq!(spent(&sessions, &transcript), Err("pending"));

        pass(&sessions, &[want(&transcript, false)], &cache);
        assert_eq!(spent(&sessions, &transcript), Ok(1.5));

        // Other content of the same length at the same time: not opened.
        let modified = std::fs::metadata(&transcript).unwrap().modified().unwrap();
        std::fs::write(&transcript, reply("anthropic/main", 100, 2.5)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        pass(&sessions, &[want(&transcript, false)], &cache);
        assert_eq!(spent(&sessions, &transcript), Ok(1.5));

        // The advisor answered.
        let beside = transcript.with_extension("");
        std::fs::create_dir(&beside).unwrap();
        std::fs::write(
            beside.join("__advisor.jsonl"),
            reply("openai/advisor", 100, 0.5),
        )
        .unwrap();
        pass(&sessions, &[want(&transcript, false)], &cache);
        assert_eq!(spent(&sessions, &transcript), Ok(3.0));
    }

    #[test]
    fn only_what_finished_runs_spent_is_remembered_for_the_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("usage.json");
        let done = dir.path().join("done.jsonl");
        let running = dir.path().join("running.jsonl");
        std::fs::write(&done, reply("anthropic/main", 100, 1.5)).unwrap();
        std::fs::write(&running, reply("anthropic/main", 100, 0.5)).unwrap();
        let sessions = Mutex::new(Sessions::default());

        // omp is still writing: shown, and nothing is saved.
        pass(&sessions, &[want(&running, true)], &cache);
        assert_eq!(spent(&sessions, &running), Ok(0.5));
        assert!(!cache.exists());

        pass(
            &sessions,
            &[want(&done, false), want(&running, true)],
            &cache,
        );
        let next = Mutex::new(load(&cache));
        assert_eq!(spent(&next, &done), Ok(1.5));
        assert_eq!(spent(&next, &running), Err("pending"));

        // The run ended without another word.
        pass(
            &sessions,
            &[want(&done, false), want(&running, false)],
            &cache,
        );
        assert_eq!(spent(&Mutex::new(load(&cache)), &running), Ok(0.5));

        // Its transcript was removed, and the other run is no longer shown.
        std::fs::remove_file(&running).unwrap();
        pass(&sessions, &[want(&running, false)], &cache);
        assert_eq!(spent(&sessions, &running), Err("unavailable"));
        assert_eq!(spent(&sessions, &done), Err("pending"));
        let next = Mutex::new(load(&cache));
        assert_eq!(spent(&next, &running), Err("pending"));
        assert_eq!(spent(&next, &done), Err("pending"));
    }

    #[test]
    fn a_cache_that_cannot_be_used_costs_only_a_reading() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("session.jsonl");
        std::fs::write(&transcript, reply("anthropic/main", 100, 1.5)).unwrap();
        let path = transcript.to_str().unwrap();

        // Damaged, or written in another format.
        let cache = dir.path().join("usage.json");
        let other_format = json!({
            "version": VERSION + 1,
            "sessions": {path: {"files": [], "lines": []}},
        });
        for text in ["{".to_owned(), other_format.to_string()] {
            std::fs::write(&cache, text).unwrap();
            assert_eq!(
                spent(&Mutex::new(load(&cache)), &transcript),
                Err("pending")
            );
        }

        // A state directory that cannot be written.
        let nowhere = dir.path().join("missing").join("usage.json");
        let sessions = Mutex::new(load(&nowhere));
        pass(&sessions, &[want(&transcript, false)], &nowhere);
        assert_eq!(spent(&sessions, &transcript), Ok(1.5));
        assert!(!nowhere.exists());
    }
}
