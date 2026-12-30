//! The `index` service: one instance per root, owning the index of that root: a project root, or a directory
//! walked for one prompt (started with `:watch nil`).
//!
//! Lisp shapes (spec "Start arguments", "Requests and replies", "Events"):
//!
//! | Request | Reply |
//! |---|---|
//! | `(:query :text S :limit N :positions BOOL :substring BOOL :dir D)` | `(:paths (P ...) :positions (POS ...) :groups (G ...) :total M :indexing BOOL)` |
//! | `(:files)` | stream of strings (relative paths), capacity 4096 |
//! | `(:rescan)` | number of files, once a walk that started after the request has finished |
//! | `(:status)` | `(:root R :files N :indexing BOOL :watching BOOL :walks K :skipped S)` |
//!
//! `:limit` defaults to 200 and is clamped to 1..=10000; `:positions` and `:substring` default to nil. `:substring` selects [`Style::Substring`].
//! `:groups` is parallel to `:positions`: for each path the term number of each matched character. `:dir` (nil or
//! `""` for the whole index) limits a query to the paths below a directory, given relative to the root and
//! `/`-separated, with or without a trailing `/` (`"src"` is `"src/"`, which does not take `srcx/a`). A `D` that
//! starts with `/` or has an empty, `.` or `..` component is an error (`invalid :dir`). The paths below `D` are
//! matched on, and `:paths`, `:positions` and `:groups` refer to, their part after `D`; `:total` counts them only
//! (0 when nothing is below `D`). Start arguments are
//! `(:root "/abs/dir/" :include-hidden t :ignores ("*.min.js") :watch t)`; `:include-hidden` and `:watch`
//! default to t, `:ignores` to nil; with `:watch nil` no [`Watcher`] is created (see **Watching**). Events:
//! `(:indexed :files N :millis T)`, `(:changed :added A :removed R)`, `(:watch-failed :message S)`.
//!
//! **Generations.** Every walk has a generation number and builds a fresh [`Index`] from its batches
//! (self-messages [`Request::WalkBatch`]); the fresh index becomes current at the walk's [`Request::WalkDone`].
//! Until then queries use the previous index, except during the first walk (also the first one of a new root, see
//! **The root**), when there is none and queries see the partial fresh index. Batches and `WalkDone` of any
//! generation other than the running walk's are discarded. At most one walk runs; only `stop` and a new root cancel
//! it (its per-walk flag).
//!
//! **The disk can hang.** Nothing on the instance's thread waits for the disk, or for a lock that is held meanwhile,
//! so that requests are answered from the index when a file system does not answer. What a walk needs from the disk is
//! all done in its task (`run_walk`): first the root is watched, then the ignore files are chosen, then the walk
//! begins ([`Request::WalkBegun`]) and lists. There is one such task at a time: the walk of a new root waits until the
//! task of the abandoned one has ended. Three looks are waited for, but briefly: the check of the root at the start
//! ([`CHECK_WAIT`]), and those of a request, see **The root** and **Links**, which share one wait ([`LOOK_WAIT`]).
//!
//! **Rescans coalesce.** A rescan — `(:rescan)` with or without a reply, or [`Request::FsRescan`] from the
//! watcher (ignore-file change, lost events) — starts a walk when none is running. While a walk runs it does not
//! cancel it but marks "walk again": when the running walk ends, its index becomes current as usual (with
//! `:indexed`), and then one follow-up walk starts, however many rescans were requested meanwhile. The running
//! walk may have used old ignore rules; the follow-up walk applies the new ones (and after lost events re-adds
//! watches, see `src/watch.rs`). Pending replies: a `(:rescan)` registered when its walk started (no walk was
//! running) is answered at that walk's `WalkDone`; one registered while a walk ran is answered at the end of the
//! follow-up walk; `(:files)` waits only for the running walk's `WalkDone` (it needs a consistent index, not a
//! new walk).
//!
//! **Watching** (`src/watch.rs`). `start` creates the [`Watcher`] (not with `:watch nil`: then the instance changes
//! only by walks), and the first walk has it watch the root; if either fails the instance runs without it and emits
//! `(:watch-failed ...)`. `:watching` is true from the beginning of that walk. The watcher thread sends
//! [`Request::FsChanges`], [`Request::FsRescan`] and [`Request::WatchFailed`] as self-messages. File-system changes
//! are applied to the index queries use (the current index, or during the first walk the partial fresh one) and
//! `(:changed ...)` reports how many paths that added and removed, when any. While a walk runs, the changes are also
//! recorded in it and replayed on its fresh index at its `WalkDone`, before that index becomes current, so a change
//! the walk did or did not see is never lost (adds and removes are idempotent). A rescan requested by the watcher
//! starts a walk like `(:rescan)` without a reply. Every full walk reports the directories it visits to the watcher,
//! which watches them; when the walk's index becomes current, the watcher drops the directories that walk did not see.
//! After the watcher fails (watch limit, backend error) it is dropped, `(:watch-failed ...)` is emitted once,
//! `:watching` is false and the index stays as it is.
//!
//! **The root.** The directory at the root's path can be replaced: a project is deleted and cloned again, or renamed
//! and created anew, alone or with a directory above it. On [`Request::RootLost`] and at every request from Lisp the
//! service asks the watcher ([`Watcher::root_changed`]: one `stat`, for which it waits briefly) and, if so, starts
//! over: the index is emptied (`(:changed ...)`), a running walk is abandoned and a new one starts, which has the
//! watcher watch the new root, counts as the first one and answers all waiting replies. `:watching` is false until it
//! begins, and while there is no directory. If the new root cannot be watched, that is a watcher failure as above.
//! Without a watcher nothing is checked; walks go by the root's path.
//!
//! **Links.** A symbolic link is an entry while it leads to a file. When its target is not watched, no event tells of a
//! change, so every request from Lisp also has the watcher look at those ([`Watcher::ask_links`], at most every 500 ms).
//! What that changes comes as [`Request::FsChanges`], like everything the watcher finds. That message is behind the request
//! in the mailbox, and so may others be that belong before it; the request therefore goes behind them, with a
//! [`Request::AnswerLate`] of its own, and is answered from the changed index.
//!
//! **Walk errors.** A walk that fails (`walk` returns an error) or reports itself cancelled although it is the running
//! walk does not replace an existing index: the error is logged, no `:indexed` event is emitted, `:walks` and
//! `:skipped` are unchanged, the `(:rescan)` replies waiting for that walk fail with the error, and pending `(:files)`
//! replies are streamed from the index queries currently use. If there is no index yet (the first walk failed), the
//! walk's partial index becomes current (`:files` and queries use it, still without `:indexed`). If the walk was the
//! first one of a root and failed before it began, the root is not watched, and that is a watcher failure as above. A
//! follow-up walk requested meanwhile starts as after a successful walk. A walk that panics or gets no thread has
//! failed too. With the start-time checks in place failures are not expected; a vanished root makes the walk succeed
//! with no files (counted as skipped), not fail.

use crate::index::Index;
use crate::matcher::{Matcher, Style};
use crate::walk::{self, IgnoreFiles, WalkConfig, WalkStats};
use crate::watch::{Change, LOOK_WAIT, Output, Preparation, WalkStamp, Watcher};
use emrs::{Address, Context, Error, Level, Reply, Service};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the start waits for the look at the root.
const CHECK_WAIT: Duration = Duration::from_secs(1);

/// Capacity of the `(:files)` stream.
const FILES_CAPACITY: usize = 4096;

/// Default `:limit` of `(:query)`.
const DEFAULT_LIMIT: usize = 200;

fn default_limit() -> usize {
    DEFAULT_LIMIT
}

fn default_true() -> bool {
    true
}

/// Start arguments: `(:root "/abs/dir/" :include-hidden t :ignores ("*.min.js") :watch t)`.
#[derive(Debug, Clone, Deserialize)]
pub struct Args {
    /// Absolute path of an existing directory.
    pub root: String,
    #[serde(default = "default_true")]
    pub include_hidden: bool,
    /// Extra gitignore-syntax lines relative to the root.
    #[serde(default)]
    pub ignores: Vec<String>,
    /// Whether to watch the file system. With false no [`Watcher`] is created: the index changes only by walks. That
    /// is for a directory somebody named, so its own ignore files do not apply either if they would hide all of it
    /// ([`walk::ignore_files_for`]).
    #[serde(default = "default_true")]
    pub watch: bool,
}

#[derive(Debug, Deserialize)]
pub enum Request {
    /// `(:query :text S :limit N :positions BOOL :substring BOOL :dir D)`; replies with [`QueryReply`].
    Query {
        text: String,
        #[serde(default = "default_limit")]
        limit: usize,
        #[serde(default)]
        positions: bool,
        /// Plain terms match as substrings ([`Style::Substring`]) instead of fuzzily.
        #[serde(default)]
        substring: bool,
        /// Only the paths below this directory, relative to it; nil or `""` for the whole index.
        #[serde(default)]
        dir: Option<String>,
    },
    /// `(:files)`; replies with a stream of paths.
    Files,
    /// `(:rescan)`; replies with the number of files after the new walk.
    Rescan,
    /// `(:status)`; replies with [`Status`].
    Status,
    /// A batch of paths from the walk of `generation`.
    #[serde(skip_deserializing)]
    WalkBatch { generation: u64, paths: Vec<String> },
    /// The walk of `generation` is about to list the root.
    #[serde(skip_deserializing)]
    WalkBegun { generation: u64, stamp: WalkStamp },
    /// The walk of `generation` has ended.
    #[serde(skip_deserializing)]
    WalkDone { generation: u64, skipped: usize, millis: u64, cancelled: bool, error: Option<String> },
    /// Index changes from the watcher, dropped when the watcher has another [`Watcher::backend`] number now: they
    /// are about a root that was replaced since.
    #[serde(skip_deserializing)]
    FsChanges { backend: u64, changes: Vec<Change> },
    /// The watcher asks for a full walk (ignore file changed, events lost).
    #[serde(skip_deserializing)]
    FsRescan,
    /// The watched root directory was removed or renamed.
    #[serde(skip_deserializing)]
    RootLost,
    /// The changes that the request with this number in [`IndexService::late`] waits for came before this.
    #[serde(skip_deserializing)]
    AnswerLate(u64),
    /// The watcher stopped working.
    #[serde(skip_deserializing)]
    WatchFailed(String),
}

/// Reply to `(:query)`: `(:paths (P ...) :positions (POS ...) :groups (G ...) :total M :indexing BOOL)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryReply {
    pub paths: Vec<String>,
    /// Parallel to `paths`, or nil when not requested.
    pub positions: Option<Vec<Vec<u32>>>,
    /// Parallel to `positions`: the term number of each position.
    pub groups: Option<Vec<Vec<u32>>>,
    pub total: usize,
    pub indexing: bool,
}

/// Reply to `(:status)`: `(:root R :files N :indexing BOOL :watching BOOL :walks K :skipped S)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub root: String,
    pub files: usize,
    pub indexing: bool,
    /// Whether the file watcher is working and the root exists.
    pub watching: bool,
    /// Finished walks whose index became current.
    pub walks: u64,
    /// Paths skipped in the last such walk.
    pub skipped: usize,
}

/// Events for `on-event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Event {
    /// `(:indexed :files N :millis T)`: a walk finished and its index became current.
    Indexed { files: usize, millis: u64 },
    /// `(:changed :added A :removed R)`: file-system changes changed the index (`A + R > 0`).
    Changed { added: usize, removed: usize },
    /// `(:watch-failed :message S)`: the watcher could not be set up or stopped working.
    WatchFailed { message: String },
}

/// The running walk.
struct Walk {
    generation: u64,
    /// Set to cancel this walk; checked by the walker together with the spawn token.
    cancel: Arc<AtomicBool>,
    /// The fresh index its batches build.
    index: Index,
    /// File-system changes that arrived during the walk, replayed on `index` at `WalkDone`.
    changes: Vec<Change>,
    /// From [`Request::WalkBegun`], for [`Watcher::walk_done`].
    watch_stamp: Option<WalkStamp>,
}

/// Reports to the service what a walk's task finds, and when it is dropped that the walk has ended: also when the walk
/// panics, or gets no thread.
struct WalkReport {
    /// `Address` is `Send` but not necessarily `Sync`; the walker calls `on_batch` from several threads.
    address: Mutex<Address<IndexService>>,
    generation: u64,
    result: Result<WalkStats, String>,
}

impl WalkReport {
    fn send(&self, request: Request) {
        self.address.lock().unwrap_or_else(|e| e.into_inner()).send(request);
    }

    fn set_result(&mut self, result: Result<WalkStats, String>) {
        self.result = result;
    }
}

impl Drop for WalkReport {
    fn drop(&mut self) {
        let (stats, error) = match std::mem::replace(&mut self.result, Ok(WalkStats::default())) {
            Ok(stats) => (stats, None),
            Err(error) => (WalkStats::default(), Some(error)),
        };
        let WalkStats { skipped, millis, cancelled, .. } = stats;
        self.send(Request::WalkDone { generation: self.generation, skipped, millis, cancelled, error });
    }
}

pub struct IndexService {
    root: String,
    /// Somebody named the directory for one prompt (see [`Args::watch`]).
    named: bool,
    config: Arc<WalkConfig>,
    /// The index of the last finished walk (empty before the first one).
    current: Index,
    /// Whether `current` comes from a finished walk.
    has_index: bool,
    walk: Option<Walk>,
    /// The walk whose task has not ended: the running one, or an abandoned one, for whose end the running one waits.
    /// So when the disk hangs one task does, however often the root is replaced.
    task: Option<u64>,
    /// Generation of the most recently started walk.
    generation: u64,
    matcher: Matcher,
    /// `(:files)` replies waiting for the running walk to end.
    pending_files: Vec<Reply>,
    /// `(:rescan)` replies answered when the running walk ends.
    pending_rescans: Vec<Reply>,
    /// A rescan was requested while a walk ran: another walk starts when it ends.
    walk_again: bool,
    /// `(:rescan)` replies answered when that follow-up walk ends.
    next_rescans: Vec<Reply>,
    /// Requests to be answered after the changes that were found for them, whose messages are behind them.
    /// Each has a number, in increasing order, and an [`Request::AnswerLate`] of its own.
    late: VecDeque<(u64, Request, Reply)>,
    /// The number of the last late request.
    last_late: u64,
    walks: u64,
    skipped: usize,
    /// The file watcher; `None` when set-up failed, after it failed, and after `stop`.
    watch: Option<Watcher>,
}

/// The `:dir` of a query as the matcher takes it: `""` stays `""`, any other gets a trailing `/`. An error for a
/// directory that starts with `/` or has an empty, `.` or `..` component.
fn normalize_dir(dir: &str) -> Result<String, String> {
    if dir.is_empty() {
        return Ok(String::new());
    }
    let trimmed = dir.strip_suffix('/').unwrap_or(dir);
    if trimmed.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return Err(format!("invalid :dir {dir:?}: not a directory relative to the root"));
    }
    Ok(format!("{trimmed}/"))
}

/// Applies `change` to `index`; returns the number of paths added and removed.
fn apply(index: &mut Index, change: &Change) -> (usize, usize) {
    match change {
        Change::Add(path) => (usize::from(index.add(path)), 0),
        Change::Remove(path) => (0, usize::from(index.remove(path))),
        Change::RemoveDir(dir) => (0, index.remove_dir(dir)),
    }
}

/// A walk's task: everything that needs the disk, in this order. The root is watched before anything is looked at, so
/// that no later change is missed.
fn run_walk(
    config: &WalkConfig,
    named: bool,
    preparation: Option<Preparation>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    report: &WalkReport,
) -> Result<WalkStats, String> {
    if let Some(preparation) = &preparation {
        preparation.watch_root();
    }
    #[cfg(test)]
    crate::watch::hook::at(&config.root, crate::watch::hook::Point::IgnoreFiles);
    // Looked at for every walk: the ignore files above the root can change.
    let ignore_files = walk::ignore_files_for(&config.root, named);
    if is_cancelled() {
        return Ok(WalkStats { cancelled: true, ..WalkStats::default() });
    }
    let visitor = preparation.map(|preparation| {
        let (tracker, stamp) = preparation.begin_walk(ignore_files);
        report.send(Request::WalkBegun { generation: report.generation, stamp });
        tracker.visitor()
    });
    let config = WalkConfig { ignore_files, ..config.clone() };
    let on_batch = |paths| report.send(Request::WalkBatch { generation: report.generation, paths });
    walk::walk_dirs(&config, None, is_cancelled, &on_batch, visitor)
}

/// Checks that `root` is a directory, on another thread. A root that cannot be looked at within [`CHECK_WAIT`] passes;
/// if there turns out to be none, it is one that was removed (see "The root" in the module docs).
fn check_root_dir(root: &str, ctx: &Context<IndexService>) -> Result<(), String> {
    let (send, answer) = channel();
    let path = PathBuf::from(root);
    ctx.spawn(move |_| {
        #[cfg(test)]
        crate::watch::hook::at(&path, crate::watch::hook::Point::RootCheck);
        let _ = send.send(std::fs::metadata(&path));
    });
    match answer.recv_timeout(CHECK_WAIT) {
        Ok(Err(e)) => Err(format!("quarry root {root} cannot be used: {e}")),
        Ok(Ok(meta)) if !meta.is_dir() => Err(format!("quarry root is not a directory: {root}")),
        Ok(Ok(_)) | Err(_) => Ok(()),
    }
}

/// The index queries use: the current one, or during the first walk the partial fresh one.
fn view<'a>(current: &'a Index, has_index: bool, walk: &'a Option<Walk>) -> &'a Index {
    match walk {
        Some(walk) if !has_index => &walk.index,
        _ => current,
    }
}

impl IndexService {
    fn view(&self) -> &Index {
        view(&self.current, self.has_index, &self.walk)
    }

    /// Starts a full walk, or, while one runs, has another one start when it ends; `reply` (of `(:rescan)`) is
    /// answered when the walk that starts after this request ends.
    fn rescan(&mut self, reply: Option<Reply>, ctx: &Context<Self>) {
        if let (Some(_), Some(watch)) = (&reply, &self.watch) {
            // Asked for by the user, who may miss files: make sure that every directory is watched.
            watch.distrust();
        }
        if self.walk.is_some() {
            self.walk_again = true;
            self.next_rescans.extend(reply);
            #[cfg(test)]
            hook::walk_again(&self.config.root);
        } else {
            self.start_walk(ctx);
            self.pending_rescans.extend(reply);
        }
    }

    /// Starts over when the root's path leads to another directory than the watched one, or to one after none (see
    /// "The root" in the module docs); returns whether it did. The new walk answers every waiting reply.
    fn check_root(&mut self, ctx: &Context<Self>) -> bool {
        let Some(watch) = self.watch.as_ref().filter(|watch| watch.root_changed()) else { return false };
        ctx.log(Level::Info, format!("{} was replaced, removed or created; starting over", self.root));
        watch.renew();
        if let Some(walk) = self.walk.take() {
            // Its batches and its end are discarded by their generation.
            walk.cancel.store(true, Ordering::Relaxed);
        }
        self.walk_again = false;
        self.pending_rescans.append(&mut self.next_rescans);
        if self.has_index && !self.current.is_empty() {
            ctx.emit(Event::Changed { added: 0, removed: self.current.len() });
        }
        self.current = Index::new();
        self.has_index = false;
        self.start_walk(ctx);
        true
    }

    /// Starts a new walk generation; no walk is running.
    fn start_walk(&mut self, ctx: &Context<Self>) {
        debug_assert!(self.walk.is_none(), "a walk is running");
        self.generation += 1;
        self.walk = Some(Walk {
            generation: self.generation,
            cancel: Arc::default(),
            index: Index::new(),
            changes: Vec::new(),
            watch_stamp: None,
        });
        self.spawn_walk(ctx);
    }

    /// Spawns the task of the running walk, if it has none and no other one is left.
    fn spawn_walk(&mut self, ctx: &Context<Self>) {
        let Some(walk) = self.walk.as_ref().filter(|_| self.task.is_none()) else { return };
        let (generation, cancel) = (walk.generation, walk.cancel.clone());
        self.task = Some(generation);
        let (config, named) = (self.config.clone(), self.named);
        let preparation = self.watch.as_ref().map(Watcher::preparation);
        let result = Err("it ended unexpectedly".to_string());
        let mut report = WalkReport { address: Mutex::new(ctx.address()), generation, result };
        ctx.spawn(move |token| {
            let is_cancelled = || cancel.load(Ordering::Relaxed) || token.is_cancelled();
            let result = run_walk(&config, named, preparation, &is_cancelled, &report);
            report.set_result(result);
            #[cfg(test)]
            hook::walk_finished(&config.root);
        });
    }

    fn walk_done(&mut self, failure: Option<String>, skipped: usize, millis: u64, ctx: &Context<Self>) {
        let Some(walk) = self.walk.take() else { return };
        let rescans = std::mem::take(&mut self.pending_rescans);
        match failure {
            Some(message) => {
                let message = format!("walk of {} failed: {message}", self.root);
                ctx.log(Level::Error, message.clone());
                for reply in rescans {
                    reply.err(Error::new(message.clone()));
                }
                if !self.has_index {
                    // Better than nothing: the partial index (which file-system changes already reached) stays.
                    self.current = walk.index;
                    self.has_index = true;
                }
                if self.watch.take_if(|watch| watch.is_pending()).is_some() {
                    // The walk was to watch the root; nobody would notice a change, or the root itself, from now on.
                    self.watch_failed(message, ctx);
                }
            }
            None => {
                let mut index = walk.index;
                for change in &walk.changes {
                    apply(&mut index, change);
                }
                self.current = index;
                self.has_index = true;
                if let (Some(watch), Some(stamp)) = (&self.watch, walk.watch_stamp) {
                    watch.walk_done(stamp);
                }
                self.walks += 1;
                self.skipped = skipped;
                if skipped > 0 {
                    ctx.log(Level::Warn, format!("walk of {}: skipped {skipped} paths", self.root));
                }
                let files = self.current.len();
                ctx.emit(Event::Indexed { files, millis });
                for reply in rescans {
                    reply.ok(files);
                }
            }
        }
        for reply in std::mem::take(&mut self.pending_files) {
            self.stream_files(reply, ctx);
        }
        if std::mem::take(&mut self.walk_again) {
            self.pending_rescans = std::mem::take(&mut self.next_rescans);
            self.start_walk(ctx);
        }
    }

    /// Applies file-system changes to the index queries use, records them in the running walk, and emits
    /// `:changed` when the index changed.
    fn fs_changes(&mut self, changes: Vec<Change>, ctx: &Context<Self>) {
        let index = match &mut self.walk {
            Some(walk) if !self.has_index => &mut walk.index,
            _ => &mut self.current,
        };
        let (mut added, mut removed) = (0, 0);
        for change in &changes {
            let (a, r) = apply(index, change);
            added += a;
            removed += r;
        }
        if let Some(walk) = &mut self.walk {
            walk.changes.extend(changes);
        }
        if added + removed > 0 {
            ctx.emit(Event::Changed { added, removed });
        }
    }

    /// Logs and emits a watcher failure (the caller has dropped the watcher).
    fn watch_failed(&mut self, message: String, ctx: &Context<Self>) {
        ctx.log(Level::Warn, format!("not watching {}: {message}", self.root));
        ctx.emit(Event::WatchFailed { message });
    }

    /// Streams a snapshot of the index from a spawned task.
    fn stream_files(&self, reply: Reply, ctx: &Context<Self>) {
        let snapshot: Vec<String> = self.view().iter().map(String::from).collect();
        let out = reply.stream::<String>(FILES_CAPACITY);
        #[cfg(test)]
        let root = self.config.root.clone();
        ctx.spawn(move |_| {
            let token = out.token();
            let total = snapshot.len();
            let mut sent = 0;
            for path in snapshot {
                if token.is_cancelled() || out.send(path).is_err() {
                    break;
                }
                sent += 1;
            }
            #[cfg(test)]
            hook::files_task_ended(&root, sent, total);
            if sent == total {
                out.finish();
            }
        });
    }
}

impl Service for IndexService {
    const NAME: &'static str = "index";
    type Args = Args;
    type Request = Request;
    type Event = Event;

    fn start(args: Args, ctx: &Context<Self>) -> Result<Self, Error> {
        let root = PathBuf::from(&args.root);
        if !root.is_absolute() {
            return Err(Error::new(format!("quarry root is not an absolute path: {}", args.root)));
        }
        check_root_dir(&args.root, ctx).map_err(Error::new)?;
        let config = WalkConfig {
            root,
            include_hidden: args.include_hidden,
            ignores: args.ignores,
            ignore_files: IgnoreFiles::All, // decided when a walk starts
        };
        walk::check_ignores(&config).map_err(Error::new)?;
        let config = Arc::new(config);
        // `Address` is `Send` but not necessarily `Sync`; the watcher sends from several threads.
        let address = Mutex::new(ctx.address());
        let sink = Arc::new(move |output| {
            let request = match output {
                Output::Changes { backend, changes } => Request::FsChanges { backend, changes },
                Output::Rescan => Request::FsRescan,
                Output::RootLost => Request::RootLost,
                Output::Failed(message) => Request::WatchFailed(message),
            };
            address.lock().unwrap_or_else(|e| e.into_inner()).send(request);
        });
        let watch = if args.watch {
            match Watcher::start(config.clone(), sink) {
                Ok(watch) => Some(watch),
                Err(message) => {
                    ctx.log(Level::Warn, format!("not watching {}: {message}", args.root));
                    ctx.emit(Event::WatchFailed { message });
                    None
                }
            }
        } else {
            None
        };
        let mut service = IndexService {
            root: args.root,
            named: !args.watch,
            config,
            current: Index::new(),
            has_index: false,
            walk: None,
            task: None,
            generation: 0,
            matcher: Matcher::new(),
            pending_files: Vec::new(),
            pending_rescans: Vec::new(),
            walk_again: false,
            next_rescans: Vec::new(),
            late: VecDeque::new(),
            last_late: 0,
            walks: 0,
            skipped: 0,
            watch,
        };
        service.start_walk(ctx);
        Ok(service)
    }

    fn handle(&mut self, request: Request, reply: Reply, ctx: &Context<Self>) {
        let from_client = matches!(request, Request::Query { .. } | Request::Files | Request::Rescan | Request::Status);
        let deadline = Instant::now() + LOOK_WAIT;
        if let Some(watch) = self.watch.as_ref().filter(|_| from_client) {
            // Before the root is looked at, so that both happen at the same time.
            watch.ask_links();
        }
        let started_over = (from_client || matches!(request, Request::RootLost)) && self.check_root(ctx);
        let changed = from_client && self.watch.as_ref().is_some_and(|watch| watch.links_changed(deadline));
        // A request behind a late one can be ahead of the changes too.
        if from_client && !started_over && (changed || !self.late.is_empty()) {
            self.last_late += 1;
            self.late.push_back((self.last_late, request, reply));
            #[cfg(test)]
            hook::request_late(&self.config.root);
            ctx.address().send(Request::AnswerLate(self.last_late));
            return;
        }
        self.answer(request, reply, started_over, ctx);
    }

    fn stop(&mut self) {
        if let Some(walk) = &self.walk {
            walk.cancel.store(true, Ordering::Relaxed);
        }
        self.watch = None;
    }
}

impl IndexService {
    /// Handles a message; `started_over` when the root was replaced just now.
    fn answer(&mut self, request: Request, reply: Reply, started_over: bool, ctx: &Context<Self>) {
        match request {
            // Emacs cancels the queries of input that has changed; those still queued must not delay the live one.
            Request::Query { .. } if reply.token().is_cancelled() => {}
            Request::Query { text, limit, positions, substring, dir } => {
                let dir = match normalize_dir(dir.as_deref().unwrap_or("")) {
                    Ok(dir) => dir,
                    Err(message) => return reply.err(Error::new(message)),
                };
                #[cfg(test)]
                hook::query_scored(&self.config.root, &text);
                let index = view(&self.current, self.has_index, &self.walk);
                let style = if substring { Style::Substring } else { Style::Fuzzy };
                let result = self.matcher.query_styled(index, &dir, &text, style, limit, positions);
                reply.ok(QueryReply {
                    paths: result.paths,
                    positions: result.positions,
                    groups: result.groups,
                    total: result.total,
                    indexing: self.walk.is_some(),
                });
            }
            Request::Files => {
                if self.walk.is_some() {
                    self.pending_files.push(reply);
                } else {
                    self.stream_files(reply, ctx);
                }
            }
            // The walk that has just started is new enough.
            Request::Rescan if started_over => self.pending_rescans.push(reply),
            Request::Rescan => self.rescan(Some(reply), ctx),
            Request::Status => reply.ok(Status {
                root: self.root.clone(),
                files: self.view().len(),
                indexing: self.walk.is_some(),
                watching: self.watch.as_ref().is_some_and(Watcher::is_watching),
                walks: self.walks,
                skipped: self.skipped,
            }),
            Request::WalkBegun { generation, stamp } => {
                if let Some(walk) = self.walk.as_mut().filter(|w| w.generation == generation) {
                    walk.watch_stamp = Some(stamp);
                }
            }
            Request::WalkBatch { generation, paths } => {
                if let Some(walk) = self.walk.as_mut().filter(|w| w.generation == generation) {
                    for path in &paths {
                        walk.index.add(path);
                    }
                }
            }
            Request::WalkDone { generation, skipped, millis, cancelled, error } => {
                if self.task == Some(generation) {
                    self.task = None;
                }
                if self.walk.as_ref().is_some_and(|w| w.generation == generation) {
                    let failure = error.or_else(|| cancelled.then(|| "the walk was cancelled".to_string()));
                    self.walk_done(failure, skipped, millis, ctx);
                }
                // A walk may have waited for this one to end.
                self.spawn_walk(ctx);
            }
            Request::FsChanges { backend, changes } => {
                if self.watch.as_ref().is_some_and(|watch| watch.backend() == backend) {
                    self.fs_changes(changes, ctx);
                }
            }
            Request::FsRescan => self.rescan(None, ctx),
            Request::RootLost => {}
            Request::AnswerLate(number) => {
                // One, unless the message for an earlier one was lost.
                while self.late.front().is_some_and(|(late, ..)| *late <= number) {
                    let Some((_, request, reply)) = self.late.pop_front() else { break };
                    self.answer(request, reply, false, ctx);
                }
            }
            Request::WatchFailed(message) => {
                if self.watch.take().is_some() {
                    self.watch_failed(message, ctx);
                }
            }
        }
    }
}

/// Test hooks keyed by the project root (each test uses its own temporary root): hold walks before they report
/// `WalkDone`, and observe `(:files)` stream tasks ending.
#[cfg(test)]
pub(crate) mod hook {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, LazyLock, Mutex};
    use std::time::{Duration, Instant};

    /// How long a held walk or a waiting test waits at most.
    const LIMIT: Duration = Duration::from_secs(10);

    #[derive(Default)]
    struct State {
        held: bool,
        /// While held, the walks numbered up to this one (counting from 1 in the order they reach the hook) pass.
        released_through: usize,
        /// Walks that reached the point before sending `WalkDone`.
        reached: usize,
        /// Rescans requested while a walk ran.
        walks_again: usize,
        /// `(sent, total)` of each ended `(:files)` task.
        files_tasks: Vec<(usize, usize)>,
        /// Queries wait before they are scored.
        queries_held: bool,
        /// The texts of the scored queries.
        queries: Vec<String>,
        /// How many requests were late, and from which on they wait before their [`super::Request::AnswerLate`] is sent.
        late: usize,
        late_held_from: Option<usize>,
    }

    #[derive(Default)]
    pub struct Probe {
        state: Mutex<State>,
        changed: Condvar,
    }

    static PROBES: LazyLock<Mutex<HashMap<PathBuf, Arc<Probe>>>> = LazyLock::new(Default::default);

    /// Installs a probe for `root`.
    pub fn install(root: &Path) -> Arc<Probe> {
        let probe = Arc::new(Probe::default());
        PROBES.lock().unwrap().insert(root.to_path_buf(), probe.clone());
        probe
    }

    fn get(root: &Path) -> Option<Arc<Probe>> {
        PROBES.lock().unwrap().get(root).cloned()
    }

    impl Probe {
        /// Walks that finish from now on wait before sending `WalkDone` until [`Probe::release`].
        pub fn hold(&self) {
            self.state.lock().unwrap().held = true;
        }

        pub fn release(&self) {
            self.state.lock().unwrap().held = false;
            self.changed.notify_all();
        }

        /// Lets the held walks numbered up to `n` go on; later ones stay held.
        pub fn release_through(&self, n: usize) {
            self.state.lock().unwrap().released_through = n;
            self.changed.notify_all();
        }

        /// Queries wait before they are scored, until [`Probe::release_queries`].
        pub fn hold_queries(&self) {
            self.state.lock().unwrap().queries_held = true;
        }

        pub fn release_queries(&self) {
            self.state.lock().unwrap().queries_held = false;
            self.changed.notify_all();
        }

        /// Waits until `n` queries were about to be scored and returns their texts.
        pub fn wait_queries(&self, n: usize) -> Vec<String> {
            assert!(self.wait_until(|s| s.queries.len() >= n), "queries were not scored");
            self.state.lock().unwrap().queries.clone()
        }

        /// The late requests from the `n`th on (from 1) wait before the message that has them answered is sent.
        pub fn hold_late_from(&self, n: Option<usize>) {
            self.state.lock().unwrap().late_held_from = n;
            self.changed.notify_all();
        }

        /// How many requests were late so far.
        pub fn late(&self) -> usize {
            self.state.lock().unwrap().late
        }

        /// Waits until `n` requests were late.
        pub fn wait_late(&self, n: usize) -> bool {
            self.wait_until(|s| s.late >= n)
        }

        fn wait_until(&self, done: impl Fn(&State) -> bool) -> bool {
            let deadline = Instant::now() + LIMIT;
            let mut state = self.state.lock().unwrap();
            while !done(&state) {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                state = self.changed.wait_timeout(state, deadline - now).unwrap().0;
            }
            true
        }

        /// Waits until `n` walks have finished walking (all their batches are sent).
        pub fn wait_reached(&self, n: usize) -> bool {
            self.wait_until(|s| s.reached >= n)
        }

        /// Walks that reached the point before sending `WalkDone` so far.
        pub fn reached(&self) -> usize {
            self.state.lock().unwrap().reached
        }

        /// Waits until `n` rescans have been requested while a walk ran.
        pub fn wait_walks_again(&self, n: usize) -> bool {
            self.wait_until(|s| s.walks_again >= n)
        }

        /// Waits until `n` `(:files)` tasks have ended and returns their `(sent, total)`.
        pub fn wait_files_tasks(&self, n: usize) -> Vec<(usize, usize)> {
            assert!(self.wait_until(|s| s.files_tasks.len() >= n), "files tasks did not end");
            self.state.lock().unwrap().files_tasks.clone()
        }
    }

    pub(super) fn walk_finished(root: &Path) {
        let Some(probe) = get(root) else { return };
        let mut state = probe.state.lock().unwrap();
        state.reached += 1;
        let number = state.reached;
        probe.changed.notify_all();
        let deadline = Instant::now() + LIMIT;
        while state.held && number > state.released_through && Instant::now() < deadline {
            state = probe.changed.wait_timeout(state, deadline - Instant::now()).unwrap().0;
        }
    }

    pub(super) fn query_scored(root: &Path, text: &str) {
        let Some(probe) = get(root) else { return };
        probe.state.lock().unwrap().queries.push(text.to_string());
        probe.changed.notify_all();
        probe.wait_until(|s| !s.queries_held);
    }

    pub(super) fn request_late(root: &Path) {
        let Some(probe) = get(root) else { return };
        probe.state.lock().unwrap().late += 1;
        probe.changed.notify_all();
        probe.wait_until(|s| s.late_held_from.is_none_or(|from| s.late < from));
    }

    pub(super) fn walk_again(root: &Path) {
        let Some(probe) = get(root) else { return };
        probe.state.lock().unwrap().walks_again += 1;
        probe.changed.notify_all();
    }

    pub(super) fn files_task_ended(root: &Path, sent: usize, total: usize) {
        let Some(probe) = get(root) else { return };
        probe.state.lock().unwrap().files_tasks.push((sent, total));
        probe.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emrs::testing::Host;
    use emrs::{State as InstanceState, StreamEnd};
    use std::collections::BTreeSet;
    use std::path::Path;
    use tempfile::TempDir;

    fn write(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "").unwrap();
    }

    fn tree(files: &[&str]) -> TempDir {
        let t = TempDir::new().unwrap();
        for f in files {
            write(t.path(), f);
        }
        t
    }

    fn args(root: &Path) -> Args {
        Args { root: root.to_str().unwrap().to_string(), include_hidden: true, ignores: Vec::new(), watch: true }
    }

    fn query(text: &str, limit: usize, positions: bool) -> Request {
        Request::Query { text: text.to_string(), limit, positions, substring: false, dir: None }
    }

    fn status(host: &mut Host<IndexService>) -> Status {
        host.call::<Status>(Request::Status).unwrap()
    }

    fn all_paths(host: &mut Host<IndexService>) -> BTreeSet<String> {
        let result = host.call_stream::<String>(Request::Files).unwrap();
        assert_eq!(result.status, StreamEnd::Done);
        result.items.into_iter().collect()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// Waits for the next `:indexed` event, skipping other events.
    fn indexed_files(host: &mut Host<IndexService>) -> usize {
        loop {
            match host.next_event() {
                Some(Event::Indexed { files, .. }) => return files,
                Some(_) => {}
                None => panic!("no :indexed event"),
            }
        }
    }

    /// Waits for an `:indexed` event with `files` files, skipping other events.
    fn wait_indexed(host: &mut Host<IndexService>, files: usize) {
        while indexed_files(host) != files {}
    }

    /// Starts an instance and waits for its first `:indexed` event.
    fn started(root: &Path) -> Host<IndexService> {
        let mut host = Host::<IndexService>::start(args(root));
        indexed_files(&mut host);
        host
    }

    fn start_error(args: Args) -> String {
        let mut host = Host::<IndexService>::start(args);
        let (state, error) = host.wait_exit();
        assert_eq!(state, InstanceState::Failed);
        error.expect("a start error").to_string()
    }

    #[test]
    fn bad_roots_fail_start() {
        let t = tree(&["file"]);
        let mut relative = args(t.path());
        relative.root = "relative/dir".into();
        assert!(start_error(relative).contains("not an absolute path"));

        let mut missing = args(t.path());
        missing.root = t.path().join("missing").to_str().unwrap().into();
        assert!(start_error(missing).contains("cannot be used"));

        let mut file = args(t.path());
        file.root = t.path().join("file").to_str().unwrap().into();
        assert!(start_error(file).contains("not a directory"));

        let mut bad_ignore = args(t.path());
        bad_ignore.ignores = vec!["ok.txt".into(), "[z-a]".into()];
        assert!(start_error(bad_ignore).contains("invalid ignore pattern"));
    }

    #[test]
    fn hidden_and_ignores_args() {
        let t = tree(&[".hidden", "visible", "other"]);
        let mut host = started(t.path());
        assert_eq!(all_paths(&mut host), set(&[".hidden", "visible", "other"]));

        let mut narrow = args(t.path());
        narrow.include_hidden = false;
        narrow.ignores = vec!["vis*".into()];
        let mut host = started_with(narrow);
        assert_eq!(all_paths(&mut host), set(&["other"]));
    }

    fn started_with(args: Args) -> Host<IndexService> {
        let mut host = Host::<IndexService>::start(args);
        indexed_files(&mut host);
        host
    }

    #[test]
    fn queries_during_and_after_first_walk() {
        let t = tree(&["src/main.rs", "src/lib.rs", "README.md"]);
        let probe = hook::install(t.path());
        probe.hold();
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert!(probe.wait_reached(1));
        // Every batch of the first walk was queued before this query, so the partial index is complete here.
        let during = host.call::<QueryReply>(query("", 10, false)).unwrap();
        assert!(during.indexing);
        assert_eq!(during.total, 3);
        assert_eq!(during.positions, None);
        let st = status(&mut host);
        assert!(st.indexing);
        assert_eq!((st.files, st.walks), (3, 0));

        probe.release();
        assert_eq!(indexed_files(&mut host), 3);
        let after = host.call::<QueryReply>(query("mainrs", 10, true)).unwrap();
        assert!(!after.indexing);
        assert_eq!(after.paths, vec!["src/main.rs".to_string()]);
        assert_eq!(after.total, 1);
        assert_eq!(after.positions, Some(vec![vec![4, 5, 6, 7, 9, 10]]));
    }

    /// Fast typing queues queries that are cancelled before their turn; they cost no scoring.
    #[test]
    fn cancelled_queries_are_not_scored() {
        let t = tree(&["abc"]);
        let probe = hook::install(t.path());
        let mut host = started(t.path());
        probe.hold_queries();
        host.begin_stream(query("a", 10, false)).unwrap();
        assert_eq!(probe.wait_queries(1), ["a"]);
        // Both wait for the first one.
        let dead = host.begin_stream(query("ab", 10, false)).unwrap();
        host.begin_stream(query("abc", 10, false)).unwrap();
        host.cancel(dead);
        probe.release_queries();
        status(&mut host);
        assert_eq!(probe.wait_queries(2), ["a", "abc"]);
    }

    #[test]
    fn query_limit_and_total() {
        let names: Vec<String> = (0..30).map(|i| format!("dir/file{i:02}.txt")).collect();
        let t = tree(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let mut host = started(t.path());
        let reply = host.call::<QueryReply>(query("file", 5, true)).unwrap();
        assert_eq!(reply.paths.len(), 5);
        assert_eq!(reply.positions.as_ref().map(Vec::len), Some(5));
        assert_eq!(reply.total, 30);
        assert_eq!(host.call::<QueryReply>(query("nomatchzz", 5, false)).unwrap().total, 0);
    }

    #[test]
    fn query_substring_and_groups() {
        let t = tree(&["src/act/manager.rs", "a/c/t/m/a/n"]);
        let mut host = started(t.path());
        let fuzzy = host.call::<QueryReply>(query("act man", 10, true)).unwrap();
        assert_eq!(fuzzy.total, 2);
        let request = Request::Query { text: "man act".into(), limit: 10, positions: true, substring: true, dir: None };
        let reply = host.call::<QueryReply>(request).unwrap();
        assert_eq!(reply.paths, vec!["src/act/manager.rs".to_string()]);
        assert_eq!(reply.positions, Some(vec![vec![4, 5, 6, 8, 9, 10]]));
        assert_eq!(reply.groups, Some(vec![vec![1, 1, 1, 0, 0, 0]]));
    }

    fn query_in(dir: Option<&str>, text: &str, positions: bool) -> Request {
        Request::Query { text: text.into(), limit: 10, positions, substring: false, dir: dir.map(str::to_string) }
    }

    #[test]
    fn query_dir_paths_are_relative_and_counted_below_it() {
        let t = tree(&["src/main.rs", "src/a/src.rs", "srcx/a.rs", "lib/src.rs", "README.md"]);
        let mut host = started(t.path());
        let reply = host.call::<QueryReply>(query_in(Some("src/"), "", false)).unwrap();
        assert_eq!(reply.paths, vec!["main.rs".to_string(), "a/src.rs".to_string()]);
        assert_eq!(reply.total, 2);
        assert!(!reply.indexing);
        let reply = host.call::<QueryReply>(query_in(Some("srcx"), "", false)).unwrap();
        assert_eq!(reply.paths, vec!["a.rs".to_string()]);
        let reply = host.call::<QueryReply>(query_in(Some("nothing/here"), "", true)).unwrap();
        assert_eq!((reply.paths.len(), reply.total), (0, 0));
        // The directory's own characters do not match.
        assert_eq!(host.call::<QueryReply>(query_in(None, "src", false)).unwrap().total, 4);
        let reply = host.call::<QueryReply>(query_in(Some("src/"), "src", true)).unwrap();
        assert_eq!(reply.paths, vec!["a/src.rs".to_string()]);
        assert_eq!(reply.total, 1);
        assert_eq!(reply.positions, Some(vec![vec![2, 3, 4]]));
    }

    #[test]
    fn query_dir_positions_with_non_ascii_dir() {
        let t = tree(&["dä/src/act/manager.rs", "dä/ñame.rs", "other.rs"]);
        let mut host = started(t.path());
        let reply = host.call::<QueryReply>(query_in(Some("dä"), "man act", true)).unwrap();
        assert_eq!(reply.paths, vec!["src/act/manager.rs".to_string()]);
        assert_eq!(reply.positions, Some(vec![vec![4, 5, 6, 8, 9, 10]]));
        assert_eq!(reply.groups, Some(vec![vec![1, 1, 1, 0, 0, 0]]));
        let reply = host.call::<QueryReply>(query_in(Some("dä/"), "ñame", true)).unwrap();
        assert_eq!(reply.paths, vec!["ñame.rs".to_string()]);
        assert_eq!(reply.positions, Some(vec![vec![0, 1, 2, 3]]));
    }

    #[test]
    fn query_dir_forms() {
        let t = tree(&["src/main.rs", "src/lib.rs", "doc/x.md"]);
        let mut host = started(t.path());
        for text in ["", "rs", "s"] {
            let whole = host.call::<QueryReply>(query(text, 10, true)).unwrap();
            assert_eq!(host.call::<QueryReply>(query_in(Some(""), text, true)).unwrap(), whole);
            assert_eq!(whole.total, if text.is_empty() { 3 } else { 2 });
            let slash = host.call::<QueryReply>(query_in(Some("src/"), text, true)).unwrap();
            assert_eq!(host.call::<QueryReply>(query_in(Some("src"), text, true)).unwrap(), slash);
        }
        for bad in ["/src", "a//b", "./a", "a/../b", "/", "src//"] {
            let error = host.call::<QueryReply>(query_in(Some(bad), "", false)).unwrap_err();
            assert!(error.to_string().contains("invalid :dir"), "{bad:?}: {error}");
        }
        // The instance keeps answering.
        assert_eq!(host.call::<QueryReply>(query_in(Some("doc"), "", false)).unwrap().paths, vec!["x.md".to_string()]);
    }

    #[test]
    fn status_fields() {
        let t = tree(&["a", "b/c"]);
        let mut host = started(t.path());
        let st = status(&mut host);
        assert_eq!(
            st,
            Status {
                root: t.path().to_str().unwrap().to_string(),
                files: 2,
                indexing: false,
                watching: true,
                walks: 1,
                skipped: 0,
            }
        );
    }

    #[test]
    fn files_waits_for_running_walk() {
        let t = tree(&["a", "b/c", "b/d/e"]);
        let probe = hook::install(t.path());
        probe.hold();
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert!(probe.wait_reached(1));
        let call = host.begin_stream(Request::Files).unwrap();
        // The status request is handled after the files request; the stream has not started then.
        assert!(status(&mut host).indexing);
        assert_eq!(host.items_received(call), 0);
        probe.release();
        let result = host.finish_stream::<String>(call);
        assert_eq!(result.status, StreamEnd::Done);
        assert_eq!(result.items.into_iter().collect::<BTreeSet<_>>(), set(&["a", "b/c", "b/d/e"]));
        assert_eq!(probe.wait_files_tasks(1), vec![(3, 3)]);
    }

    #[test]
    fn cancelled_files_stream_stops_its_task() {
        let t = TempDir::new().unwrap();
        let count = FILES_CAPACITY + 1000;
        for i in 0..count {
            std::fs::write(t.path().join(format!("f{i}")), "").unwrap();
        }
        let probe = hook::install(t.path());
        let mut host = started(t.path());
        let call = host.begin_stream(Request::Files).unwrap();
        // Nothing is drained before the cancel, so the task cannot send more than the capacity.
        host.cancel(call);
        let tasks = probe.wait_files_tasks(1);
        assert_eq!(tasks.len(), 1);
        let (sent, total) = tasks[0];
        assert_eq!(total, count);
        assert!(sent <= FILES_CAPACITY, "sent {sent}");
        // The instance keeps answering.
        assert_eq!(status(&mut host).files, count);
    }

    #[test]
    fn rescan_answers_after_new_walk() {
        let t = tree(&["a", "b"]);
        let mut host = started(t.path());
        write(t.path(), "new/file.txt");
        std::fs::remove_file(t.path().join("a")).unwrap();
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 2);
        assert_eq!(indexed_files(&mut host), 2);
        assert_eq!(host.call::<QueryReply>(query("newfile", 10, false)).unwrap().paths, vec!["new/file.txt"]);
        assert_eq!(all_paths(&mut host), set(&["b", "new/file.txt"]));
        let st = status(&mut host);
        assert_eq!((st.walks, st.files, st.indexing), (2, 2, false));
    }

    /// Rescans during a walk do not cancel it: they start one follow-up walk when it ends.
    #[test]
    fn rescans_during_walk_coalesce() {
        let t = tree(&["a", "b"]);
        // Without a watcher, so that writing "c" changes nothing but the next walk.
        watch_hook::fail_setup(t.path());
        let probe = hook::install(t.path());
        let mut host = started(t.path());
        probe.hold();
        let first = host.begin_stream(Request::Rescan).unwrap();
        // Walk 2 has listed "a" and "b".
        assert!(probe.wait_reached(2));
        write(t.path(), "c");
        let second = host.begin_stream(Request::Rescan).unwrap();
        let files = host.begin_stream(Request::Files).unwrap();
        let third = host.begin_stream(Request::Rescan).unwrap();
        host.send(Request::FsRescan);
        assert!(probe.wait_walks_again(3));
        let st = status(&mut host);
        assert_eq!((st.walks, st.indexing), (1, true));
        // Walk 3 stays held until it is checked that walk 2 ended first.
        probe.release_through(2);
        // Requested before walk 2 started: answered from it, as is `(:files)`.
        assert_eq!(host.finish_stream::<usize>(first).items, vec![2]);
        assert_eq!(indexed_files(&mut host), 2);
        let result = host.finish_stream::<String>(files);
        assert_eq!(result.items.into_iter().collect::<BTreeSet<_>>(), set(&["a", "b"]));
        assert!(probe.wait_reached(3));
        let st = status(&mut host);
        assert_eq!((st.walks, st.files, st.indexing), (2, 2, true));
        probe.release();
        // Requested while walk 2 ran: answered from the single follow-up walk.
        for call in [second, third] {
            let result = host.finish_stream::<usize>(call);
            assert_eq!(result.status, StreamEnd::Done);
            assert_eq!(result.items, vec![3]);
        }
        assert_eq!(indexed_files(&mut host), 3);
        let st = status(&mut host);
        assert_eq!((st.walks, st.files, st.indexing), (3, 3, false));
        assert_eq!(probe.reached(), 3);
        assert_eq!(all_paths(&mut host), set(&["a", "b", "c"]));
    }

    /// A rescan during the first walk runs after it; the first walk's index becomes current meanwhile.
    #[test]
    fn rescan_during_first_walk() {
        let t = tree(&["a"]);
        watch_hook::fail_setup(t.path());
        let probe = hook::install(t.path());
        probe.hold();
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert!(probe.wait_reached(1));
        write(t.path(), "b");
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        assert!(probe.wait_walks_again(1));
        probe.release();
        assert_eq!(indexed_files(&mut host), 1);
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![2]);
        assert_eq!(indexed_files(&mut host), 2);
        assert_eq!(status(&mut host).walks, 2);
    }

    #[test]
    fn stale_generation_messages_are_discarded() {
        let t = tree(&["a", "b"]);
        let mut host = started(t.path());
        // Generation 1 has finished; generation 9 was never started.
        for generation in [1, 9] {
            host.send(Request::WalkBatch { generation, paths: vec!["ghost".into()] });
            host.send(Request::WalkDone { generation, skipped: 0, millis: 0, cancelled: false, error: None });
        }
        let st = status(&mut host);
        assert_eq!((st.walks, st.files, st.indexing), (1, 2, false));
        assert_eq!(host.call::<QueryReply>(query("ghost", 10, false)).unwrap().total, 0);
        assert_eq!(all_paths(&mut host), set(&["a", "b"]));
    }

    #[test]
    fn walk_error_fails_rescans_and_streams_current_index() {
        let t = tree(&["a", "b"]);
        // Without a watcher, so that writing "c" does not change the current index.
        crate::watch::hook::fail_setup(t.path());
        let probe = hook::install(t.path());
        let mut host = started(t.path());
        probe.hold();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        let files = host.begin_stream(Request::Files).unwrap();
        write(t.path(), "c");
        assert!(probe.wait_reached(2));
        // Generation 2 is the running walk; report it failed before its real WalkDone.
        host.send(Request::WalkDone {
            generation: 2,
            skipped: 0,
            millis: 0,
            cancelled: false,
            error: Some("boom".into()),
        });
        let result = host.finish_stream::<usize>(rescan);
        assert_eq!(result.status, StreamEnd::Failed);
        assert!(result.error.unwrap().message().contains("boom"));
        let result = host.finish_stream::<String>(files);
        assert_eq!(result.status, StreamEnd::Done);
        assert_eq!(result.items.into_iter().collect::<BTreeSet<_>>(), set(&["a", "b"]));
        let st = status(&mut host);
        assert_eq!((st.walks, st.files, st.indexing), (1, 2, false));
        assert!(host.logs().iter().any(|l| l.starts_with("[error]") && l.contains("boom")));
        probe.release();
    }

    /// A failed first walk leaves its partial index current, without an `:indexed` event.
    #[test]
    fn first_walk_error_keeps_partial_index() {
        let t = tree(&["a", "b"]);
        watch_hook::fail_setup(t.path());
        let probe = hook::install(t.path());
        probe.hold();
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert!(probe.wait_reached(1));
        let files = host.begin_stream(Request::Files).unwrap();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        host.send(Request::WalkDone {
            generation: 1,
            skipped: 0,
            millis: 0,
            cancelled: false,
            error: Some("boom".into()),
        });
        let result = host.finish_stream::<String>(files);
        assert_eq!(result.status, StreamEnd::Done);
        assert_eq!(result.items.into_iter().collect::<BTreeSet<_>>(), set(&["a", "b"]));
        // The rescan requested during the failed walk starts the next walk, whose `:indexed` is the first one.
        probe.release();
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![2]);
        loop {
            match host.next_event() {
                Some(Event::Indexed { files, .. }) => break assert_eq!(files, 2),
                Some(Event::WatchFailed { .. }) => {}
                other => panic!("expected :indexed, got {other:?}"),
            }
        }
        assert_eq!(status(&mut host).walks, 1);
        assert!(host.logs().iter().any(|l| l.starts_with("[error]") && l.contains("boom")));
    }

    #[test]
    fn first_walk_error_without_rescan_keeps_partial_index() {
        let t = tree(&["a", "b"]);
        watch_hook::fail_setup(t.path());
        let probe = hook::install(t.path());
        probe.hold();
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert!(probe.wait_reached(1));
        host.send(Request::WalkDone {
            generation: 1,
            skipped: 0,
            millis: 0,
            cancelled: false,
            error: Some("boom".into()),
        });
        let st = status(&mut host);
        assert_eq!((st.files, st.walks, st.indexing), (2, 0, false));
        assert_eq!(all_paths(&mut host), set(&["a", "b"]));
        assert_eq!(host.call::<QueryReply>(query("b", 10, false)).unwrap().paths, vec!["b"]);
        probe.release();
    }

    #[cfg(unix)]
    #[test]
    fn skipped_paths_are_counted_and_logged() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let t = tree(&["good"]);
        if cfg!(target_os = "linux") {
            std::fs::write(t.path().join(OsStr::from_bytes(b"bad_\xff")), "").unwrap();
        } else {
            // The file system of macOS refuses that name.
            std::fs::create_dir(t.path().join("locked")).unwrap();
            std::fs::set_permissions(t.path().join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let mut host = started(t.path());
        let st = status(&mut host);
        if cfg!(not(target_os = "linux")) {
            // So that it can be deleted.
            std::fs::set_permissions(t.path().join("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!((st.files, st.skipped), (1, 1));
        let warnings: Vec<String> = host.logs().into_iter().filter(|l| l.starts_with("[warn]")).collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("skipped 1 paths"));
    }

    #[test]
    fn stop_during_walk() {
        let t = tree(&["a"]);
        let probe = hook::install(t.path());
        probe.hold();
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert!(probe.wait_reached(1));
        let files = host.begin_stream(Request::Files).unwrap();
        assert_eq!(host.stop(), InstanceState::Stopped);
        probe.release();
        assert_eq!(host.finish_stream::<String>(files).status, StreamEnd::Failed);
    }

    // ---- Watcher through Host, with real file-system changes ----

    use crate::watch::hook as watch_hook;
    use std::time::Instant;

    /// How long a test waits for the watcher at most.
    const WAIT: Duration = Duration::from_secs(10);

    /// Polls `check` until it holds; panics after [`WAIT`].
    fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The paths queries see now (does not wait for a running walk).
    fn view_paths(host: &mut Host<IndexService>) -> BTreeSet<String> {
        host.call::<QueryReply>(query("", 10_000, false)).unwrap().paths.into_iter().collect()
    }

    /// Polls queries until the paths are exactly `want`.
    fn wait_paths(host: &mut Host<IndexService>, want: &[&str]) {
        let want = set(want);
        let deadline = Instant::now() + WAIT;
        loop {
            let got = view_paths(host);
            if got == want {
                return;
            }
            assert!(Instant::now() < deadline, "paths: got {got:?}, want {want:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Collects `:changed` events until they add up to (`added`, `removed`); skips other events.
    fn wait_changed(host: &mut Host<IndexService>, added: usize, removed: usize) {
        let (mut a, mut r) = (0, 0);
        while (a, r) != (added, removed) {
            match host.next_event() {
                Some(Event::Changed { added, removed }) => {
                    assert!(added + removed > 0, "empty :changed event");
                    a += added;
                    r += removed;
                }
                Some(_) => {}
                None => {
                    panic!(":changed events add up to ({a}, {r}), want ({added}, {removed}); {}", facts(host))
                }
            }
            assert!(a <= added && r <= removed, ":changed events add up to ({a}, {r}), want ({added}, {removed})");
        }
    }

    /// For the message of a failure: how the instance and its watcher are, and what was reported.
    fn facts(host: &mut Host<IndexService>) -> String {
        let (st, logs) = (status(host), host.logs());
        format!("{st:?}, {logs:?}, {}", watch_hook::facts(Path::new(&st.root)))
    }

    /// The walks when the watching has begun. FSEvents occasionally tells of changes from shortly before it too, and one of
    /// an ignore file or a `.git` has another walk follow; on macOS that is waited for.
    fn walks_at_start(host: &mut Host<IndexService>) -> u64 {
        if cfg!(target_os = "macos") {
            std::thread::sleep(Duration::from_millis(500));
            wait_idle(host);
            return status(host).walks;
        }
        assert_eq!(status(host).walks, 1);
        1
    }

    /// The directories that the watcher knows.
    fn watched(root: &Path) -> BTreeSet<String> {
        watch_hook::watched(root).expect("a live watcher")
    }

    /// The `watched` of the directories `dirs` with the `.git/info` directories `infos`, which have watches of their own
    /// on Linux; elsewhere the one watch of the root covers them.
    fn watched_with(dirs: &[&str], infos: &[&str]) -> BTreeSet<String> {
        if cfg!(target_os = "linux") { &set(dirs) | &set(infos) } else { set(dirs) }
    }

    fn rename(root: &Path, from: &str, to: &str) {
        std::fs::rename(root.join(from), root.join(to)).unwrap();
    }

    #[test]
    fn watch_files_created_deleted_renamed() {
        let t = tree(&["a.txt", "src/main.rs"]);
        let r = t.path();
        let mut host = started(r);
        assert!(status(&mut host).watching);
        write(r, "src/new.rs");
        wait_changed(&mut host, 1, 0);
        wait_paths(&mut host, &["a.txt", "src/main.rs", "src/new.rs"]);
        std::fs::remove_file(r.join("a.txt")).unwrap();
        wait_changed(&mut host, 0, 1);
        wait_paths(&mut host, &["src/main.rs", "src/new.rs"]);
        rename(r, "src/new.rs", "renamed.rs");
        wait_changed(&mut host, 1, 1);
        wait_paths(&mut host, &["src/main.rs", "renamed.rs"]);
        // A modification changes nothing; a later creation's event is the next one.
        std::fs::write(r.join("renamed.rs"), "content").unwrap();
        write(r, "last");
        wait_changed(&mut host, 1, 0);
        wait_paths(&mut host, &["src/main.rs", "renamed.rs", "last"]);
        let st = status(&mut host);
        assert_eq!((st.files, st.walks, st.watching), (3, 1, true));
    }

    #[test]
    fn watch_directories() {
        let t = tree(&["keep", "x/f1", "x/deep/f2"]);
        let r = t.path();
        let outside = tree(&["moved/one", "moved/sub/two", "moved/sub/deeper/three"]);
        let mut host = started(r);
        assert_eq!(watched(r), set(&["", "x", "x/deep"]));

        // Moved in from outside the tree, with nested files.
        std::fs::rename(outside.path().join("moved"), r.join("moved")).unwrap();
        wait_paths(&mut host, &["keep", "x/f1", "x/deep/f2", "moved/one", "moved/sub/two", "moved/sub/deeper/three"]);
        assert_eq!(watched(r), set(&["", "x", "x/deep", "moved", "moved/sub", "moved/sub/deeper"]));
        // Its directories are watched.
        write(r, "moved/sub/deeper/four");
        wait_paths(
            &mut host,
            &[
                "keep",
                "x/f1",
                "x/deep/f2",
                "moved/one",
                "moved/sub/two",
                "moved/sub/deeper/three",
                "moved/sub/deeper/four",
            ],
        );

        // Renamed within the tree.
        rename(r, "x", "y");
        wait_paths(
            &mut host,
            &[
                "keep",
                "y/f1",
                "y/deep/f2",
                "moved/one",
                "moved/sub/two",
                "moved/sub/deeper/three",
                "moved/sub/deeper/four",
            ],
        );
        eventually("watches follow the rename", || {
            watched(r) == set(&["", "y", "y/deep", "moved", "moved/sub", "moved/sub/deeper"])
        });
        write(r, "y/deep/new");

        // Moved out of the tree.
        std::fs::rename(r.join("moved"), outside.path().join("back")).unwrap();
        wait_paths(&mut host, &["keep", "y/f1", "y/deep/f2", "y/deep/new"]);
        eventually("watches of the moved-out directory are dropped", || watched(r) == set(&["", "y", "y/deep"]));

        // Deleted.
        std::fs::remove_dir_all(r.join("y")).unwrap();
        wait_paths(&mut host, &["keep"]);
        eventually("watches of the deleted directory are dropped", || watched(r) == set(&[""]));
    }

    #[test]
    fn watch_directory_created_after_start() {
        let t = tree(&["a"]);
        let r = t.path();
        let mut host = started(r);
        std::fs::create_dir(r.join("later")).unwrap();
        eventually("the new directory is watched", || watched(r).contains("later"));
        write(r, "later/file");
        wait_paths(&mut host, &["a", "later/file"]);
        // Nested directories created at once, with a file at the bottom.
        write(r, "p/q/s/file");
        wait_paths(&mut host, &["a", "later/file", "p/q/s/file"]);
        eventually("nested directories are watched", || watched(r) == set(&["", "later", "p", "p/q", "p/q/s"]));
        write(r, "p/q/other");
        wait_paths(&mut host, &["a", "later/file", "p/q/s/file", "p/q/other"]);
    }

    #[test]
    fn watch_ignored_directories() {
        let t = tree(&["src/main.rs", "build/out.o", ".hidden/h", ".git/HEAD", "x.skip", "lib/.git/HEAD"]);
        let r = t.path();
        std::fs::write(r.join(".gitignore"), "build/\n*.skip\n").unwrap();
        std::fs::create_dir_all(r.join(".git/info")).unwrap();
        let mut narrow = args(r);
        narrow.include_hidden = false;
        let mut host = started_with(narrow);
        assert_eq!(view_paths(&mut host), set(&["src/main.rs"]));
        // Ignored, hidden and VCS directories are not watched; `.git/info` is (for `exclude`).
        assert_eq!(watched(r), watched_with(&["", "lib", "src"], &[".git/info"]));

        write(r, "build/new.o");
        write(r, "src/y.skip");
        write(r, ".hidden/new");
        std::fs::create_dir(r.join("dir.skip")).unwrap();
        write(r, "dir.skip/inner");
        std::fs::create_dir(r.join(".newhidden")).unwrap();
        // Events are handled in order: once the marker is in, the ignored paths have been handled. FSEvents can swap changes
        // made close together, but not with the second marker, made after the event of the first.
        write(r, "src/marker");
        wait_paths(&mut host, &["src/main.rs", "src/marker"]);
        write(r, "src/marker2");
        wait_paths(&mut host, &["src/main.rs", "src/marker", "src/marker2"]);
        assert_eq!(watched(r), watched_with(&["", "lib", "src"], &[".git/info"]));
    }

    #[test]
    fn watch_ignore_file_change_rescans() {
        let t = tree(&["a.zz", "b.txt", "c.txt"]);
        let r = t.path();
        std::fs::write(r.join(".gitignore"), "").unwrap();
        std::fs::create_dir_all(r.join(".git/info")).unwrap();
        std::fs::write(r.join(".git/info/exclude"), "").unwrap();
        let mut host = started(r);
        assert_eq!(view_paths(&mut host), set(&[".gitignore", "a.zz", "b.txt", "c.txt"]));
        let walks = walks_at_start(&mut host);

        std::fs::write(r.join(".gitignore"), "*.zz\n").unwrap();
        wait_paths(&mut host, &[".gitignore", "b.txt", "c.txt"]);
        assert_eq!(status(&mut host).walks, walks + 1);
        // Incremental changes follow the new rules.
        write(r, "new.zz");
        write(r, "new.txt");
        wait_paths(&mut host, &[".gitignore", "b.txt", "c.txt", "new.txt"]);

        std::fs::write(r.join(".git/info/exclude"), "b.txt\n").unwrap();
        wait_paths(&mut host, &[".gitignore", "c.txt", "new.txt"]);
        assert_eq!(status(&mut host).walks, walks + 2);

        // Removing the rule brings the files back.
        std::fs::remove_file(r.join(".gitignore")).unwrap();
        wait_paths(&mut host, &["a.zz", "new.zz", "c.txt", "new.txt"]);
        assert_eq!(status(&mut host).walks, walks + 3);

        // A directory that a new rule ignores loses its watch when the rescan's index becomes current.
        write(r, "gen/out");
        wait_paths(&mut host, &["a.zz", "new.zz", "c.txt", "new.txt", "gen/out"]);
        assert!(watched(r).contains("gen"));
        std::fs::write(r.join(".gitignore"), "gen/\n").unwrap();
        wait_paths(&mut host, &[".gitignore", "a.zz", "new.zz", "c.txt", "new.txt"]);
        assert_eq!(status(&mut host).walks, walks + 4);
        eventually("the ignored directory's watch is dropped", || watched(r) == watched_with(&[""], &[".git/info"]));
    }

    /// An ignore-file change during a walk does not cancel it; the follow-up walk applies the new rules.
    #[test]
    fn watch_ignore_change_during_walk_walks_again() {
        let t = tree(&["a.zz", "b.txt"]);
        let r = t.path();
        std::fs::write(r.join(".gitignore"), "").unwrap();
        let probe = hook::install(r);
        let mut host = started(r);
        probe.hold();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        assert!(probe.wait_reached(2));
        std::fs::write(r.join(".gitignore"), "*.zz\n").unwrap();
        assert!(probe.wait_walks_again(1));
        probe.release();
        // Walk 2 used the old rules.
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![3]);
        assert_eq!(indexed_files(&mut host), 3);
        assert_eq!(indexed_files(&mut host), 2);
        assert_eq!(view_paths(&mut host), set(&[".gitignore", "b.txt"]));
        assert_eq!(status(&mut host).walks, 3);
    }

    /// Events lost during a walk: the follow-up walk re-adds the watches of directories it already knows.
    #[test]
    fn watch_lost_events_during_walk_rewatch() {
        let t = tree(&["a", "d/x"]);
        let r = t.path();
        let probe = hook::install(r);
        let mut host = started(r);
        probe.hold();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        assert!(probe.wait_reached(2));
        // As if "d" had been replaced while events were lost: known, but no longer watched. Only on Linux does it have a
        // watch of its own.
        #[cfg(target_os = "linux")]
        watch_hook::drop_watch(r, "d");
        watch_hook::lose_events(r);
        assert!(probe.wait_walks_again(1));
        probe.release();
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![2]);
        assert_eq!(indexed_files(&mut host), 2);
        assert_eq!(indexed_files(&mut host), 2);
        write(r, "d/new");
        wait_paths(&mut host, &["a", "d/x", "d/new"]);
    }

    /// `git init` in an indexed tree: `.git/info` is watched, so later `exclude` edits rescan.
    #[test]
    fn watch_git_info_created_after_start() {
        let t = tree(&["a.zz", "b.txt", "sub/c.zz", "sub/d.txt"]);
        let r = t.path();
        let mut host = started(r);
        assert_eq!(watched(r), set(&["", "sub"]));
        // At the root, as `git init` does it: `.git` first, `exclude` later.
        std::fs::create_dir_all(r.join(".git/info")).unwrap();
        eventually("the root's .git/info is watched", || watched(r) == watched_with(&["", "sub"], &[".git/info"]));
        std::fs::write(r.join(".git/info/exclude"), "*.zz\n").unwrap();
        wait_indexed(&mut host, 2);
        assert_eq!(view_paths(&mut host), set(&["b.txt", "sub/d.txt"]));
        // In a subdirectory, with `exclude` already there when `.git` appears: a rescan applies it.
        std::fs::create_dir_all(r.join("sub/.tmp-git/info")).unwrap();
        std::fs::write(r.join("sub/.tmp-git/info/exclude"), "d.txt\n").unwrap();
        rename(r, "sub/.tmp-git", "sub/.git");
        wait_indexed(&mut host, 1);
        assert_eq!(view_paths(&mut host), set(&["b.txt"]));
        let infos = [".git/info", "sub/.git/info"];
        eventually("sub/.git/info is watched", || watched(r) == watched_with(&["", "sub"], &infos));
        std::fs::write(r.join("sub/.git/info/exclude"), "").unwrap();
        wait_indexed(&mut host, 2);
        assert_eq!(view_paths(&mut host), set(&["b.txt", "sub/d.txt"]));
    }

    /// A `.git/info` that appeared unseen is watched when a walk confirms its directory. Only on Linux does it have a watch
    /// of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn watch_git_info_found_by_walk() {
        let t = tree(&["a.zz", "b.txt"]);
        let r = t.path();
        let mut host = started(r);
        std::fs::create_dir_all(r.join(".git/info")).unwrap();
        eventually("the root's .git/info is watched", || watched(r).contains(".git/info"));
        // As if its creation had been missed.
        watch_hook::forget_git_info(r, "");
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 2);
        assert!(watched(r).contains(".git/info"));
        std::fs::write(r.join(".git/info/exclude"), "*.zz\n").unwrap();
        wait_indexed(&mut host, 1);
        assert_eq!(view_paths(&mut host), set(&["b.txt"]));
    }

    #[test]
    fn watch_changes_during_walk_are_kept() {
        let t = tree(&["a", "b", "d/x"]);
        let r = t.path();
        let probe = hook::install(r);
        let mut host = started(r);
        probe.hold();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        // The new walk has listed everything; it sees none of the changes below.
        assert!(probe.wait_reached(2));
        write(r, "c");
        std::fs::remove_file(r.join("a")).unwrap();
        std::fs::remove_dir_all(r.join("d")).unwrap();
        // Applied to the current index while the walk is open.
        wait_paths(&mut host, &["b", "c"]);
        assert!(status(&mut host).indexing);
        probe.release();
        let result = host.finish_stream::<usize>(rescan);
        assert_eq!(result.items, vec![2]);
        assert_eq!(indexed_files(&mut host), 2);
        assert_eq!(all_paths(&mut host), set(&["b", "c"]));
    }

    /// The debouncer drops every event of a path created and removed within its window; a walk that listed the
    /// file in between must not leave it in the index.
    #[test]
    fn watch_file_created_and_removed_during_walk() {
        let t = tree(&["a"]);
        let r = t.path();
        let probe = hook::install(r);
        let mut host = started(r);
        probe.hold();
        write(r, "tmp");
        let created = Instant::now();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        // The walk has listed "tmp".
        assert!(probe.wait_reached(2));
        // Well inside the debouncing window, so the debouncer swallows both events.
        std::thread::sleep(Duration::from_millis(4).saturating_sub(created.elapsed()));
        std::fs::remove_file(r.join("tmp")).unwrap();
        probe.release();
        assert_eq!(host.finish_stream::<usize>(rescan).status, StreamEnd::Done);
        wait_paths(&mut host, &["a"]);
    }

    #[test]
    fn watch_changes_during_first_walk_are_kept() {
        let t = tree(&["a", "b"]);
        let r = t.path();
        let probe = hook::install(r);
        probe.hold();
        let mut host = Host::<IndexService>::start(args(r));
        assert!(probe.wait_reached(1));
        write(r, "c");
        std::fs::remove_file(r.join("a")).unwrap();
        // Queries see the partial fresh index, and the changes reach it.
        wait_paths(&mut host, &["b", "c"]);
        probe.release();
        assert_eq!(indexed_files(&mut host), 2);
        assert_eq!(all_paths(&mut host), set(&["b", "c"]));
    }

    #[test]
    fn watch_setup_failure() {
        let t = tree(&["a", "b"]);
        let r = t.path();
        watch_hook::fail_setup(r);
        let mut host = Host::<IndexService>::start(args(r));
        match host.next_event() {
            Some(Event::WatchFailed { message }) => assert!(message.contains("simulated"), "{message}"),
            other => panic!("expected :watch-failed, got {other:?}"),
        }
        assert_eq!(indexed_files(&mut host), 2);
        let st = status(&mut host);
        assert_eq!((st.files, st.watching), (2, false));
        assert_eq!(host.call::<QueryReply>(query("a", 10, false)).unwrap().paths, vec!["a"]);
        assert!(host.logs().iter().any(|l| l.starts_with("[warn]") && l.contains("simulated")));
        // Rescans still work.
        write(r, "c");
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 3);
    }

    #[test]
    fn watch_later_failure() {
        let t = tree(&["a", "d/b"]);
        let r = t.path();
        let mut host = started(r);
        assert!(status(&mut host).watching);
        watch_hook::fail_now(r, "backend broke");
        match host.next_event() {
            Some(Event::WatchFailed { message }) => assert_eq!(message, "backend broke"),
            other => panic!("expected :watch-failed, got {other:?}"),
        }
        let st = status(&mut host);
        assert_eq!((st.files, st.watching), (2, false));
        // A second report does not produce a second event.
        host.send(Request::WatchFailed("again".into()));
        assert_eq!(host.call::<QueryReply>(query("b", 10, false)).unwrap().paths, vec!["d/b"]);
        // The watcher and its watches are gone.
        eventually("the watcher is dropped", || watch_hook::watched(r).is_none());
        write(r, "c");
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 3);
        // Events arrive in order: a second `:watch-failed` would come before this walk's `:indexed`.
        loop {
            match host.next_event() {
                Some(Event::Indexed { files, .. }) => break assert_eq!(files, 3),
                Some(Event::WatchFailed { message }) => panic!("second :watch-failed: {message}"),
                Some(_) => {}
                None => panic!("no :indexed event"),
            }
        }
        assert!(!status(&mut host).watching);
    }

    #[test]
    fn watch_nil_creates_no_watcher() {
        let t = tree(&["a", "d/b"]);
        let r = t.path();
        let mut a = args(r);
        a.watch = false;
        let mut host = Host::<IndexService>::start(a);
        // `:indexed` is the first and only event of the start.
        match host.next_event() {
            Some(Event::Indexed { files, .. }) => assert_eq!(files, 2),
            other => panic!("expected :indexed, got {other:?}"),
        }
        let st = status(&mut host);
        assert_eq!((st.files, st.watching), (2, false));
        assert!(watch_hook::watched(r).is_none(), "a watcher exists");
        // A new file is not picked up, however long the debouncer would have needed.
        write(r, "c");
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(view_paths(&mut host), set(&["a", "d/b"]));
        // A rescan picks it up; its walk emits `:indexed` and nothing else.
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 3);
        match host.next_event() {
            Some(Event::Indexed { files, .. }) => assert_eq!(files, 3),
            other => panic!("expected :indexed, got {other:?}"),
        }
        // Nothing follows: no `:changed`, no `:watch-failed`.
        assert!(host.next_event().is_none(), "an event after the last :indexed");
        assert_eq!(view_paths(&mut host), set(&["a", "c", "d/b"]));
        assert_eq!(all_paths(&mut host), set(&["a", "c", "d/b"]));
        assert!(!host.logs().iter().any(|l| l.contains("not watching")));
    }

    /// A directory walked for one prompt that the ignore files hide is listed without them.
    #[test]
    fn one_shot_of_an_ignored_directory() {
        for rules in ["dist/*\n*.zz\n", "dist/\n*.zz\n"] {
            let t = tree(&["dist/a", "dist/js/b", "dist/js/c.zz", "src/d", "src/e.zz"]);
            std::fs::write(t.path().join(".gitignore"), rules).unwrap();
            std::fs::write(t.path().join("dist/js/.gitignore"), "b\n").unwrap();
            let one_shot = |dir: &str| {
                let mut a = args(&t.path().join(dir));
                a.watch = false;
                a.ignores = vec!["a".to_string()];
                let mut host = Host::<IndexService>::start(a);
                indexed_files(&mut host);
                view_paths(&mut host)
            };
            assert_eq!(one_shot("dist"), set(&["js/.gitignore", "js/c.zz"]), "{rules:?}");
            std::fs::write(t.path().join("dist/.gitignore"), "*\n").unwrap();
            assert_eq!(one_shot("dist"), set(&[".gitignore", "js/.gitignore", "js/b", "js/c.zz"]), "{rules:?}");
            assert_eq!(one_shot("src"), set(&["d"]), "{rules:?}");
        }
    }

    /// In an ignored directory only the ignore files above it are left out, and its own too when they hide the rest:
    /// for a project whose root it is as for one prompt.
    #[test]
    fn roots_in_an_ignored_directory_keep_their_own_ignore_files() {
        let t = tree(&["build/proj/a", "build/proj/b.yy", "build/proj/c.zz", "build/venv/d", "build/empty/x"]);
        std::fs::write(t.path().join(".gitignore"), "build/\n*.zz\n").unwrap();
        std::fs::write(t.path().join("build/proj/.gitignore"), "*.yy\n").unwrap();
        std::fs::write(t.path().join("build/venv/.gitignore"), "*\n").unwrap();
        std::fs::remove_file(t.path().join("build/empty/x")).unwrap();
        for watch in [true, false] {
            for (dir, want) in
                [("proj", &[".gitignore", "a", "c.zz"][..]), ("venv", &[".gitignore", "d"]), ("empty", &[])]
            {
                let r = t.path().join("build").join(dir);
                let mut a = args(&r);
                a.watch = watch;
                let mut host = Host::<IndexService>::start(a);
                indexed_files(&mut host);
                assert_eq!(view_paths(&mut host), set(want), "{dir}, watch {watch}");
                if watch && dir != "empty" {
                    // The watcher has the same rules.
                    write(&r, "new.yy");
                    write(&r, "new.zz");
                    let mut want: Vec<&str> = want.iter().copied().chain(["new.zz"]).collect();
                    want.extend((dir == "venv").then_some("new.yy"));
                    wait_paths(&mut host, &want);
                }
                std::fs::remove_file(r.join("new.yy")).ok();
                std::fs::remove_file(r.join("new.zz")).ok();
            }
        }
        // Below a project in an ignored directory the project's ignore files apply, as in the project's own index.
        write(t.path(), "build/proj/sub/deep/e");
        write(t.path(), "build/proj/sub/deep/f.yy");
        for watch in [true, false] {
            for (dir, want) in [("sub", ["deep/e"]), ("sub/deep", ["e"])] {
                let mut a = args(&t.path().join("build/proj").join(dir));
                a.watch = watch;
                let mut host = Host::<IndexService>::start(a);
                indexed_files(&mut host);
                assert_eq!(view_paths(&mut host), set(&want), "{dir}, watch {watch}");
                if watch {
                    let new = t.path().join("build/proj").join(dir);
                    write(&new, "new.yy");
                    write(&new, "new");
                    wait_paths(&mut host, &[want[0], "new"]);
                    std::fs::remove_file(new.join("new.yy")).unwrap();
                    std::fs::remove_file(new.join("new")).unwrap();
                }
            }
        }
        // A directory that the project ignores has its own.
        std::fs::write(t.path().join("build/proj/.gitignore"), "*.yy\nsub/\n").unwrap();
        std::fs::write(t.path().join("build/proj/sub/.gitignore"), "*.xx\n").unwrap();
        write(t.path(), "build/proj/sub/g.xx");
        for watch in [true, false] {
            let mut a = args(&t.path().join("build/proj/sub"));
            a.watch = watch;
            let mut host = Host::<IndexService>::start(a);
            indexed_files(&mut host);
            assert_eq!(view_paths(&mut host), set(&[".gitignore", "deep/e", "deep/f.yy"]), "watch {watch}");
        }
        std::fs::write(t.path().join("build/proj/.gitignore"), "*.yy\n").unwrap();
        std::fs::remove_dir_all(t.path().join("build/proj/sub")).unwrap();
        // Whether the root is in an ignored directory is looked at for every walk.
        let r = t.path().join("build/proj");
        let mut host = started(&r);
        std::fs::write(t.path().join(".gitignore"), "*.zz\n").unwrap();
        host.call::<usize>(Request::Rescan).unwrap();
        assert_eq!(view_paths(&mut host), set(&[".gitignore", "a"]));
        write(&r, "new.zz");
        write(&r, "marker");
        wait_paths(&mut host, &[".gitignore", "a", "marker"]);
    }

    /// A project that is not in an ignored directory keeps an ignore file that hides everything: it may be `~`.
    #[test]
    fn project_with_everything_ignored_is_empty() {
        let t = tree(&["a", "b/c"]);
        std::fs::write(t.path().join(".gitignore"), "*\n").unwrap();
        let mut host = started(t.path());
        assert_eq!(view_paths(&mut host), set(&[]));
    }

    /// What a fresh walk of `root` lists now.
    fn fresh_walk(root: &Path) -> BTreeSet<String> {
        let config = WalkConfig {
            root: root.to_path_buf(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        let paths = Mutex::new(BTreeSet::new());
        walk::walk(&config, None, &|| false, &|batch| paths.lock().unwrap().extend(batch)).unwrap();
        paths.into_inner().unwrap()
    }

    /// Polls queries until they agree with a fresh walk.
    fn wait_fresh(host: &mut Host<IndexService>, root: &Path, what: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let (got, want) = (view_paths(host), fresh_walk(root));
            if got == want {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: got {got:?}, want {want:?}; {}", facts(host));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The index agrees with a fresh walk, and still does after a file is created in and removed from each of
    /// `dirs`, so they are watched.
    fn assert_follows(host: &mut Host<IndexService>, root: &Path, dirs: &[&str], what: &str) {
        wait_fresh(host, root, what);
        for dir in dirs {
            let probe = root.join(dir).join("probe.txt");
            std::fs::write(&probe, "").unwrap();
            wait_fresh(host, root, &format!("{what}: a file created in {dir:?}"));
            std::fs::remove_file(&probe).unwrap();
            wait_fresh(host, root, &format!("{what}: a file removed from {dir:?}"));
        }
    }

    /// A directory replaced together with an ignore-file change: the rescan drops the events that report the new
    /// directory, but its walk watches it.
    #[test]
    fn watch_directory_replaced_with_ignore_change() {
        let t = tree(&["gen/a", "gen/sub/b", "keep"]);
        let r = t.path();
        let mut host = started(r);
        for i in 0..10 {
            std::fs::remove_dir_all(r.join("gen")).unwrap();
            write(r, &format!("gen/new{i}"));
            write(r, &format!("gen/sub/new{i}"));
            std::fs::write(r.join(".gitignore"), format!("*.o{i}\n")).unwrap();
            assert_follows(&mut host, r, &["", "gen", "gen/sub"], &format!("round {i}"));
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=one"])
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    /// Checkouts between two branches that replace directories, turn a file into a directory and back, and
    /// change ignore rules.
    #[test]
    fn watch_git_checkouts() {
        let t = tree(&["gen/a", "gen/sub/b", "thing", "src/main.rs", "src/mod/x.rs"]);
        let r = t.path();
        std::fs::write(r.join(".gitignore"), "*.o\n").unwrap();
        git(r, &["init", "-q"]);
        git(r, &["add", "-A"]);
        git(r, &["commit", "-qm", "one"]);
        git(r, &["checkout", "-qb", "two"]);
        git(r, &["rm", "-rq", "gen", "thing", "src/mod"]);
        for file in ["gen/other", "gen/sub/deep/c", "thing/inside", "src/mod"] {
            write(r, file);
        }
        std::fs::write(r.join(".gitignore"), "*.obj\n").unwrap();
        git(r, &["add", "-A"]);
        git(r, &["commit", "-qm", "two"]);
        let mut host = started(r);
        for i in 0..12 {
            let (branch, dirs) = if i % 2 == 0 {
                ("one", ["", "gen", "gen/sub", "src", "src/mod"])
            } else {
                ("two", ["", "gen", "gen/sub", "gen/sub/deep", "thing"])
            };
            git(r, &["checkout", "-q", branch]);
            assert_follows(&mut host, r, &dirs, &format!("checkout {i} of {branch}"));
        }
        assert!(status(&mut host).watching);
    }

    /// Ignore files outside a repository stop applying in it when it is created, and apply again when it is gone.
    #[test]
    fn watch_repository_created_and_removed() {
        let t = tree(&["p/a.zz", "p/b", "p/sub/c.yy", "p/sub/deep/d.yy"]);
        std::fs::write(t.path().join(".gitignore"), "*.zz\n").unwrap();
        let r = t.path().join("p");
        std::fs::write(r.join(".ignore"), "*.yy\n").unwrap();
        let mut host = started(&r);
        assert_eq!(view_paths(&mut host), set(&[".ignore", "b"]));
        git(&r, &["init", "-q", "--template="]);
        wait_paths(&mut host, &[".ignore", "a.zz", "b"]);
        write(&r, "new.zz");
        wait_paths(&mut host, &[".ignore", "a.zz", "b", "new.zz"]);
        std::fs::remove_dir_all(r.join(".git")).unwrap();
        wait_paths(&mut host, &[".ignore", "b"]);
        // Inside the tree.
        git(&r, &["init", "-q", "--template=", "sub"]);
        wait_paths(&mut host, &[".ignore", "b", "sub/c.yy", "sub/deep/d.yy"]);
        write(&r, "sub/deep/e.yy");
        write(&r, "f.yy");
        wait_paths(&mut host, &[".ignore", "b", "sub/c.yy", "sub/deep/d.yy", "sub/deep/e.yy"]);
        std::fs::remove_dir_all(r.join("sub/.git")).unwrap();
        wait_paths(&mut host, &[".ignore", "b"]);
    }

    /// A `.git` that takes the place of another one: its `info/exclude` is watched like that of the first.
    #[test]
    fn watch_repository_replaced() {
        repository_replaced(false);
    }

    #[test]
    fn watch_repository_replaced_recursive_mode() {
        repository_replaced(true);
    }

    fn repository_replaced(recursive: bool) {
        let t = tree(&["p/a.ex", "p/b", "p/sub/c.ex"]);
        let r = t.path().join("p");
        if recursive {
            watch_hook::recursive(&r);
        }
        let mut host = started(&r);
        for (i, dir) in ["", "sub", "", "sub", "", ""].into_iter().enumerate() {
            let dot_git = r.join(dir).join(".git");
            let other = t.path().join(format!("other{i}"));
            write(&other, "HEAD");
            write(&other, "info/exclude");
            if dot_git.exists() {
                std::fs::rename(&dot_git, t.path().join(format!("away{i}"))).unwrap();
            }
            // Another change in the same batch must not get in the way.
            std::fs::write(r.join(".gitignore"), format!("*.o{i}\n")).unwrap();
            std::fs::rename(&other, &dot_git).unwrap();
            eventually("the walk is done", || {
                let st = status(&mut host);
                st.walks > i as u64 + 1 && !st.indexing
            });
            std::thread::sleep(Duration::from_millis(300));
            let hidden = if dir.is_empty() { "a.ex" } else { "sub/c.ex" };
            assert!(view_paths(&mut host).contains(hidden), "round {i}");
            std::fs::write(dot_git.join("info/exclude"), "*.ex\n").unwrap();
            eventually(&format!("the rule applies, round {i}"), || !view_paths(&mut host).contains(hidden));
            std::fs::write(dot_git.join("info/exclude"), "\n").unwrap();
            eventually(&format!("the rule is gone, round {i}"), || view_paths(&mut host).contains(hidden));
        }
    }

    /// A `.git` that is not complete when it appears, as while a repository is copied or git is slow: what makes it a
    /// repository, and its `info/exclude`, may come much later than the walk that its appearance starts.
    #[test]
    fn watch_repository_completed_late() {
        let late = || std::thread::sleep(Duration::from_millis(700));
        for (nested, recursive) in [(false, false), (true, false), (false, true), (true, true)] {
            let t = tree(&["p/a.zz", "p/b", "p/sub/c.zz", "p/sub/d.ex"]);
            std::fs::write(t.path().join(".gitignore"), "*.zz\n").unwrap();
            let r = t.path().join("p");
            if recursive {
                watch_hook::recursive(&r);
            }
            let mut host = started(&r);
            assert_eq!(view_paths(&mut host), set(&["b", "sub/d.ex"]));
            let git = if nested { r.join("sub/.git") } else { r.join(".git") };
            std::fs::create_dir(&git).unwrap();
            late();
            assert_eq!(view_paths(&mut host), set(&["b", "sub/d.ex"]));
            write(&git, "HEAD");
            let all: &[&str] =
                if nested { &["b", "sub/c.zz", "sub/d.ex"] } else { &["a.zz", "b", "sub/c.zz", "sub/d.ex"] };
            wait_paths(&mut host, all);
            late();
            std::fs::create_dir(git.join("info")).unwrap();
            std::fs::write(git.join("info/exclude"), "*.ex\n").unwrap();
            let without: Vec<&str> = all.iter().copied().filter(|f| *f != "sub/d.ex").collect();
            wait_paths(&mut host, &without);
            // It is watched from now on.
            std::fs::write(git.join("info/exclude"), "\n").unwrap();
            wait_paths(&mut host, all);
        }
    }

    /// The same for a `.git` file: empty at first, and naming a git directory that comes later.
    #[test]
    fn watch_linked_worktree_completed_late() {
        let late = || std::thread::sleep(Duration::from_millis(700));
        let t = tree(&["p/a.zz", "p/b"]);
        std::fs::write(t.path().join(".gitignore"), "*.zz\n").unwrap();
        let r = t.path().join("p");
        let mut host = started(&r);
        write(&r, ".git");
        wait_paths(&mut host, &[".git", "b"]);
        late();
        std::fs::write(r.join(".git"), "gitdir: ../main/.git/worktrees/p\n").unwrap();
        late();
        assert_eq!(view_paths(&mut host), set(&[".git", "b"]));
        write(t.path(), "main/.git/worktrees/p/HEAD");
        wait_paths(&mut host, &[".git", "a.zz", "b"]);
    }

    /// The `info/exclude` of the main repository applies in a linked worktree, for the walk and for new files.
    #[test]
    fn watch_linked_worktree_exclude() {
        let t = tree(&["main/a"]);
        let main = t.path().join("main");
        git(&main, &["init", "-q"]);
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-qm", "one"]);
        std::fs::create_dir_all(main.join(".git/info")).unwrap();
        std::fs::write(main.join(".git/info/exclude"), "*.ex\n").unwrap();
        git(&main, &["worktree", "add", "-q", "--detach", "../linked"]);
        let r = t.path().join("linked");
        write(&r, "old.ex");
        let mut host = started(&r);
        assert_eq!(view_paths(&mut host), set(&[".git", "a"]));
        write(&r, "new.ex");
        write(&r, "d/new.ex");
        // Events are handled in order.
        write(&r, "d/marker");
        wait_paths(&mut host, &[".git", "a", "d/marker"]);
        // The file lies outside the root, but is watched too.
        std::fs::write(main.join(".git/info/exclude"), "a\n").unwrap();
        wait_paths(&mut host, &[".git", "d/marker", "d/new.ex", "new.ex", "old.ex"]);
    }

    /// Makes `dir` a linked worktree of the repository `main`, as `git worktree add` does; returns the `info` that applies.
    fn link_worktree(main: &Path, dir: &Path) -> PathBuf {
        let git = main.join(".git");
        let own = git.join("worktrees").join(dir.file_name().unwrap());
        for file in [git.join("HEAD"), own.join("HEAD"), git.join("info/attributes")] {
            write(file.parent().unwrap(), file.file_name().unwrap().to_str().unwrap());
        }
        std::fs::write(own.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
        git.join("info")
    }

    /// Makes `<top>/<name>` a submodule of the repository `top`, as git does; returns the `info` that applies.
    fn add_submodule(top: &Path, name: &str) -> PathBuf {
        let own = top.join(".git/modules").join(name);
        for file in [".git/HEAD".to_string(), format!(".git/modules/{name}/HEAD")] {
            write(top, &file);
        }
        std::fs::create_dir_all(own.join("info")).unwrap();
        std::fs::create_dir_all(top.join(name)).unwrap();
        std::fs::write(top.join(name).join(".git"), format!("gitdir: ../.git/modules/{name}\n")).unwrap();
        own.join("info")
    }

    /// The file `path` is listed, or no longer.
    fn wait_listed(host: &mut Host<IndexService>, path: &str, listed: bool, what: &str) {
        let deadline = Instant::now() + WAIT;
        while view_paths(host).contains(path) != listed {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {path} listed: {listed}; {}",
                facts(host)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A rule for `*.ex` in `<info>/exclude` hides `path` while it is there, however the file is written.
    fn assert_exclude_followed(host: &mut Host<IndexService>, info: &Path, path: &str, what: &str) {
        let exclude = info.join("exclude");
        wait_listed(host, path, true, what);
        std::fs::write(&exclude, "*.ex\n").unwrap();
        wait_listed(host, path, false, &format!("{what}: written"));
        // As an editor that saves through another file.
        std::fs::write(info.join("exclude.new"), "# nothing\n").unwrap();
        std::fs::rename(info.join("exclude.new"), &exclude).unwrap();
        wait_listed(host, path, true, &format!("{what}: replaced"));
        std::fs::write(&exclude, "*.ex\n").unwrap();
        wait_listed(host, path, false, &format!("{what}: written again"));
        std::fs::remove_file(&exclude).unwrap();
        wait_listed(host, path, true, &format!("{what}: deleted"));
    }

    fn wait_idle(host: &mut Host<IndexService>) {
        eventually("the walks are done", || !status(host).indexing);
    }

    fn started_in_mode(root: &Path, recursive: bool) -> Host<IndexService> {
        if recursive {
            watch_hook::recursive(root);
        }
        started(root)
    }

    /// The `info/exclude` that a `.git` file leads to is followed like that of a normal repository; nothing else of the
    /// git directory matters, and nothing of it is listed.
    #[test]
    fn watch_exclude_of_git_files() {
        for recursive in [false, true] {
            for layout in ["worktree", "worktree below", "submodule"] {
                let what = format!("{layout}, recursive {recursive}");
                let (t, r) = project(&["x.ex", "sub/y.ex", "sub/deep/z.ex"]);
                let main = t.path().join("main");
                let (info, path) = match layout {
                    "worktree" => (link_worktree(&main, &r), "x.ex"),
                    "worktree below" => (link_worktree(&main, &r.join("sub")), "sub/y.ex"),
                    _ => (add_submodule(&r, "sub"), "sub/deep/z.ex"),
                };
                let mut host = started_in_mode(&r, recursive);
                let all = view_paths(&mut host);
                assert_exclude_followed(&mut host, &info, path, &what);
                // Late events included.
                settle(&mut host);
                let walks = status(&mut host).walks;
                for file in ["attributes", "exclude.lock", "sub/exclude", "../index"] {
                    write(&info, file);
                }
                std::fs::read(info.join("attributes")).unwrap();
                write(&r, "marker");
                wait_listed(&mut host, "marker", true, &what);
                std::thread::sleep(Duration::from_millis(500));
                assert_eq!(status(&mut host).walks, walks, "{what}");
                let mut want = all;
                want.insert("marker".to_string());
                assert_eq!(view_paths(&mut host), want, "{what}");
                assert_exclude_followed(&mut host, &info, path, &what);
            }
        }
    }

    /// Several worktrees of one repository, which is in the project itself or not.
    #[test]
    fn watch_exclude_shared_by_git_files() {
        for (recursive, inside) in [(false, false), (true, false), (false, true), (true, true)] {
            let recursive = recursive || cfg!(not(target_os = "linux"));
            let what = format!("recursive {recursive}, inside {inside}");
            let (t, r) = project(&["main/m.ex", "one/a.ex", "two/b.ex"]);
            let main = if inside { r.join("main") } else { t.path().join("main") };
            link_worktree(&main, &r.join("one"));
            let info = link_worktree(&main, &r.join("two"));
            let mut host = started_in_mode(&r, recursive);
            assert_exclude_followed(&mut host, &info, "one/a.ex", &what);
            assert_exclude_followed(&mut host, &info, "two/b.ex", &what);
            let watched = |want: bool, step: &str| {
                let want: BTreeSet<PathBuf> = want.then(|| info.canonicalize().unwrap()).into_iter().collect();
                eventually(&format!("{what}, {step}: only {want:?} is watched"), || {
                    watch_hook::watched_infos(&r) == want
                });
            };
            watched(!inside, "at first");
            // The first one goes, then the main checkout is no part of the project any more, and then it is again.
            std::fs::remove_dir_all(r.join("one")).unwrap();
            wait_listed(&mut host, "one/a.ex", false, &what);
            assert_exclude_followed(&mut host, &info, "two/b.ex", &format!("{what}, one is gone"));
            std::fs::write(r.join(".gitignore"), "/main/\n").unwrap();
            wait_listed(&mut host, "main/m.ex", false, &what);
            assert_exclude_followed(&mut host, &info, "two/b.ex", &format!("{what}, main is ignored"));
            // One recursive watch is on everything in the project.
            watched(!inside || !recursive, "main is ignored");
            std::fs::remove_file(r.join(".gitignore")).unwrap();
            wait_listed(&mut host, "main/m.ex", true, &what);
            assert_exclude_followed(&mut host, &info, "two/b.ex", &format!("{what}, main is back"));
            watched(!inside, "main is back");
            // The last one goes.
            std::fs::remove_file(r.join("two/.git")).unwrap();
            watched(false, "two is no worktree");
            if inside {
                assert_exclude_followed(&mut host, &info, "main/m.ex", &format!("{what}, no worktree left"));
            }
        }
    }

    /// The git directory of a submodule is a normal directory of the project.
    #[test]
    fn watch_exclude_in_a_listed_directory() {
        for recursive in [false, true] {
            let (_t, r) = project(&["store/HEAD", "store/info/attributes", "sub/a.ex"]);
            std::fs::write(r.join("sub/.git"), "gitdir: ../store\n").unwrap();
            let mut host = started_in_mode(&r, recursive);
            let what = format!("recursive {recursive}");
            assert_exclude_followed(&mut host, &r.join("store/info"), "sub/a.ex", &what);
            std::fs::write(r.join(".gitignore"), "/store/\n").unwrap();
            wait_listed(&mut host, "store/HEAD", false, &what);
            assert_exclude_followed(&mut host, &r.join("store/info"), "sub/a.ex", &format!("{what}, ignored"));
            // Moved with its `info`, and the `.git` file after it.
            rename(&r, "store", "other");
            std::fs::write(r.join("sub/.git"), "gitdir: ../other\n").unwrap();
            wait_listed(&mut host, "other/HEAD", true, &what);
            assert_exclude_followed(&mut host, &r.join("other/info"), "sub/a.ex", &format!("{what}, moved"));
        }
    }

    /// What applies follows the `.git` file: created, edited, replaced, removed, a directory instead, and back.
    #[test]
    fn watch_exclude_of_a_changed_git_file() {
        for (recursive, dir) in [(false, ""), (false, "sub"), (true, ""), (true, "sub")] {
            let what = |step: &str| format!("{step}, recursive {recursive}, in {dir:?}");
            let (t, r) = project(&["a.ex", "sub/b.ex"]);
            let path = if dir.is_empty() { "a.ex" } else { "sub/b.ex" };
            let top = if dir.is_empty() { r.clone() } else { r.join(dir) };
            let mut host = started_in_mode(&r, recursive);
            let one = link_worktree(&t.path().join("one"), &top);
            assert_exclude_followed(&mut host, &one, path, &what("created"));
            // Written in place: its name does not change. Both are complete, so nobody looks at the file again and again.
            let other = t.path().join("other");
            let two = link_worktree(&t.path().join("two"), &other.join(top.file_name().unwrap()));
            std::fs::write(two.join("exclude"), "*.ex\n").unwrap();
            std::fs::copy(other.join(top.file_name().unwrap()).join(".git"), top.join(".git")).unwrap();
            wait_listed(&mut host, path, false, &what("edited"));
            std::fs::remove_file(two.join("exclude")).unwrap();
            assert_exclude_followed(&mut host, &two, path, &what("edited"));
            wait_idle(&mut host);
            let walks = status(&mut host).walks;
            std::fs::write(one.join("exclude"), "*.ex\n").unwrap();
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(status(&mut host).walks, walks, "{}", what("the first one"));
            // Removed: the rule does not apply any more.
            std::fs::write(two.join("exclude"), "*.ex\n").unwrap();
            wait_listed(&mut host, path, false, &what("before the removal"));
            std::fs::remove_file(top.join(".git")).unwrap();
            wait_listed(&mut host, path, true, &what("removed"));
            // A repository of its own.
            for file in ["HEAD", "info/attributes"] {
                write(&top.join(".git"), file);
            }
            assert_exclude_followed(&mut host, &top.join(".git/info"), path, &what("a directory"));
            std::fs::remove_dir_all(top.join(".git")).unwrap();
            std::fs::remove_file(one.join("exclude")).unwrap();
            link_worktree(&t.path().join("one"), &top);
            assert_exclude_followed(&mut host, &one, path, &what("a file again"));
        }
    }

    /// The directory with the `.git` file is renamed, ignored, and moved away.
    #[test]
    fn watch_exclude_of_a_moved_git_file() {
        for recursive in [false, true] {
            let what = |step: &str| format!("{step}, recursive {recursive}");
            let (t, r) = project(&["keep", "a/b/x.ex"]);
            let info = link_worktree(&t.path().join("main"), &r.join("a/b"));
            let mut host = started_in_mode(&r, recursive);
            rename(&r, "a", "c");
            assert_exclude_followed(&mut host, &info, "c/b/x.ex", &what("renamed"));
            std::fs::write(r.join(".gitignore"), "/c/\n").unwrap();
            wait_listed(&mut host, "c/b/x.ex", false, &what("ignored"));
            std::fs::remove_file(r.join(".gitignore")).unwrap();
            assert_exclude_followed(&mut host, &info, "c/b/x.ex", &what("listed again"));
            rename(&r, "c", "../away");
            wait_paths(&mut host, &["keep"]);
            // Moved in from outside.
            rename(&r, "../away", "d");
            assert_exclude_followed(&mut host, &info, "d/b/x.ex", &what("moved in"));
        }
    }

    /// The `info` goes, or another one takes its place.
    #[test]
    fn watch_exclude_of_a_replaced_info() {
        for recursive in [false, true] {
            for submodule in [false, true] {
                let what = |step: &str| format!("{step}, recursive {recursive}, submodule {submodule}");
                let (t, r) = project(&["sub/a.ex"]);
                let info = match submodule {
                    true => add_submodule(&r, "sub"),
                    false => link_worktree(&t.path().join("main"), &r.join("sub")),
                };
                std::fs::write(info.join("exclude"), "*.ex\n").unwrap();
                let mut host = started_in_mode(&r, recursive);
                wait_listed(&mut host, "sub/a.ex", false, &what("at first"));
                std::thread::sleep(Duration::from_millis(500));
                let away = info.with_file_name("away");
                std::fs::rename(&info, &away).unwrap();
                wait_listed(&mut host, "sub/a.ex", true, &what("renamed"));
                std::fs::create_dir(&info).unwrap();
                assert_exclude_followed(&mut host, &info, "sub/a.ex", &what("created"));
                // At once, so that there is no time without one.
                std::fs::rename(&info, info.with_file_name("away2")).unwrap();
                std::fs::rename(&away, &info).unwrap();
                wait_listed(&mut host, "sub/a.ex", false, &what("replaced"));
                std::fs::remove_dir_all(&info).unwrap();
                wait_listed(&mut host, "sub/a.ex", true, &what("deleted"));
                std::fs::create_dir(&info).unwrap();
                assert_exclude_followed(&mut host, &info, "sub/a.ex", &what("created again"));
            }
        }
    }

    /// A project whose root is a linked worktree, with the `info` that applies. Hangs go by the canonical path.
    fn worktree_project(files: &[&str]) -> (TempDir, PathBuf, PathBuf) {
        let (t, r) = project(files);
        let info = link_worktree(&t.path().join("main"), &r);
        let (r, info) = (r.canonicalize().unwrap(), info.canonicalize().unwrap());
        (t, r, info)
    }

    /// The `exclude` changes after the walk read it and before it is watched.
    #[test]
    fn watch_exclude_changed_before_it_is_watched() {
        for text in [None, Some("# nothing\n"), Some("*.ex\n")] {
            let (_t, r, info) = worktree_project(&["a.ex"]);
            if let Some(text) = text {
                std::fs::write(info.join("exclude"), text).unwrap();
            }
            let hidden = text == Some("*.ex\n");
            watch_hook::hang(&r, Point::GitInfo);
            let mut host = started(&r);
            watch_hook::wait_hung(&r, Point::GitInfo);
            assert_eq!(view_paths(&mut host).contains("a.ex"), !hidden);
            let before = walks_at_start(&mut host);
            match hidden {
                true => std::fs::remove_file(info.join("exclude")).unwrap(),
                false => std::fs::write(info.join("exclude"), "*.ex\n").unwrap(),
            }
            watch_hook::answer(&r, Point::GitInfo);
            wait_listed(&mut host, "a.ex", hidden, &format!("{text:?}"));
            // An `exclude` that did not change starts no walk.
            wait_idle(&mut host);
            std::thread::sleep(Duration::from_millis(500));
            let walks = status(&mut host).walks - before;
            // FSEvents occasionally tells of the change too, although it was before the watch, and a walk follows from any
            // event about an `exclude`.
            let most = if cfg!(target_os = "macos") { 2 } else { 1 };
            assert!((1..=most).contains(&walks), "{text:?}: {walks} walks followed; {}", facts(&mut host));
        }
    }

    /// The disk with the git directory hangs, that of the project does not: requests are answered, events are handled, also
    /// while a walk hangs, and the instance can be stopped.
    #[test]
    fn hang_of_a_git_directory() {
        let points = [Point::GitInfo, Point::GitFile];
        for stop in [false, true] {
            let (_t, r, info) = worktree_project(&["a.ex", "d/b.ex"]);
            let mut host = started(&r);
            assert_exclude_followed(&mut host, &info, "a.ex", "before");
            wait_idle(&mut host);
            for point in points {
                watch_hook::hang(&r, point);
            }
            // Directories that go have the `info` looked for again.
            std::fs::remove_dir_all(r.join("d")).unwrap();
            watch_hook::wait_hung(&r, Point::GitInfo);
            wait_paths(&mut host, &[".git", "a.ex"]);
            write(&r, "e/c.ex");
            wait_paths(&mut host, &[".git", "a.ex", "e/c.ex"]);
            assert_answers(&mut host, &[".git", "a.ex", "e/c.ex"]);
            assert!(status(&mut host).watching);
            let rescan = host.begin_stream(Request::Rescan).unwrap();
            watch_hook::wait_hung(&r, Point::GitFile);
            // The rules of the last walk are used.
            write(&r, "e/f/new");
            std::fs::remove_file(r.join("a.ex")).unwrap();
            wait_paths(&mut host, &[".git", "e/c.ex", "e/f/new"]);
            assert_answers(&mut host, &[".git", "e/c.ex", "e/f/new"]);
            assert_eq!(points.map(|point| watch_hook::hung(&r, point)), [(1, 1), (1, 1)]);
            if stop {
                assert_eq!(host.stop(), InstanceState::Stopped);
            }
            for point in points {
                watch_hook::answer(&r, point);
            }
            if stop {
                eventually("the watcher is gone", || watch_hook::watched(&r).is_none());
            } else {
                assert_eq!(host.finish_stream::<usize>(rescan).items, vec![3]);
                assert_follows(&mut host, &r, &["", "e", "e/f"], "answers again");
                assert_exclude_followed(&mut host, &info, "e/c.ex", "answers again");
            }
        }
    }

    /// The git directory is looked at again and again because it is not complete, and its disk hangs.
    #[test]
    fn hang_of_an_incomplete_git_directory() {
        let (_t, r, info) = worktree_project(&["a.ex"]);
        std::fs::remove_dir_all(&info).unwrap();
        let mut host = started(&r);
        watch_hook::hang(&r, Point::GitFile);
        watch_hook::wait_hung(&r, Point::GitFile);
        write(&r, "d/b");
        wait_paths(&mut host, &[".git", "a.ex", "d/b"]);
        assert_answers(&mut host, &[".git", "a.ex", "d/b"]);
        watch_hook::answer(&r, Point::GitFile);
        std::fs::create_dir(&info).unwrap();
        assert_exclude_followed(&mut host, &info, "a.ex", "created");
    }

    /// Files that appear after a rule was changed and before the walk reads it are handled with the old rules, but do not
    /// stay in the index.
    #[test]
    fn watch_exclude_changed_with_events_before_the_walk() {
        for below in [false, true] {
            let (t, r) = project(&["a.ex", "sub/b.ex"]);
            let r = r.canonicalize().unwrap();
            let top = if below { r.join("sub") } else { r.clone() };
            let info = link_worktree(&t.path().join("main"), &top);
            let mut host = started(&r);
            let new = if below { "sub/new.ex" } else { "new.ex" };
            assert_exclude_followed(&mut host, &info, if below { "sub/b.ex" } else { "a.ex" }, "before");
            wait_idle(&mut host);
            watch_hook::hang(&top, Point::GitFile);
            std::fs::write(info.join("exclude"), "*.ex\n").unwrap();
            watch_hook::wait_hung(&top, Point::GitFile);
            write(&r, new);
            wait_listed(&mut host, new, true, "the walk hangs");
            watch_hook::answer(&top, Point::GitFile);
            wait_listed(&mut host, new, false, "the walks are done");
            wait_fresh(&mut host, &r, "at the end");
        }
    }

    /// An `info` that cannot be watched does not end the watching of the project; its `exclude` applies at the next walk.
    #[cfg(target_os = "linux")]
    #[test]
    fn watch_exclude_that_cannot_be_watched() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, r, info) = worktree_project(&["a.ex"]);
        // Enough to read files in it, not to watch it.
        std::fs::set_permissions(&info, std::fs::Permissions::from_mode(0o300)).unwrap();
        let mut host = started(&r);
        write(&r, "b.ex");
        wait_paths(&mut host, &[".git", "a.ex", "b.ex"]);
        std::thread::sleep(Duration::from_millis(500));
        assert!(status(&mut host).watching);
        // Not for root, who can watch it.
        if std::fs::read_dir(&info).is_err() {
            assert_eq!(watch_hook::watched_infos(&r), BTreeSet::new());
            assert_eq!(status(&mut host).walks, 1);
        }
        std::fs::write(info.join("exclude"), "*.ex\n").unwrap();
        host.call::<usize>(Request::Rescan).unwrap();
        assert_eq!(view_paths(&mut host), set(&[".git"]));
        // From the next walk on it can be.
        std::fs::set_permissions(&info, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_file(info.join("exclude")).unwrap();
        host.call::<usize>(Request::Rescan).unwrap();
        assert_exclude_followed(&mut host, &info, "a.ex", "with permission");
    }

    /// The limits of inotify end the watching, as for any directory.
    #[test]
    fn watch_exclude_at_the_limits() {
        for instances in [false, true] {
            let (t, r) = project(&["a"]);
            let mut host = started(&r);
            match instances {
                true => watch_hook::fail_backend(&r),
                false => watch_hook::limit_watches(&r),
            }
            write(&r, "b");
            wait_paths(&mut host, &["a", "b"]);
            assert!(status(&mut host).watching);
            link_worktree(&t.path().join("main"), &r);
            let message = watch_failure(&mut host);
            let want = if instances { "simulated backend failure" } else { "the file watch limit is reached" };
            assert!(message.contains(want), "{message}");
            assert!(!status(&mut host).watching);
            assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 3);
        }
    }

    /// The path that a watched `info` has in the end.
    fn wait_watched_infos(root: &Path, infos: &[&Path], what: &str) {
        let want: BTreeSet<PathBuf> = infos.iter().map(|info| info.canonicalize().unwrap()).collect();
        eventually(&format!("{what}: only {want:?} is watched"), || watch_hook::watched_infos(root) == want);
    }

    /// The main repository is renamed and the worktree repaired, and another repository takes its old place. Whether the
    /// new name sorts before the old one must not matter.
    #[test]
    fn watch_exclude_of_a_renamed_repository() {
        for name in ["alpha", "zeta"] {
            let (t, r) = project(&["one/a.ex", "two/b.ex"]);
            let (main, renamed) = (t.path().join("main"), t.path().join(name));
            let info = link_worktree(&main, &r.join("one"));
            let mut host = started(&r);
            assert_exclude_followed(&mut host, &info, "one/a.ex", name);
            // Else a walk can find the worktree without a repository, which ends the watch.
            settle(&mut host);
            std::fs::rename(&main, &renamed).unwrap();
            // As `git worktree repair`.
            let info = link_worktree(&renamed, &r.join("one"));
            settle(&mut host);
            // By its present path, which is what counts on macOS.
            assert_eq!(watch_hook::watched_infos(&r), BTreeSet::from([info.canonicalize().unwrap()]));
            assert_exclude_followed(&mut host, &info, "one/a.ex", &format!("{name}, repaired"));
            let other = link_worktree(&main, &r.join("two"));
            settle(&mut host);
            assert_exclude_followed(&mut host, &info, "one/a.ex", &format!("{name}, beside another one"));
            assert_exclude_followed(&mut host, &other, "two/b.ex", &format!("{name}, the other one"));
            wait_watched_infos(&r, &[&info, &other], name);
        }
    }

    /// The watcher thread reads the rules of a new worktree first, while a walk runs that finds others.
    #[test]
    fn watch_exclude_changed_after_the_watcher_read_it() {
        let (t, r) = project(&["keep"]);
        let r = r.canonicalize().unwrap();
        write(t.path(), "wt/a/x.ex");
        let info = link_worktree(&t.path().join("main"), &t.path().join("wt"));
        let mut host = started(&r);
        // Not watched before the end, so no event tells of the change.
        watch_hook::hang(&r, Point::GitInfo);
        watch_hook::hang(&r, Point::IgnoreFiles);
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        watch_hook::wait_hung(&r, Point::IgnoreFiles);
        std::fs::rename(t.path().join("wt"), r.join("wt")).unwrap();
        wait_paths(&mut host, &["keep", "wt/.git", "wt/a/x.ex"]);
        std::fs::write(info.join("exclude"), "*.ex\n").unwrap();
        watch_hook::answer(&r, Point::IgnoreFiles);
        assert_eq!(host.finish_stream::<usize>(rescan).status, StreamEnd::Done);
        watch_hook::answer(&r, Point::GitInfo);
        wait_paths(&mut host, &["keep", "wt/.git"]);
    }

    /// Starts an instance on a project with the linked worktrees `one` and `two` of different repositories. The `exclude` of
    /// the second one has changed since, but its event was lost.
    fn started_with_a_silent_exclude() -> (TempDir, PathBuf, Host<IndexService>) {
        let (t, r) = project(&["one/a.ex", "two/b.ex"]);
        let one = link_worktree(&t.path().join("main1"), &r.join("one"));
        let two = link_worktree(&t.path().join("main2"), &r.join("two"));
        std::fs::write(two.join("exclude"), "").unwrap();
        watch_hook::mute_git_events(&r, true);
        let mut host = started(&r);
        wait_watched_infos(&r, &[&one, &two], "at first");
        // After the comparison that follows from the new watches.
        std::thread::sleep(Duration::from_millis(500));
        let walks = status(&mut host).walks;
        if cfg!(target_os = "linux") {
            // FSEvents can tell of what was there before.
            assert_eq!(walks, 1);
        }
        std::fs::write(two.join("exclude"), "*.ex\n").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(view_paths(&mut host).contains("two/b.ex"));
        assert_eq!(status(&mut host).walks, walks);
        watch_hook::mute_git_events(&r, false);
        (t, r, host)
    }

    /// Lost events of the backend for the `info` directories: they are watched again and compared with the rules.
    #[test]
    fn watch_exclude_after_lost_events() {
        let (t, r, mut host) = started_with_a_silent_exclude();
        watch_hook::lose_git_events(&r);
        wait_listed(&mut host, "two/b.ex", false, "lost events");
        let two = t.path().join("main2/.git/info");
        assert_exclude_followed_from_hidden(&mut host, &two, "two/b.ex", "lost events");
    }

    /// As [`assert_exclude_followed`], when the rule is there already.
    fn assert_exclude_followed_from_hidden(host: &mut Host<IndexService>, info: &Path, path: &str, what: &str) {
        std::fs::remove_file(info.join("exclude")).unwrap();
        assert_exclude_followed(host, info, path, what);
    }

    /// On macOS the end of one watch interrupts the others, so they are compared with the rules then.
    #[test]
    fn watch_exclude_when_another_watch_ends() {
        let (t, r, mut host) = started_with_a_silent_exclude();
        // No walk follows from this.
        std::fs::rename(r.join("one"), t.path().join("one")).unwrap();
        wait_listed(&mut host, "two/b.ex", false, "another watch ended");
        // The `info` itself goes.
        let (t, r, mut host) = started_with_a_silent_exclude();
        std::fs::remove_dir_all(t.path().join("main1/.git/info")).unwrap();
        wait_listed(&mut host, "two/b.ex", false, "another info is gone");
        drop((r, host));
    }

    /// A directory with a `.git` file leaves the project, and another one takes its name; no walk follows from either.
    #[test]
    fn watch_exclude_of_a_directory_that_leaves() {
        let (t, r) = project(&["sub/x.ex"]);
        let one = link_worktree(&t.path().join("main1"), &r.join("sub"));
        write(&t.path().join("next"), "y.ex");
        let two = link_worktree(&t.path().join("main2"), &t.path().join("next"));
        std::fs::write(two.join("exclude"), "*.ex\n").unwrap();
        let mut host = started(&r);
        let walks = walks_at_start(&mut host);
        wait_watched_infos(&r, &[&one], "at first");
        std::fs::rename(r.join("sub"), t.path().join("away")).unwrap();
        wait_paths(&mut host, &[]);
        wait_watched_infos(&r, &[], "gone");
        std::fs::rename(t.path().join("next"), r.join("sub")).unwrap();
        wait_paths(&mut host, &["sub/.git"]);
        wait_watched_infos(&r, &[&two], "another one");
        assert_eq!(status(&mut host).walks, walks);
    }

    /// Waits until what happened before is likely to have been handled, whatever is put off included.
    fn settle(host: &mut Host<IndexService>) {
        std::thread::sleep(Duration::from_millis(1200));
        wait_idle(host);
    }

    /// Runs `change` and checks how many walks follow, also later.
    fn assert_walks(host: &mut Host<IndexService>, walks: u64, what: &str, change: impl FnOnce()) {
        wait_idle(host);
        let before = status(host).walks;
        change();
        if walks > 0 {
            eventually(&format!("{what}: a walk"), || status(host).walks > before);
        }
        settle(host);
        assert_eq!(status(host).walks, before + walks, "{what}");
    }

    /// A change of the rules is one walk, also when the watcher thread has used the old ones.
    #[test]
    fn watch_exclude_changed_walks_once() {
        let (_t, r, info) = worktree_project(&["a.ex"]);
        let mut host = started(&r);
        wait_watched_infos(&r, &[&info], "at first");
        for (i, text) in ["*.ex\n", "*.zz\n"].into_iter().enumerate() {
            write(&r, &format!("new{i}"));
            wait_listed(&mut host, &format!("new{i}"), true, "before");
            std::fs::write(info.join("exclude.new"), text).unwrap();
            assert_walks(&mut host, 1, text, || {
                std::fs::rename(info.join("exclude.new"), info.join("exclude")).unwrap();
            });
        }
    }

    /// An ignore file or a `.git` that goes at once, after a walk has read it: the debouncer drops both events.
    #[test]
    fn watch_short_lived_rules_during_walk() {
        for (recursive, git) in [(false, false), (false, true), (true, false), (true, true)] {
            let what = format!("recursive {recursive}, git {git}");
            let (t, r) = project(&["sub/a.ex", "b"]);
            let main = t.path().join("main");
            // Prepared, since it has to be quick.
            let info = link_worktree(&main, &t.path().join("prepared/sub"));
            std::fs::write(info.join("exclude"), "*.ex\n").unwrap();
            std::fs::write(t.path().join("ignore"), "*.ex\n").unwrap();
            let (from, name) = if git { ("prepared/sub/.git", "sub/.git") } else { ("ignore", "sub/.gitignore") };
            let probe = hook::install(&r);
            let mut host = started_in_mode(&r, recursive);
            probe.hold();
            std::fs::copy(t.path().join(from), r.join(name)).unwrap();
            let rescan = host.begin_stream(Request::Rescan).unwrap();
            assert!(probe.wait_reached(2));
            std::fs::remove_file(r.join(name)).unwrap();
            probe.release();
            assert_eq!(host.finish_stream::<usize>(rescan).status, StreamEnd::Done);
            eventually(&what, || view_paths(&mut host) == set(&["b", "sub/a.ex"]) && !status(&mut host).indexing);
            settle(&mut host);
            assert_eq!(view_paths(&mut host), set(&["b", "sub/a.ex"]), "{what}");
        }
    }

    /// The removal of an ignore file is one walk, though it is told twice; a save by rename too; and git's lock files and
    /// the removal of a directory that was never listed are none.
    #[test]
    fn watch_removed_rules_walk_once() {
        for recursive in [false, true] {
            let t = tree(&["a", "sub/b", ".git/HEAD", ".git/info/exclude", "build/c"]);
            let r = t.path();
            std::fs::write(r.join(".gitignore"), "build/\n").unwrap();
            write(r, "sub/.gitignore");
            let mut host = started_in_mode(r, recursive);
            walks_at_start(&mut host);
            let what = |step: &str| format!("{step}, recursive {recursive}");
            assert_walks(&mut host, 1, &what("removed"), || std::fs::remove_file(r.join("sub/.gitignore")).unwrap());
            std::fs::write(r.join("new"), "*.zz\nbuild/\n").unwrap();
            assert_walks(&mut host, 1, &what("saved"), || rename(r, "new", ".gitignore"));
            assert_walks(&mut host, 1, &what("exclude"), || std::fs::remove_file(r.join(".git/info/exclude")).unwrap());
            assert_walks(&mut host, 0, &what("locks"), || {
                for lock in [".git/index.lock", ".git/HEAD.lock", ".git/info/exclude.lock", "build/.gitignore"] {
                    write(r, lock);
                    std::fs::remove_file(r.join(lock)).unwrap();
                }
            });
        }
    }

    /// The root is replaced by another worktree.
    #[test]
    fn watch_exclude_of_a_replaced_root() {
        for recursive in [false, true] {
            let what = |step: &str| format!("{step}, recursive {recursive}");
            let (t, r) = project(&["old.ex"]);
            let one = link_worktree(&t.path().join("one"), &r);
            let mut host = started_in_mode(&r, recursive);
            assert_exclude_followed(&mut host, &one, "old.ex", &what("the first root"));
            std::fs::rename(&r, t.path().join("away")).unwrap();
            write(&r, "new.ex");
            let two = link_worktree(&t.path().join("two"), &r);
            assert_exclude_followed(&mut host, &two, "new.ex", &what("another repository"));
            std::fs::rename(&r, t.path().join("away2")).unwrap();
            write(&r, "last.ex");
            link_worktree(&t.path().join("two"), &r);
            assert_exclude_followed(&mut host, &two, "last.ex", &what("the same one"));
        }
    }

    /// A symbolic link is an entry while it leads to a file, whatever happens to its target.
    #[cfg(unix)]
    #[test]
    fn watch_link_follows_its_target() {
        use std::os::unix::fs::symlink;
        let t = tree(&["real/there", "keep"]);
        let r = t.path();
        std::fs::create_dir(r.join("links")).unwrap();
        symlink("../real/there", r.join("links/listed")).unwrap();
        symlink("../real/later", r.join("links/dangling")).unwrap();
        symlink("dangling", r.join("links/chain")).unwrap();
        let mut host = started(r);
        assert_eq!(view_paths(&mut host), set(&["keep", "links/listed", "real/there"]));
        // The target appears; a link to the link follows too.
        write(r, "real/later");
        wait_paths(&mut host, &["keep", "links/chain", "links/dangling", "links/listed", "real/later", "real/there"]);
        // The target goes.
        std::fs::remove_file(r.join("real/there")).unwrap();
        wait_paths(&mut host, &["keep", "links/chain", "links/dangling", "real/later"]);
        // The directory of the targets goes and comes back; a rescan in between forgets nothing.
        rename(r, "real", "moved");
        wait_paths(&mut host, &["keep", "moved/later"]);
        host.call::<usize>(Request::Rescan).unwrap();
        rename(r, "moved", "real");
        wait_paths(&mut host, &["keep", "links/chain", "links/dangling", "real/later"]);
        // Links that are created later, alone and in a directory that is moved in; ignored ones stay out.
        std::fs::write(r.join(".gitignore"), "skipped\n").unwrap();
        symlink("real/new", r.join("top")).unwrap();
        symlink("real/new", r.join("skipped")).unwrap();
        let outside = tree(&[]);
        std::fs::create_dir(outside.path().join("dir")).unwrap();
        symlink("../real/new", outside.path().join("dir/inner")).unwrap();
        std::fs::rename(outside.path().join("dir"), r.join("dir")).unwrap();
        eventually("the directory is watched", || watched(r).contains("dir"));
        write(r, "marker");
        let all = [".gitignore", "keep", "links/chain", "links/dangling", "marker", "real/later"];
        wait_paths(&mut host, &all);
        write(r, "real/new");
        let with_new: Vec<&str> = all.iter().copied().chain(["dir/inner", "real/new", "top"]).collect();
        wait_paths(&mut host, &with_new);
        // A link that is replaced by a file is that file.
        std::fs::remove_file(r.join("top")).unwrap();
        write(r, "top");
        std::fs::remove_file(r.join("real/new")).unwrap();
        wait_paths(&mut host, &all.iter().copied().chain(["top"]).collect::<Vec<_>>());
        wait_fresh(&mut host, r, "at the end");
    }

    /// The target changes while a walk runs, after the walk listed the link.
    #[cfg(unix)]
    #[test]
    fn watch_link_target_changed_during_walk() {
        let t = tree(&["target", "keep"]);
        let r = t.path();
        std::os::unix::fs::symlink("target", r.join("link")).unwrap();
        let probe = hook::install(r);
        probe.hold();
        let mut host = Host::<IndexService>::start(args(r));
        assert!(probe.wait_reached(1));
        std::fs::remove_file(r.join("target")).unwrap();
        wait_paths(&mut host, &["keep"]);
        probe.release();
        wait_indexed(&mut host, 1);
        assert_eq!(view_paths(&mut host), set(&["keep"]));
    }

    /// Links that a new ignore rule hides stay out, although they are looked at while the walk with that rule runs.
    #[cfg(unix)]
    #[test]
    fn watch_links_hidden_by_a_new_rule_during_walk() {
        use std::os::unix::fs::symlink;
        for looked_at in [false, true] {
            let t = tree(&["target", "mods/bin/file"]);
            let r = t.path();
            symlink("../../target", r.join("mods/bin/listed")).unwrap();
            symlink("../../later", r.join("mods/bin/dangling")).unwrap();
            let probe = hook::install(r);
            let mut host = started(r);
            if looked_at {
                write(r, "marker");
                std::thread::sleep(Duration::from_millis(500));
            }
            probe.hold();
            std::fs::write(r.join(".gitignore"), "mods/\n").unwrap();
            assert!(probe.wait_reached(2));
            write(r, "later");
            eventually("the new target is listed", || view_paths(&mut host).contains("later"));
            // The links are looked at 100 ms after a change.
            std::thread::sleep(Duration::from_millis(500));
            probe.release();
            eventually("the walk is done", || status(&mut host).walks == 2);
            let mut want = set(&[".gitignore", "later", "target"]);
            want.extend(looked_at.then(|| "marker".to_string()));
            assert_eq!(view_paths(&mut host), want, "looked at before: {looked_at}");
        }
    }

    /// Links in a project, as `(name, path outside of it)`; starts an instance and waits for its first look at them.
    #[cfg(unix)]
    fn started_with_links(root: &Path, outside: &Path, links: &[(&str, &str)]) -> Host<IndexService> {
        for (link, target) in links {
            std::os::unix::fs::symlink(outside.join(target), root.join(link)).unwrap();
        }
        let host = started(root);
        eventually("the first look at the links", || watch_hook::link_looks(root) > 0);
        host
    }

    /// Waits until the next request has the links looked at and waits for that.
    #[cfg(unix)]
    fn rest_links(host: &mut Host<IndexService>, root: &Path) {
        eventually("the links to be left alone", || {
            let ready = watch_hook::links_ready(root);
            if ready && watch_hook::links_slow(root) {
                // The machine was busy. This look tells that it is not any more.
                status(host);
                return false;
            }
            ready
        });
    }

    /// A change of a target outside the project makes no event, but the next request notices it, whatever it asks for.
    #[cfg(unix)]
    #[test]
    fn watch_link_target_outside() {
        let t = tree(&["keep", "ignored/target"]);
        let r = t.path();
        std::fs::write(r.join(".gitignore"), "ignored/\n").unwrap();
        let outside = tree(&["there"]);
        let o = outside.path();
        std::os::unix::fs::symlink("ignored/target", r.join("skewed")).unwrap();
        let mut host = started_with_links(r, o, &[("listed", "there"), ("dangling", "later")]);
        // A walk can take up changes, which are in the number of its `:indexed` then and in no `:changed`.
        let walks = walks_at_start(&mut host);
        std::os::unix::fs::symlink("dangling", r.join("chain")).unwrap();
        assert_eq!(view_paths(&mut host), set(&[".gitignore", "keep", "listed", "skewed"]));
        // The new link is handled before the targets change.
        write(r, "marker");
        wait_paths(&mut host, &[".gitignore", "keep", "listed", "marker", "skewed"]);
        std::thread::sleep(Duration::from_millis(500));

        rest_links(&mut host, r);
        std::fs::remove_file(o.join("there")).unwrap();
        assert_eq!(view_paths(&mut host), set(&[".gitignore", "keep", "marker", "skewed"]), "deleted");
        rest_links(&mut host, r);
        write(o, "later");
        let all = [".gitignore", "chain", "dangling", "keep", "marker", "skewed"];
        assert_eq!(all_paths(&mut host), set(&all), "created");
        rest_links(&mut host, r);
        std::fs::remove_file(o.join("later")).unwrap();
        std::fs::create_dir(o.join("later")).unwrap();
        assert_eq!(status(&mut host).files, 4, "replaced by a directory");
        rest_links(&mut host, r);
        std::fs::remove_dir(o.join("later")).unwrap();
        write(o, "later");
        assert_eq!(view_paths(&mut host), set(&all), "replaced by a file");
        rest_links(&mut host, r);
        std::fs::remove_file(r.join("ignored/target")).unwrap();
        assert!(!view_paths(&mut host).contains("skewed"), "in an ignored directory");
        // Reported as any other change: the marker, there, later and its chain four times, the ignored target.
        wait_changed(&mut host, 1 + 4, 1 + 2 + 1);
        assert_eq!(status(&mut host).walks, walks);
    }

    /// Links to targets outside that are created, moved in, replaced and removed while the project is watched.
    #[cfg(unix)]
    #[test]
    fn watch_new_links_to_targets_outside() {
        use std::os::unix::fs::symlink;
        let t = tree(&["keep", "file"]);
        let r = t.path();
        let outside = tree(&["there", "in/file"]);
        let o = outside.path();
        std::fs::write(r.join(".gitignore"), "skipped\n").unwrap();
        let mut host = started(r);
        symlink(o.join("there"), r.join("link")).unwrap();
        symlink(o.join("there"), r.join("skipped")).unwrap();
        symlink(o.join("nothing"), r.join("dangling")).unwrap();
        symlink(o.join("there"), o.join("in/link")).unwrap();
        std::fs::rename(o.join("in"), r.join("in")).unwrap();
        wait_paths(&mut host, &[".gitignore", "file", "in/file", "in/link", "keep", "link"]);
        // A file becomes a link that leads nowhere, and a link one that leads elsewhere.
        for (target, path) in [("nothing", "file"), ("nothing", "link"), ("there", "dangling")] {
            symlink(o.join(target), r.join("next")).unwrap();
            rename(r, "next", path);
        }
        wait_paths(&mut host, &[".gitignore", "dangling", "in/file", "in/link", "keep"]);
        // A directory becomes a link.
        std::fs::remove_dir_all(r.join("in")).unwrap();
        symlink(o.join("there"), r.join("in")).unwrap();
        wait_paths(&mut host, &[".gitignore", "dangling", "in", "keep"]);
        std::fs::remove_file(r.join("dangling")).unwrap();
        std::fs::remove_file(r.join("in")).unwrap();
        write(r, "in/new");
        wait_paths(&mut host, &[".gitignore", "in/new", "keep"]);
        assert_follows(&mut host, r, &["in"], "at the end");
    }

    /// A new link need not wait until all of them are looked at again, which can be late when there are many.
    #[cfg(unix)]
    #[test]
    fn watch_new_link_is_looked_at_first() {
        let t = tree(&["keep"]);
        let r = t.path();
        let outside = tree(&["a", "b"]);
        let mut host = started_with_links(r, outside.path(), &[("a", "a")]);
        rest_links(&mut host, r);
        let (b, looks) = (r.join("b"), watch_hook::link_looks(r));
        watch_hook::hang(&b, Point::LinkLook);
        std::os::unix::fs::symlink(outside.path().join("b"), &b).unwrap();
        watch_hook::wait_hung(&b, Point::LinkLook);
        assert_eq!(watch_hook::link_looks(r), looks);
        watch_hook::answer(&b, Point::LinkLook);
        wait_paths(&mut host, &["a", "b", "keep"]);
    }

    /// Requests look neither at links whose targets are watched nor, in a project without links, at anything. When such a
    /// link leads outside all of a sudden, they do.
    #[cfg(unix)]
    #[test]
    fn requests_leave_links_inside_alone() {
        use std::os::unix::fs::symlink;
        let outside = tree(&["dir/target"]);
        for links in [false, true] {
            let t = tree(&["dir/target", "keep"]);
            let r = t.path();
            if links {
                symlink("dir/target", r.join("link")).unwrap();
                symlink("link", r.join("chain")).unwrap();
                symlink("later", r.join("dangling")).unwrap();
            }
            let mut host = started(r);
            // Longer than it takes to find out where the links lead.
            std::thread::sleep(Duration::from_millis(1000));
            for _ in 0..10 {
                view_paths(&mut host);
                std::thread::sleep(Duration::from_millis(60));
            }
            assert_eq!(watch_hook::link_looks(r), 0, "links: {links}");
            if !links {
                continue;
            }
            // The watcher thread does not look at them any more then.
            watch_hook::hang(&r.join("chain"), Point::LinkLook);
            rename(r, "dir", "old");
            symlink(outside.path().join("dir"), r.join("dir")).unwrap();
            watch_hook::wait_hung(&r.join("chain"), Point::LinkLook);
            std::thread::sleep(Duration::from_millis(500));
            rename(r, "keep", "kept");
            wait_paths(&mut host, &["chain", "kept", "link", "old/target"]);
            watch_hook::answer(&r.join("chain"), Point::LinkLook);
            std::thread::sleep(Duration::from_millis(500));
            // Requests do not wait again before one of them got a quick answer.
            status(&mut host);
            rest_links(&mut host, r);
            std::fs::remove_file(outside.path().join("dir/target")).unwrap();
            assert_eq!(view_paths(&mut host), set(&["kept", "old/target"]));
        }
    }

    /// Typing does not look at the links at every key, and what changes between two looks is not missed even if no other
    /// request follows.
    #[cfg(unix)]
    #[test]
    fn typing_does_not_look_at_links_at_every_key() {
        let t = tree(&["keep"]);
        let outside = tree(&["there"]);
        let mut host = started_with_links(t.path(), outside.path(), &[("link", "there")]);
        rest_links(&mut host, t.path());
        let (begin, looks) = (Instant::now(), watch_hook::link_looks(t.path()));
        for _ in 0..200 {
            assert_eq!(view_paths(&mut host), set(&["keep", "link"]));
        }
        std::fs::remove_file(outside.path().join("there")).unwrap();
        view_paths(&mut host);
        // One at once, then one every 500 ms.
        let most = 2 + begin.elapsed().as_millis() as usize / 500;
        let looks = watch_hook::link_looks(t.path()) - looks;
        assert!((1..=most).contains(&looks), "{looks} looks, at most {most}");
        wait_changed(&mut host, 0, 1);
        assert_eq!(view_paths(&mut host), set(&["keep"]));
    }

    /// A request that is already waiting when an earlier one finds a change gets the change too.
    #[cfg(unix)]
    #[test]
    fn requests_behind_one_that_finds_a_changed_link_target() {
        let t = tree(&["keep"]);
        let outside = tree(&["there"]);
        let probe = hook::install(t.path());
        let mut host = started_with_links(t.path(), outside.path(), &[("link", "there")]);
        rest_links(&mut host, t.path());
        probe.hold_queries();
        let mut queries = vec![host.begin_stream(query("", 10, false)).unwrap()];
        probe.wait_queries(1);
        rest_links(&mut host, t.path());
        std::fs::remove_file(outside.path().join("there")).unwrap();
        queries.extend((0..3).map(|_| host.begin_stream(query("", 10, false)).unwrap()));
        probe.release_queries();
        let totals = queries.into_iter().map(|query| host.finish_stream::<QueryReply>(query).items[0].total);
        assert_eq!(totals.collect::<Vec<_>>(), vec![2, 1, 1, 1]);
    }

    /// The disk of a target outside does not answer: requests are answered, the project is watched, links included whose
    /// targets are in it, and what was found before the hang counts. One thread hangs, whatever is asked for.
    #[cfg(unix)]
    #[test]
    fn hang_of_a_link_target() {
        let t = tree(&["keep", "target"]);
        let r = t.path();
        let outside = tree(&["a", "b", "z"]);
        let o = outside.path();
        std::os::unix::fs::symlink("target", r.join("inside")).unwrap();
        let mut host = started_with_links(r, o, &[("a", "a"), ("b", "b"), ("z", "z")]);
        assert_eq!(view_paths(&mut host), set(&["a", "b", "inside", "keep", "target", "z"]));
        rest_links(&mut host, r);
        watch_hook::hang(&r.join("b"), Point::LinkLook);
        for target in ["a", "b", "z"] {
            std::fs::remove_file(o.join(target)).unwrap();
        }
        let begin = Instant::now();
        view_paths(&mut host);
        watch_hook::wait_hung(&r.join("b"), Point::LinkLook);
        wait_paths(&mut host, &["b", "inside", "keep", "target", "z"]);
        assert_answers(&mut host, &["b", "inside", "keep", "target", "z"]);
        assert!(begin.elapsed() < Duration::from_secs(4), "{:?}", begin.elapsed());
        // Events are handled, also about a link that leads outside.
        std::fs::remove_file(r.join("target")).unwrap();
        write(r, "d/new");
        wait_paths(&mut host, &["b", "d/new", "keep", "z"]);
        std::fs::remove_file(r.join("z")).unwrap();
        std::os::unix::fs::symlink(o.join("later"), r.join("y")).unwrap();
        write(r, "z");
        std::fs::remove_file(r.join("keep")).unwrap();
        write(r, "target");
        wait_paths(&mut host, &["b", "d/new", "inside", "target", "z"]);
        assert_eq!(watch_hook::hung(&r.join("b"), Point::LinkLook), (1, 1));
        write(o, "later");
        watch_hook::answer(&r.join("b"), Point::LinkLook);
        wait_paths(&mut host, &["d/new", "inside", "target", "y", "z"]);
        // As before the hang, once a request got a quick answer again.
        std::thread::sleep(Duration::from_millis(500));
        status(&mut host);
        rest_links(&mut host, r);
        std::fs::remove_file(o.join("later")).unwrap();
        assert_eq!(view_paths(&mut host), set(&["d/new", "inside", "target", "z"]));
        assert_follows(&mut host, r, &["", "d"], "answers again");
    }

    /// Requests do not wait for the first look after a walk, which has just looked at the targets.
    #[cfg(unix)]
    #[test]
    fn first_request_after_a_walk_does_not_wait_for_links() {
        let mut waited = Duration::ZERO;
        for _ in 0..5 {
            let t = tree(&["keep"]);
            let outside = tree(&["a"]);
            let a = t.path().join("a");
            let mut host = started_with_links(t.path(), outside.path(), &[("a", "a")]);
            rest_links(&mut host, t.path());
            // The rescan and the query that follow are too early for a look of their own.
            view_paths(&mut host);
            watch_hook::hang(&a, Point::LinkLook);
            assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 2);
            watch_hook::wait_hung(&a, Point::LinkLook);
            let begin = Instant::now();
            assert_eq!(view_paths(&mut host), set(&["a", "keep"]));
            waited += begin.elapsed();
            watch_hook::answer(&a, Point::LinkLook);
        }
        // Each would wait 200 ms.
        assert!(waited < Duration::from_millis(1000), "{waited:?}");
    }

    /// A link to a watched target, alone or behind another one, is replaced by a link to a disk that hangs. The watcher
    /// thread may look at the links when the event of that has not come yet, and must not follow them there.
    #[cfg(unix)]
    #[test]
    fn hang_of_a_link_replaced_while_the_project_is_watched() {
        use std::os::unix::fs::symlink;
        for i in 0..5 {
            let t = tree(&["keep", "target"]);
            let r = t.path();
            let outside = tree(&["a"]);
            symlink("target", r.join("link")).unwrap();
            symlink("link", r.join("chain")).unwrap();
            let mut host = started(r);
            // Longer than it takes to find out where the links lead.
            std::thread::sleep(Duration::from_millis(500));
            for link in ["link", "chain"] {
                watch_hook::hang(&r.join(link), Point::LinkLook);
            }
            symlink(outside.path().join("a"), r.join("link.tmp")).unwrap();
            rename(r, "link.tmp", "link");
            // Later than the look that follows.
            std::thread::sleep(Duration::from_millis(400));
            write(r, "new");
            eventually(&format!("round {i}: the new file"), || view_paths(&mut host).contains("new"));
            for link in ["link", "chain"] {
                watch_hook::answer(&r.join(link), Point::LinkLook);
            }
            wait_paths(&mut host, &["chain", "keep", "link", "new", "target"]);
        }
    }

    /// The directory of a target is not watched any more after a walk with a new ignore rule. The links were looked at
    /// while that walk ran, when it still was.
    #[cfg(unix)]
    #[test]
    fn watch_link_to_a_target_ignored_since() {
        let t = tree(&["keep", "gen/out"]);
        let r = t.path();
        std::os::unix::fs::symlink("gen/out", r.join("link")).unwrap();
        let probe = hook::install(r);
        let mut host = started(r);
        probe.hold();
        std::fs::write(r.join(".gitignore"), "gen/\n").unwrap();
        assert!(probe.wait_reached(2));
        std::thread::sleep(Duration::from_millis(1000));
        probe.release();
        wait_paths(&mut host, &[".gitignore", "keep", "link"]);
        eventually("the directory is not watched", || !watched(r).contains("gen"));
        std::thread::sleep(Duration::from_millis(500));
        rest_links(&mut host, r);
        std::fs::remove_file(r.join("gen/out")).unwrap();
        wait_paths(&mut host, &[".gitignore", "keep"]);
        write(r, "gen/out");
        wait_paths(&mut host, &[".gitignore", "keep", "link"]);
    }

    /// A walk that has met a link again, and still runs, does not keep requests from looking at its target.
    #[cfg(unix)]
    #[test]
    fn watch_link_target_outside_changed_during_a_rescan() {
        let t = tree(&["keep"]);
        let outside = tree(&["there"]);
        let probe = hook::install(t.path());
        let mut host = started_with_links(t.path(), outside.path(), &[("link", "there")]);
        rest_links(&mut host, t.path());
        probe.hold();
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        assert!(probe.wait_reached(2));
        rest_links(&mut host, t.path());
        std::fs::remove_file(outside.path().join("there")).unwrap();
        wait_paths(&mut host, &["keep"]);
        probe.release();
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![1]);
    }

    /// A new link, such as the lock files of Emacs, has requests look at no link while all of them stay inside.
    #[cfg(unix)]
    #[test]
    fn requests_leave_links_inside_alone_after_a_new_one() {
        use std::os::unix::fs::symlink;
        let t = tree(&["keep"]);
        let r = t.path();
        symlink("keep", r.join("link")).unwrap();
        let mut host = started(r);
        std::thread::sleep(Duration::from_millis(1000));
        for i in 0..5 {
            symlink("user@host.1:1", r.join(format!(".#new{i}"))).unwrap();
            symlink("keep", r.join(format!("new{i}"))).unwrap();
            std::fs::create_dir(r.join(format!("dir{i}"))).unwrap();
            let begin = Instant::now();
            while begin.elapsed() < Duration::from_millis(300) {
                view_paths(&mut host);
                std::thread::sleep(Duration::from_millis(5));
            }
            std::fs::remove_dir(r.join(format!("dir{i}"))).unwrap();
        }
        assert_eq!(watch_hook::link_looks(r), 0);
        wait_paths(&mut host, &["keep", "link", "new0", "new1", "new2", "new3", "new4"]);
    }

    /// Each late request waits for the changes before its own message, not only for those before an earlier one's; one
    /// that is cancelled takes no other one's place.
    #[cfg(unix)]
    #[test]
    fn late_requests_are_answered_one_by_one() {
        let t = tree(&["keep"]);
        let outside = tree(&["there"]);
        let probe = hook::install(t.path());
        let mut host = started_with_links(t.path(), outside.path(), &[("link", "there")]);
        rest_links(&mut host, t.path());
        // Late because of the look after the walk.
        status(&mut host);
        rest_links(&mut host, t.path());
        let late = probe.late();
        probe.hold_queries();
        let ask = |host: &mut Host<IndexService>| host.begin_stream(query("", 10, false)).unwrap();
        let first = ask(&mut host);
        probe.wait_queries(1);
        rest_links(&mut host, t.path());
        std::fs::remove_file(outside.path().join("there")).unwrap();
        let (cancelled, second, third) = (ask(&mut host), ask(&mut host), ask(&mut host));
        host.cancel(cancelled);
        probe.hold_late_from(Some(late + 3));
        probe.release_queries();
        // The messages for the others are sent; this change comes after them.
        assert!(probe.wait_late(late + 3));
        host.send(Request::FsChanges { backend: 0, changes: vec![Change::Add("x".to_string())] });
        probe.hold_late_from(None);
        let mut total = |query| host.finish_stream::<QueryReply>(query).items[0].total;
        assert_eq!((total(first), total(second), total(third)), (2, 1, 2));
    }

    /// Late requests end when the watcher fails or the instance stops before their message comes.
    #[cfg(unix)]
    #[test]
    fn late_requests_end_when_watching_does() {
        for stop in [false, true] {
            let t = tree(&["keep"]);
            let outside = tree(&["there"]);
            let probe = hook::install(t.path());
            let mut host = started_with_links(t.path(), outside.path(), &[("link", "there")]);
            rest_links(&mut host, t.path());
            std::fs::remove_file(outside.path().join("there")).unwrap();
            probe.hold_late_from(Some(1));
            let queries: Vec<_> = (0..3).map(|_| host.begin_stream(query("", 10, false)).unwrap()).collect();
            assert!(probe.wait_late(1));
            if !stop {
                watch_hook::fail_now(t.path(), "simulated");
            }
            probe.hold_late_from(None);
            if stop {
                assert_eq!(host.stop(), InstanceState::Stopped);
            }
            for query in queries {
                let result = host.finish_stream::<QueryReply>(query);
                assert!(stop || result.items[0].total == 1, "{:?}", result.status);
            }
        }
    }

    /// However much changes in the project while a target hangs, the thread that hangs has one message about it.
    #[cfg(unix)]
    #[test]
    fn hang_of_a_link_target_with_many_changes() {
        let t = tree(&["keep"]);
        let r = t.path();
        let outside = tree(&["a"]);
        let mut host = started_with_links(r, outside.path(), &[("a", "a")]);
        rest_links(&mut host, r);
        let a = r.join("a");
        watch_hook::hang(&a, Point::LinkLook);
        view_paths(&mut host);
        watch_hook::wait_hung(&a, Point::LinkLook);
        let changes = watch_hook::link_changes(r);
        for i in 0..6 {
            write(r, &format!("new{i}"));
            std::thread::sleep(Duration::from_millis(400));
        }
        watch_hook::answer(&a, Point::LinkLook);
        std::thread::sleep(Duration::from_millis(500));
        let changes = watch_hook::link_changes(r) - changes;
        assert!((1..=2).contains(&changes), "{changes}");
    }

    /// A link that hung is looked at after the others, so that these are up to date when it hangs again.
    #[cfg(unix)]
    #[test]
    fn hang_of_a_link_target_again() {
        let t = tree(&["keep"]);
        let r = t.path();
        let outside = tree(&["a", "z"]);
        let mut host = started_with_links(r, outside.path(), &[("a", "a"), ("z", "z")]);
        rest_links(&mut host, r);
        let a = r.join("a");
        watch_hook::hang(&a, Point::LinkLook);
        view_paths(&mut host);
        watch_hook::wait_hung(&a, Point::LinkLook);
        // Long enough to count as slow.
        std::thread::sleep(Duration::from_millis(300));
        watch_hook::answer(&a, Point::LinkLook);
        eventually("the look has ended", || watch_hook::links_ready(r));
        watch_hook::hang(&a, Point::LinkLook);
        std::fs::remove_file(outside.path().join("z")).unwrap();
        wait_paths(&mut host, &["a", "keep"]);
        watch_hook::wait_hung(&a, Point::LinkLook);
        watch_hook::answer(&a, Point::LinkLook);
    }

    /// An instance stops while a target hangs, and its watcher goes when the disk answers.
    #[cfg(unix)]
    #[test]
    fn stop_during_a_hang_of_a_link_target() {
        let t = tree(&["keep"]);
        let r = t.path();
        let outside = tree(&["a"]);
        let mut host = started_with_links(r, outside.path(), &[("a", "a")]);
        rest_links(&mut host, r);
        let a = r.join("a");
        watch_hook::hang(&a, Point::LinkLook);
        view_paths(&mut host);
        watch_hook::wait_hung(&a, Point::LinkLook);
        assert_eq!(host.stop(), InstanceState::Stopped);
        watch_hook::answer(&a, Point::LinkLook);
        eventually("the watcher is gone", || watch_hook::watched(r).is_none());
    }

    /// Nobody looks at the links of an old root while the new one is not watched yet, though a look is due, and one that
    /// ends then changes nothing.
    #[cfg(unix)]
    #[test]
    fn hang_of_a_new_root_with_links_outside() {
        for hanging in [false, true] {
            let (t, r) = project(&["keep"]);
            let outside = tree(&["a"]);
            let (a, next) = (r.join("a"), t.path().join("next"));
            write(&next, "keep");
            std::os::unix::fs::symlink(outside.path().join("a"), next.join("a")).unwrap();
            let mut host = started_with_links(&r, outside.path(), &[("a", "a")]);
            rest_links(&mut host, &r);
            if hanging {
                watch_hook::hang(&a, Point::LinkLook);
                std::fs::remove_file(outside.path().join("a")).unwrap();
                view_paths(&mut host);
                watch_hook::wait_hung(&a, Point::LinkLook);
            } else {
                // The second request is too early for another look.
                view_paths(&mut host);
                view_paths(&mut host);
            }
            watch_hook::hang(&r, Point::IgnoreFiles);
            std::fs::rename(&r, t.path().join("old")).unwrap();
            std::fs::rename(&next, &r).unwrap();
            eventually("the old files are gone", || view_paths(&mut host).is_empty());
            watch_hook::wait_hung(&r, Point::IgnoreFiles);
            watch_hook::answer(&a, Point::LinkLook);
            let looks = watch_hook::link_looks(&r);
            for _ in 0..10 {
                assert_eq!(view_paths(&mut host), set(&[]));
                std::thread::sleep(Duration::from_millis(80));
            }
            assert_eq!(watch_hook::link_looks(&r), looks, "hanging: {hanging}");
            write(outside.path(), "a");
            watch_hook::answer(&r, Point::IgnoreFiles);
            // Not at once: when the root was seen missing between the two renames, the walk is followed by another one.
            wait_paths(&mut host, &["a", "keep"]);
            eventually("the links are looked at", || watch_hook::link_looks(&r) > looks);
            std::thread::sleep(Duration::from_millis(500));
            rest_links(&mut host, &r);
            std::fs::remove_file(outside.path().join("a")).unwrap();
            assert_eq!(view_paths(&mut host), set(&["keep"]));
        }
    }

    /// A target outside appears while a walk runs that applies a new rule against its link.
    #[cfg(unix)]
    #[test]
    fn watch_link_to_a_target_outside_hidden_during_walk() {
        let t = tree(&["keep"]);
        let r = t.path();
        let outside = tree(&[]);
        let probe = hook::install(r);
        let mut host = started_with_links(r, outside.path(), &[("hidden", "a"), ("shown", "a")]);
        probe.hold();
        std::fs::write(r.join(".gitignore"), "hidden\n").unwrap();
        assert!(probe.wait_reached(2));
        rest_links(&mut host, r);
        write(outside.path(), "a");
        // Not at once: on a busy machine the look can take longer than a request waits.
        wait_paths(&mut host, &["keep", "shown"]);
        probe.release();
        eventually("the walk is done", || status(&mut host).walks == 2);
        assert_eq!(view_paths(&mut host), set(&[".gitignore", "keep", "shown"]));
    }

    /// A file replaced by a directory of the same name is no entry any more, also when the directory is there
    /// before the removal is handled.
    #[test]
    fn watch_file_replaced_by_directory() {
        let t = tree(&["keep"]);
        let r = t.path();
        let mut host = started(r);
        for i in 0..10 {
            let name = format!("thing{i}");
            write(r, &name);
            wait_fresh(&mut host, r, "the file");
            std::fs::remove_file(r.join(&name)).unwrap();
            write(r, &format!("{name}/inside"));
            assert_follows(&mut host, r, &[&name], &format!("round {i}"));
        }
    }

    /// Directories renamed while a walk runs: the walk may watch the new path before the old one is forgotten.
    #[test]
    fn watch_directory_renamed_during_walk() {
        let t = tree(&["a0/f", "a0/x/f", "a0/x/y/f", "keep"]);
        let r = t.path();
        let mut host = started(r);
        for i in 0..10u64 {
            // The walk starts when the debounced event of this change arrives, about 100 ms later.
            std::fs::write(r.join(".gitignore"), format!("*.o{i}\n")).unwrap();
            std::thread::sleep(Duration::from_millis(96 + 4 * i));
            let (old, new) = (format!("a{i}"), format!("a{}", i + 1));
            rename(r, &old, &new);
            let dirs = [new.clone(), format!("{new}/x"), format!("{new}/x/y")];
            assert_follows(&mut host, r, &dirs.each_ref().map(String::as_str), &format!("round {i}"));
        }
    }

    /// `(:rescan)` watches every directory again. Linux, where each has a watch of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn watch_rescan_request_repairs_watches() {
        let t = tree(&["a", "d/x"]);
        let r = t.path();
        let mut host = started(r);
        watch_hook::drop_watch(r, "d");
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 2);
        assert_follows(&mut host, r, &["d"], "after the rescan");
    }

    /// A project root in a directory of its own, so that it can be renamed and recreated.
    fn project(files: &[&str]) -> (TempDir, PathBuf) {
        let t = TempDir::new().unwrap();
        let root = t.path().join("up/p");
        for file in files {
            write(&root, file);
        }
        (t, root)
    }

    /// After the root was replaced: the index is that of the new tree, and `:watching` is true and tells the truth.
    fn assert_new_root(host: &mut Host<IndexService>, root: &Path, dirs: &[&str], what: &str) {
        assert_follows(host, root, dirs, what);
        assert!(status(host).watching, "{what}: not watching");
    }

    fn root_deleted_and_recreated(recursive: bool) {
        let (_t, r) = project(&["a", "d/b"]);
        if recursive {
            watch_hook::recursive(&r);
        }
        let mut host = started(&r);
        for i in 0..10 {
            std::fs::remove_dir_all(&r).unwrap();
            if i % 2 == 0 {
                // Without a directory there is nothing to watch and nothing to offer.
                eventually("the files are gone", || view_paths(&mut host).is_empty());
                assert!(!status(&mut host).watching);
                assert_eq!(all_paths(&mut host), set(&[]));
                assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 0);
            }
            write(&r, &format!("new{i}"));
            write(&r, &format!("d/new{i}"));
            assert_new_root(&mut host, &r, &["", "d"], &format!("round {i}"));
        }
    }

    #[test]
    fn watch_root_deleted_and_recreated() {
        root_deleted_and_recreated(false);
    }

    #[test]
    fn watch_root_deleted_and_recreated_recursive_mode() {
        root_deleted_and_recreated(true);
    }

    fn root_renamed_and_recreated(recursive: bool) {
        let (t, r) = project(&["a", "d/b", "d/e/c"]);
        if recursive {
            watch_hook::recursive(&r);
        }
        let mut host = started(&r);
        for i in 0..10 {
            let old = t.path().join(format!("old{i}"));
            std::fs::rename(&r, &old).unwrap();
            write(&r, &format!("new{i}"));
            write(&r, &format!("d/new{i}"));
            assert_new_root(&mut host, &r, &["", "d"], &format!("round {i}"));
            // Changes in the renamed tree do not reach the index.
            write(&old, "d/late");
            std::fs::remove_dir_all(&old).unwrap();
            assert_new_root(&mut host, &r, &["d"], &format!("round {i}, old tree changed"));
        }
    }

    #[test]
    fn watch_root_renamed_and_recreated() {
        root_renamed_and_recreated(false);
    }

    #[test]
    fn watch_root_renamed_and_recreated_recursive_mode() {
        root_renamed_and_recreated(true);
    }

    /// The watcher reports a renamed root by itself: the index is emptied although nobody asks for anything, and a
    /// new root is noticed although it has the identity of the old one.
    #[test]
    fn watch_root_renamed_while_nobody_asks() {
        for (recursive, at_once) in [(false, false), (false, true), (true, false), (true, true)] {
            let (t, r) = project(&["a", "d/b"]);
            watch_hook::same_identity(&r);
            if recursive {
                watch_hook::recursive(&r);
            }
            write(t.path(), "next/x");
            let mut host = started(&r);
            std::fs::rename(&r, t.path().join("old")).unwrap();
            if !at_once {
                wait_changed(&mut host, 0, 2);
            }
            std::fs::rename(t.path().join("next"), &r).unwrap();
            if at_once {
                wait_changed(&mut host, 0, 2);
            }
            assert_new_root(&mut host, &r, &[""], &format!("recursive {recursive}, at once {at_once}"));
        }
    }

    /// Renaming a directory above the root produces no event; the next request notices it.
    #[test]
    fn watch_directory_above_root_renamed() {
        let (t, r) = project(&["a", "d/b"]);
        let mut host = started(&r);
        std::fs::rename(t.path().join("up"), t.path().join("away")).unwrap();
        assert!(!status(&mut host).watching);
        assert_eq!(all_paths(&mut host), set(&[]));
        write(&r, "x");
        // The very next request waits for the new walk.
        assert_eq!(all_paths(&mut host), set(&["x"]));
        assert_new_root(&mut host, &r, &[""], "recreated");
        // Back to the first tree.
        std::fs::rename(t.path().join("up"), t.path().join("second")).unwrap();
        std::fs::rename(t.path().join("away"), t.path().join("up")).unwrap();
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 2);
        assert_new_root(&mut host, &r, &["", "d"], "renamed back");
    }

    /// A symbolic link as the root that leads to another directory now.
    #[cfg(unix)]
    #[test]
    fn watch_root_link_retargeted() {
        let t = tree(&["one/a", "two/b"]);
        let link = t.path().join("current");
        std::os::unix::fs::symlink("one", &link).unwrap();
        let mut host = started(&link);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("two", &link).unwrap();
        assert_eq!(all_paths(&mut host), set(&["b"]));
        assert_new_root(&mut host, &link, &[""], "retargeted");
    }

    /// The root is replaced while a walk of the old one runs: that walk's result is dropped, and the replies that
    /// wait for it get the new files.
    #[test]
    fn watch_root_replaced_during_walk() {
        let (t, r) = project(&["a", "b"]);
        let probe = hook::install(&r);
        let mut host = started(&r);
        probe.hold();
        let first = host.begin_stream(Request::Rescan).unwrap();
        assert!(probe.wait_reached(2));
        let second = host.begin_stream(Request::Rescan).unwrap();
        let files = host.begin_stream(Request::Files).unwrap();
        assert!(probe.wait_walks_again(1));
        assert!(status(&mut host).indexing);
        std::fs::rename(&r, t.path().join("old")).unwrap();
        write(&r, "x");
        assert!(status(&mut host).indexing);
        probe.release();
        assert_eq!(host.finish_stream::<usize>(first).items, vec![1]);
        assert_eq!(host.finish_stream::<usize>(second).items, vec![1]);
        assert_eq!(host.finish_stream::<String>(files).items, vec!["x".to_string()]);
        assert_new_root(&mut host, &r, &[""], "after the walks");
    }

    /// The root is replaced a second time while the first new one is being watched, by a directory with the same
    /// identity: the removal is all that tells.
    #[test]
    fn watch_root_replaced_again_after_its_watch_was_added() {
        let (t, r) = project(&["a"]);
        watch_hook::same_identity(&r);
        let mut host = started(&r);
        let root = r.clone();
        watch_hook::around_root_watch(
            &r,
            || {},
            move || {
                std::fs::remove_dir(&root).unwrap();
                std::fs::create_dir(&root).unwrap();
                // Time for the watcher thread to handle the removal.
                std::thread::sleep(Duration::from_millis(100));
            },
        );
        std::fs::rename(&r, t.path().join("old")).unwrap();
        std::fs::create_dir(&r).unwrap();
        eventually("the old files are gone", || view_paths(&mut host).is_empty());
        eventually("the root is watched", || status(&mut host).watching);
        write(&r, "x");
        assert_new_root(&mut host, &r, &[""], "replaced twice");
    }

    /// What a backend can report when the root was removed or renamed.
    fn root_gone_events() -> [notify::EventKind; 2] {
        use notify::event::{EventKind, ModifyKind, RemoveKind, RenameMode};
        [EventKind::Remove(RemoveKind::Folder), EventKind::Modify(ModifyKind::Name(RenameMode::Any))]
    }

    /// FSEvents tells of what happened at the root's path shortly before the watch too, such as the removal of the root
    /// before. The root is still there then, so the index stays, and a walk finds what events may not tell.
    #[test]
    fn watch_root_reported_gone_but_still_there() {
        for kind in root_gone_events() {
            let (_t, r) = project(&["a", "d/b"]);
            watch_hook::recursive(&r);
            let probe = hook::install(&r);
            let mut host = started(&r);
            let (walks, reached) = (walks_at_start(&mut host), probe.reached());
            probe.hold();
            watch_hook::report_root(&r, kind);
            eventually(&format!("{kind:?}: a walk"), || {
                assert!(view_paths(&mut host).is_superset(&set(&["a", "d/b"])), "{kind:?}: {}", facts(&mut host));
                probe.reached() > reached
            });
            write(&r, "d/new");
            probe.release();
            eventually(&format!("{kind:?}: the new file and the end of the walk"), || {
                let paths = view_paths(&mut host);
                assert!(paths.is_superset(&set(&["a", "d/b"])), "{kind:?}: {}", facts(&mut host));
                paths.contains("d/new") && status(&mut host).walks == walks + 1
            });
            assert!(!host.logs().iter().any(|l| l.contains("starting over")), "{kind:?}: {:?}", host.logs());
            assert_new_root(&mut host, &r, &["", "d"], &format!("{kind:?}"));
        }
    }

    /// The same on a file system that tells no creation time: whether it is the same directory is not certain, so the
    /// service starts over.
    #[test]
    fn watch_root_reported_gone_without_creation_time() {
        for kind in root_gone_events() {
            let (_t, r) = project(&["a", "d/b"]);
            watch_hook::recursive(&r);
            watch_hook::creation_time(&r, None);
            let mut host = started(&r);
            walks_at_start(&mut host);
            watch_hook::report_root(&r, kind);
            wait_changed(&mut host, 0, 2);
            assert_new_root(&mut host, &r, &["", "d"], &format!("{kind:?}"));
        }
    }

    /// The same when another directory has the inode number of the watched one: its creation time tells.
    #[test]
    fn watch_root_reported_gone_with_another_creation_time() {
        for kind in root_gone_events() {
            let (_t, r) = project(&["a", "d/b"]);
            watch_hook::recursive(&r);
            let mut host = started(&r);
            walks_at_start(&mut host);
            watch_hook::creation_time(&r, Some(std::time::UNIX_EPOCH + Duration::from_secs(1)));
            watch_hook::report_root(&r, kind);
            wait_changed(&mut host, 0, 2);
            assert_new_root(&mut host, &r, &["", "d"], &format!("{kind:?}"));
        }
    }

    /// An event tells that the root is gone after the first walk has chosen its ignore files, and before it begins: the
    /// root may have been away then, so another walk follows.
    #[test]
    fn hang_with_a_root_reported_gone_before_the_first_walk() {
        for kind in root_gone_events() {
            let (_t, r) = project(&["a", "d/b"]);
            watch_hook::recursive(&r);
            let probe = hook::install(&r);
            watch_hook::hang(&r, Point::Begin);
            let mut host = Host::<IndexService>::start(args(&r));
            watch_hook::wait_hung(&r, Point::Begin);
            watch_hook::report_root(&r, kind);
            assert!(probe.wait_walks_again(1), "{kind:?}: no other walk is asked for");
            watch_hook::answer(&r, Point::Begin);
            eventually(&format!("{kind:?}: two walks"), || status(&mut host).walks == 2);
            assert_new_root(&mut host, &r, &["", "d"], &format!("{kind:?}"));
        }
    }

    /// Runs `change`, after which the watched directory is at the path `root` by another real path, and checks that a file
    /// created after the walk that follows is found by its event.
    fn assert_root_followed(host: &mut Host<IndexService>, root: &Path, what: &str, change: impl FnOnce()) {
        let walks = walks_at_start(host);
        change();
        eventually(&format!("{what}: a walk"), || {
            let st = status(host);
            st.walks > walks && !st.indexing && st.watching
        });
        wait_paths(host, &["a", "d/b"]);
        // What the walk itself could still see is over.
        settle(host);
        write(root, "d/new");
        wait_paths(host, &["a", "d/b", "d/new"]);
        assert_new_root(host, root, &["", "d"], what);
    }

    /// The root is a link, and the directory that it leads to gets another name. The link is made to lead there before the
    /// watcher looks at the root, either before or after the renaming.
    #[cfg(unix)]
    #[test]
    fn watch_root_link_to_a_renamed_directory() {
        use std::os::unix::fs::symlink;
        for (recursive, link_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let t = tree(&["one/a", "one/d/b"]);
            let link = t.path().join("current");
            symlink("one", &link).unwrap();
            let mut host = started_in_mode(&link, recursive);
            assert_root_followed(&mut host, &link, &format!("recursive {recursive}, link first {link_first}"), || {
                let point_link = || {
                    std::fs::remove_file(&link).unwrap();
                    symlink("two", &link).unwrap();
                };
                if link_first {
                    point_link();
                }
                watch_hook::hang(&link, Point::RootEvent);
                rename(t.path(), "one", "two");
                if recursive || cfg!(not(target_os = "linux")) {
                    watch_hook::wait_hung(&link, Point::RootEvent);
                }
                if !link_first {
                    point_link();
                }
                watch_hook::answer(&link, Point::RootEvent);
            });
        }
    }

    /// Only the case of the root's name changes, where the file system ignores that: the path leads to the same directory,
    /// but events have the new name.
    #[test]
    fn watch_root_renamed_to_another_case() {
        let (t, r) = project(&["a", "d/b"]);
        if !t.path().join("up/P").exists() {
            return;
        }
        let mut host = started(&r);
        assert_root_followed(&mut host, &r, "another case", || rename(t.path(), "up/p", "up/P"));
    }

    /// The root is renamed, changed under its other name, of which there is no event, and renamed back.
    #[test]
    fn watch_root_renamed_and_back() {
        let (t, r) = project(&["a", "d/b"]);
        let mut host = started(&r);
        for i in 0..5 {
            let away = t.path().join("up/away");
            std::fs::rename(&r, &away).unwrap();
            write(&away, &format!("d/new{i}"));
            std::fs::rename(&away, &r).unwrap();
            assert_new_root(&mut host, &r, &["", "d"], &format!("round {i}"));
        }
    }

    /// The new root is gone when it is to be watched, and there again right after: watching does not end.
    #[test]
    fn watch_root_gone_for_a_moment_when_it_is_watched() {
        let (t, r) = project(&["a"]);
        let mut host = started(&r);
        let (gone, back) = (r.clone(), r.clone());
        watch_hook::around_root_watch(
            &r,
            move || std::fs::remove_dir(&gone).unwrap(),
            move || std::fs::create_dir(&back).unwrap(),
        );
        std::fs::rename(&r, t.path().join("old")).unwrap();
        std::fs::create_dir(&r).unwrap();
        eventually("the old files are gone", || view_paths(&mut host).is_empty());
        eventually("the root is watched", || status(&mut host).watching);
        write(&r, "x");
        assert_new_root(&mut host, &r, &[""], "replaced twice");
    }

    /// A project whose path leads over a symbolic link, watched as on macOS, where the events have the canonical path. Its
    /// root was renamed, and the watching of the next one hangs at its beginning.
    #[cfg(unix)]
    fn next_root_awaited() -> (TempDir, PathBuf, Host<IndexService>) {
        let (t, _) = project(&["a"]);
        std::os::unix::fs::symlink("up", t.path().join("link")).unwrap();
        let r = t.path().join("link/p");
        watch_hook::recursive(&r);
        let host = started(&r);
        watch_hook::hang(&r, Point::NewRoot);
        std::fs::rename(&r, t.path().join("old")).unwrap();
        watch_hook::wait_hung(&r, Point::NewRoot);
        (t, r, host)
    }

    /// The new root appears just before the watcher looks for it: it is watched, and its events are recognized.
    #[cfg(unix)]
    #[test]
    fn watch_root_that_appears_when_it_is_looked_for() {
        let (_t, r, mut host) = next_root_awaited();
        write(&r, "x");
        watch_hook::answer(&r, Point::NewRoot);
        assert_new_root(&mut host, &r, &[""], "appeared");
    }

    /// The new root is gone when its canonical path is looked for, and there again when the watch is added, with the
    /// same identity.
    #[cfg(unix)]
    #[test]
    fn watch_root_gone_for_a_moment_when_it_is_looked_at() {
        let (_t, r, mut host) = next_root_awaited();
        watch_hook::same_identity(&r);
        std::fs::create_dir(&r).unwrap();
        watch_hook::hang(&r, Point::RootForms);
        watch_hook::answer(&r, Point::NewRoot);
        watch_hook::wait_hung(&r, Point::RootForms);
        std::fs::remove_dir(&r).unwrap();
        let back = r.clone();
        watch_hook::around_root_watch(&r, move || drop(std::fs::create_dir(&back)), || {});
        watch_hook::answer(&r, Point::RootForms);
        wait_idle(&mut host);
        write(&r, "x");
        assert_new_root(&mut host, &r, &[""], "gone for a moment");
    }

    /// The file system of the root does not answer: requests are answered from the index, and what happened to the
    /// root is noticed when it answers again.
    #[test]
    fn watch_root_look_hangs() {
        let (t, r) = project(&["a", "d/b"]);
        let mut host = started(&r);
        watch_hook::hold_looks(&r, true);
        let begin = Instant::now();
        for _ in 0..20 {
            assert_eq!(view_paths(&mut host), set(&["a", "d/b"]));
        }
        assert!(status(&mut host).watching);
        assert!(begin.elapsed() < Duration::from_secs(4), "{:?}", begin.elapsed());
        std::fs::rename(t.path().join("up"), t.path().join("away")).unwrap();
        write(&r, "x");
        assert_eq!(view_paths(&mut host), set(&["a", "d/b"]));
        watch_hook::hold_looks(&r, false);
        wait_paths(&mut host, &["x"]);
        assert_new_root(&mut host, &r, &[""], "answers again");
    }

    /// An error that does not say that the root is gone changes nothing.
    #[cfg(unix)]
    #[test]
    fn watch_root_look_fails() {
        use std::os::unix::fs::PermissionsExt;
        let (t, r) = project(&["a", "d/b"]);
        let up = t.path().join("up");
        let mode = |mode| std::fs::set_permissions(&up, std::fs::Permissions::from_mode(mode)).unwrap();
        let mut host = started(&r);
        mode(0o000);
        let (paths, watching) = (view_paths(&mut host), status(&mut host).watching);
        mode(0o755);
        assert_eq!(paths, set(&["a", "d/b"]));
        assert!(watching);
        assert_follows(&mut host, &r, &["", "d"], "readable again");
        assert_eq!(status(&mut host).walks, 1);
    }

    /// Changes the watcher found in the old tree arrive after the new root's walk has started.
    #[test]
    fn watch_late_changes_of_replaced_root_are_dropped() {
        let (t, r) = project(&["d/a"]);
        let mut host = started(&r);
        std::fs::rename(&r, t.path().join("old")).unwrap();
        write(&r, "d/x");
        assert_eq!(all_paths(&mut host), set(&["d/x"]));
        host.send(Request::FsChanges { backend: 0, changes: vec![Change::RemoveDir("d".into())] });
        assert_new_root(&mut host, &r, &["", "d"], "after the late change");
    }

    /// The new root cannot be watched: reported once, and the index is that of the new tree.
    #[test]
    fn watch_new_root_failure() {
        let (t, r) = project(&["a"]);
        let mut host = started(&r);
        watch_hook::fail_backend(&r);
        std::fs::rename(&r, t.path().join("old")).unwrap();
        write(&r, "x");
        eventually("the failure is noticed", || !status(&mut host).watching);
        assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), 1);
        assert_eq!(view_paths(&mut host), set(&["x"]));
        loop {
            match host.next_event() {
                Some(Event::WatchFailed { message }) => break assert!(message.contains("simulated"), "{message}"),
                Some(_) => {}
                None => panic!("no :watch-failed event"),
            }
        }
        assert!(!status(&mut host).watching);
    }

    // ---- A disk that does not answer ----

    use crate::watch::hook::Point;

    /// Requests are answered, 20 of each kind, from an index with `files`.
    fn assert_answers(host: &mut Host<IndexService>, files: &[&str]) {
        for _ in 0..20 {
            assert_eq!(view_paths(host), set(files));
            assert_eq!(status(host).files, files.len());
        }
    }

    /// The disk hangs when a walk is prepared: the index answers and follows changes, and however many rescans are
    /// asked for, one thread hangs and one more walk follows.
    #[test]
    fn hang_of_a_walk_preparation() {
        let t = tree(&["a", "d/b"]);
        let r = t.path();
        let mut host = started(r);
        watch_hook::hang(r, Point::IgnoreFiles);
        let mut rescans = vec![host.begin_stream(Request::Rescan).unwrap()];
        watch_hook::wait_hung(r, Point::IgnoreFiles);
        write(r, "d/new");
        wait_paths(&mut host, &["a", "d/b", "d/new"]);
        for _ in 0..20 {
            rescans.push(host.begin_stream(Request::Rescan).unwrap());
            let files = host.begin_stream(Request::Files).unwrap();
            host.cancel(files);
        }
        assert_answers(&mut host, &["a", "d/b", "d/new"]);
        let st = status(&mut host);
        assert_eq!((st.walks, st.indexing, st.watching), (1, true, true));
        assert_eq!(watch_hook::hung(r, Point::IgnoreFiles), (1, 1));
        watch_hook::answer(r, Point::IgnoreFiles);
        for rescan in rescans {
            assert_eq!(host.finish_stream::<usize>(rescan).items, vec![3]);
        }
        assert_follows(&mut host, r, &["", "d"], "answers again");
        assert_eq!(status(&mut host).walks, 3);
    }

    /// The disk hangs when the watcher adds the watch of a new directory, and a walk has to wait for that. Linux, where a
    /// new directory needs one.
    #[cfg(target_os = "linux")]
    #[test]
    fn hang_of_adding_a_watch() {
        let t = tree(&["a", "d/b"]);
        let r = t.path();
        let mut host = started(r);
        watch_hook::hang(r, Point::AddWatch);
        write(r, "new/x");
        watch_hook::wait_hung(r, Point::AddWatch);
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        assert_answers(&mut host, &["a", "d/b"]);
        let st = status(&mut host);
        assert_eq!((st.walks, st.indexing, st.watching), (1, true, true));
        assert_eq!(watch_hook::hung(r, Point::AddWatch), (1, 1));
        watch_hook::answer(r, Point::AddWatch);
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![3]);
        assert_follows(&mut host, r, &["", "d", "new"], "answers again");
    }

    /// The disk hangs while the first walk is prepared: as during a slow walk, and nothing is claimed that has not
    /// happened. What is created meanwhile is found.
    #[test]
    fn hang_of_the_first_walk() {
        for point in [Point::SetUp, Point::AddWatch, Point::IgnoreFiles] {
            let t = tree(&["a"]);
            let r = t.path();
            watch_hook::hang(r, point);
            let mut host = Host::<IndexService>::start(args(r));
            watch_hook::wait_hung(r, point);
            assert_answers(&mut host, &[]);
            let st = status(&mut host);
            assert_eq!((st.walks, st.indexing, st.watching), (0, true, false), "{point:?}");
            let files = host.begin_stream(Request::Files).unwrap();
            write(r, "d/b");
            assert_answers(&mut host, &[]);
            assert_eq!(watch_hook::hung(r, point), (1, 1), "{point:?}");
            // The root that is not watched yet does not count as replaced.
            assert!(!host.logs().iter().any(|l| l.contains("starting over")), "{point:?}");
            watch_hook::answer(r, point);
            let files = host.finish_stream::<String>(files).items;
            assert_eq!(files.into_iter().collect::<BTreeSet<_>>(), set(&["a", "d/b"]), "{point:?}");
            assert_new_root(&mut host, r, &["", "d"], &format!("{point:?} answers"));
        }
    }

    /// The disk hangs when the root is checked at the start: the instance starts without the answer.
    #[test]
    fn hang_of_the_root_check() {
        for watch in [true, false] {
            let t = tree(&["a"]);
            watch_hook::hang(t.path(), Point::RootCheck);
            let mut a = args(t.path());
            a.watch = watch;
            let mut host = Host::<IndexService>::start(a);
            watch_hook::wait_hung(t.path(), Point::RootCheck);
            wait_paths(&mut host, &["a"]);
            assert_eq!(watch_hook::hung(t.path(), Point::RootCheck), (1, 1));
            watch_hook::answer(t.path(), Point::RootCheck);
        }
    }

    /// The root is replaced, and the disk hangs when the new one is to be watched or walked. The root is replaced again
    /// meanwhile; the last one counts.
    #[test]
    fn hang_of_a_new_root() {
        for point in [Point::SetUp, Point::AddWatch, Point::IgnoreFiles] {
            let (t, r) = project(&["a", "d/b"]);
            let mut host = started(&r);
            watch_hook::hang(&r, point);
            let mut rescans = Vec::new();
            for i in 0..3 {
                std::fs::rename(&r, t.path().join(format!("old{i}"))).unwrap();
                write(&r, &format!("d/new{i}"));
                eventually("the old files are gone", || view_paths(&mut host).is_empty());
                watch_hook::wait_hung(&r, point);
                assert_answers(&mut host, &[]);
                let st = status(&mut host);
                assert_eq!((st.indexing, st.watching), (true, false), "{point:?}");
                rescans.push(host.begin_stream(Request::Rescan).unwrap());
            }
            assert_eq!(watch_hook::hung(&r, point), (1, 1), "{point:?}");
            watch_hook::answer(&r, point);
            for rescan in rescans {
                assert_eq!(host.finish_stream::<usize>(rescan).items, vec![1], "{point:?}");
            }
            assert_new_root(&mut host, &r, &["", "d"], &format!("{point:?} answers"));
            assert_eq!(view_paths(&mut host), set(&["d/new2"]));
        }
    }

    /// The root is replaced while a walk of the old one hangs: that walk's result does not come through, and the walks
    /// of the new roots do not hang beside it.
    #[test]
    fn hang_of_an_abandoned_walk() {
        let (t, r) = project(&["a", "b"]);
        let mut host = started(&r);
        watch_hook::hang(&r, Point::IgnoreFiles);
        let rescan = host.begin_stream(Request::Rescan).unwrap();
        watch_hook::wait_hung(&r, Point::IgnoreFiles);
        for i in 0..5 {
            std::fs::rename(&r, t.path().join(format!("old{i}"))).unwrap();
            write(&r, &format!("x{i}"));
            eventually("the old files are gone", || view_paths(&mut host).is_empty());
            assert_answers(&mut host, &[]);
        }
        assert_eq!(watch_hook::hung(&r, Point::IgnoreFiles), (1, 1));
        watch_hook::answer(&r, Point::IgnoreFiles);
        assert_eq!(host.finish_stream::<usize>(rescan).items, vec![1]);
        assert_eq!(view_paths(&mut host), set(&["x4"]));
        assert_new_root(&mut host, &r, &[""], "answers again");
    }

    /// The disk hangs when the watcher looks whether the root is still there that an event told is gone: the index
    /// answers, and the instance can be stopped.
    #[test]
    fn hang_of_the_look_at_a_root_reported_gone() {
        for stop in [false, true] {
            let (_t, r) = project(&["a", "d/b"]);
            watch_hook::recursive(&r);
            let mut host = started(&r);
            let walks = walks_at_start(&mut host);
            watch_hook::hang(&r, Point::RootEvent);
            watch_hook::report_root(&r, root_gone_events()[0]);
            watch_hook::wait_hung(&r, Point::RootEvent);
            assert_answers(&mut host, &["a", "d/b"]);
            let st = status(&mut host);
            assert_eq!((st.walks, st.indexing, st.watching), (walks, false, true));
            write(&r, "d/new");
            if stop {
                assert_eq!(host.stop(), InstanceState::Stopped);
                watch_hook::answer(&r, Point::RootEvent);
                eventually("the watcher is gone", || watch_hook::watched(&r).is_none());
            } else {
                watch_hook::answer(&r, Point::RootEvent);
                wait_paths(&mut host, &["a", "d/b", "d/new"]);
                assert_new_root(&mut host, &r, &["", "d"], "answers again");
                assert!(!host.logs().iter().any(|l| l.contains("starting over")), "{:?}", host.logs());
            }
        }
    }

    /// Changes of the old tree that are handled while the watching of the new one is set up do not reach the new
    /// index: the path was missing then, but no event tells that it came before the new root was watched.
    #[test]
    fn hang_of_a_new_root_with_changes_of_the_old_one_under_way() {
        for point in [Point::SetUp, Point::AddWatch, Point::IgnoreFiles] {
            let (t, r) = project(&["d/a", "e/b", "c"]);
            let mut host = started(&r);
            watch_hook::hang(&r, point);
            for path in ["d", "e"] {
                std::fs::remove_dir_all(r.join(path)).unwrap();
            }
            std::fs::remove_file(r.join("c")).unwrap();
            std::fs::rename(&r, t.path().join("old")).unwrap();
            std::fs::create_dir(&r).unwrap();
            assert!(status(&mut host).indexing);
            watch_hook::wait_hung(&r, point);
            // Time for the watcher's thread to handle the removals.
            std::thread::sleep(Duration::from_millis(400));
            for path in ["d/a", "e/b", "c"] {
                write(&r, path);
            }
            watch_hook::answer(&r, point);
            wait_indexed(&mut host, 3);
            assert_eq!(view_paths(&mut host), set(&["c", "d/a", "e/b"]), "{point:?}");
            assert_new_root(&mut host, &r, &["", "d", "e"], &format!("{point:?} answers"));
        }
    }

    /// The ignore files change after the first walk has chosen those that apply, and before it begins, when events are
    /// not handled yet.
    #[test]
    fn hang_with_a_change_of_the_ignore_files() {
        let (t, r) = project(&["a", "b.yy"]);
        // It hides everything in an ignored project, so none applies.
        std::fs::write(t.path().join(".gitignore"), "up/\n").unwrap();
        std::fs::write(r.join(".gitignore"), "*\n").unwrap();
        let mut host = hung_before_the_first_walk(&r, || std::fs::write(r.join(".gitignore"), "*.yy\n").unwrap());
        wait_paths(&mut host, &[".gitignore", "a"]);
    }

    /// The same for a `.git` that is replaced when its `info` is watched already.
    #[test]
    fn hang_with_a_replaced_repository() {
        let (t, r) = project(&["a", "c.zz", ".git/HEAD", ".git/info/exclude"]);
        for file in ["HEAD", "info/exclude"] {
            write(&t.path().join("other"), file);
        }
        let mut host = hung_before_the_first_walk(&r, || {
            std::fs::rename(r.join(".git"), t.path().join("old")).unwrap();
            std::fs::rename(t.path().join("other"), r.join(".git")).unwrap();
        });
        wait_paths(&mut host, &["a", "c.zz"]);
        eventually("the walks are done", || !status(&mut host).indexing);
        std::fs::write(r.join(".git/info/exclude"), "*.zz\n").unwrap();
        wait_paths(&mut host, &["a"]);
    }

    /// Starts an instance and runs `change` while its first walk hangs before it begins.
    fn hung_before_the_first_walk(root: &Path, change: impl FnOnce()) -> Host<IndexService> {
        watch_hook::hang(root, Point::Begin);
        let host = Host::<IndexService>::start(args(root));
        watch_hook::wait_hung(root, Point::Begin);
        change();
        // Time for the watcher's thread to handle that.
        std::thread::sleep(Duration::from_millis(400));
        watch_hook::answer(root, Point::Begin);
        host
    }

    /// The next event that is not `:indexed` or `:changed`, which must be `:watch-failed`.
    fn watch_failure(host: &mut Host<IndexService>) -> String {
        loop {
            match host.next_event() {
                Some(Event::WatchFailed { message }) => return message,
                Some(_) => {}
                None => panic!("no :watch-failed event"),
            }
        }
    }

    /// The first walk panics before the root is watched. The walk has ended like one that fails, and Lisp is told that
    /// nothing is watched, so that it asks for rescans.
    #[test]
    fn walk_that_panics() {
        let t = tree(&["a"]);
        watch_hook::around_root_watch(t.path(), || panic!("simulated"), || {});
        let mut host = Host::<IndexService>::start(args(t.path()));
        assert_eq!(all_paths(&mut host), set(&[]));
        let st = status(&mut host);
        assert_eq!((st.walks, st.indexing, st.watching), (0, false, false));
        assert!(host.logs().iter().any(|l| l.starts_with("[error]") && l.contains("ended unexpectedly")));
        let message = watch_failure(&mut host);
        assert!(message.contains("ended unexpectedly"), "{message}");
        for (file, files) in [("b", 2), ("c", 3)] {
            write(t.path(), file);
            assert_eq!(host.call::<usize>(Request::Rescan).unwrap(), files);
        }
        assert!(!status(&mut host).watching);
    }

    /// A panic of a later walk, or of the abandoned walk of an old root, does not end the watching.
    #[test]
    fn walk_that_panics_leaves_a_watched_root_alone() {
        let (t, r) = project(&["a"]);
        let mut host = started(&r);
        for replaced in [false, true] {
            watch_hook::hang(&r, Point::IgnoreFiles);
            let rescan = host.begin_stream(Request::Rescan).unwrap();
            watch_hook::wait_hung(&r, Point::IgnoreFiles);
            if replaced {
                std::fs::rename(&r, t.path().join("old")).unwrap();
                write(&r, "x");
                eventually("the old files are gone", || view_paths(&mut host).is_empty());
            }
            watch_hook::crash(&r, Point::IgnoreFiles);
            let result = host.finish_stream::<usize>(rescan);
            assert_eq!(result.status, if replaced { StreamEnd::Done } else { StreamEnd::Failed });
            assert_new_root(&mut host, &r, &[""], &format!("replaced {replaced}"));
        }
        assert!(!host.logs().iter().any(|l| l.contains("not watching")), "{:?}", host.logs());
    }

    /// The root is replaced while the watcher thread is about to look at the links and at a `.git` that is not complete.
    /// Both are of the old root, so it does not: a link that leads nowhere then must not be removed when its target
    /// comes before the new root is watched, and there is no reason for another walk.
    #[cfg(target_os = "linux")]
    #[test]
    fn hang_of_a_new_root_with_looks_due() {
        let (t, r) = project(&["target", "keep"]);
        std::os::unix::fs::symlink("target", r.join("link")).unwrap();
        std::fs::create_dir(r.join(".git")).unwrap();
        let next = t.path().join("next");
        for file in ["keep", ".git/HEAD", ".git/info/exclude"] {
            write(&next, file);
        }
        std::os::unix::fs::symlink("target", next.join("link")).unwrap();
        let mut host = started(&r);
        // The old root's walk keeps the new one from being watched.
        watch_hook::hang(&r, Point::IgnoreFiles);
        host.send(Request::Rescan);
        watch_hook::wait_hung(&r, Point::IgnoreFiles);
        // The watcher thread ends the handling of this change, which makes the look at the links due, after the root was
        // replaced.
        watch_hook::hang(&r, Point::AddWatch);
        write(&r, "new/x");
        watch_hook::wait_hung(&r, Point::AddWatch);
        std::fs::rename(&r, t.path().join("old")).unwrap();
        std::fs::rename(&next, &r).unwrap();
        eventually("the old files are gone", || view_paths(&mut host).is_empty());
        watch_hook::answer(&r, Point::AddWatch);
        // Time for the looks, which are due after 100 ms. The thread waits for a message instead of trying again and
        // again.
        let turns = watch_hook::turns(&r);
        std::thread::sleep(Duration::from_millis(600));
        let turns = watch_hook::turns(&r) - turns;
        assert!(turns < 50, "{turns}");
        write(&r, "target");
        watch_hook::answer(&r, Point::IgnoreFiles);
        wait_indexed(&mut host, 3);
        eventually("the walks are done", || !status(&mut host).indexing);
        assert_eq!(view_paths(&mut host), set(&["keep", "link", "target"]));
        assert_eq!(status(&mut host).walks, 2);
    }

    /// An instance stops while its disk hangs, and its watcher goes when the disk answers.
    #[test]
    fn stop_during_a_hang() {
        for (first, point) in [
            (true, Point::RootCheck),
            (true, Point::SetUp),
            (true, Point::AddWatch),
            (true, Point::IgnoreFiles),
            (false, Point::SetUp),
            (false, Point::AddWatch),
            (false, Point::IgnoreFiles),
        ] {
            if cfg!(not(target_os = "linux")) && (first, point) == (false, Point::AddWatch) {
                // A new directory has no watch of its own.
                continue;
            }
            let (t, r) = project(&["a"]);
            let mut host;
            if first {
                watch_hook::hang(&r, point);
                host = Host::<IndexService>::start(args(&r));
            } else {
                host = started(&r);
                watch_hook::hang(&r, point);
                if point == Point::SetUp {
                    std::fs::rename(&r, t.path().join("old")).unwrap();
                    write(&r, "x");
                    host.send(Request::Status);
                } else {
                    write(&r, "new/x");
                    host.send(Request::Rescan);
                }
            }
            watch_hook::wait_hung(&r, point);
            assert_eq!(host.stop(), InstanceState::Stopped, "{first} {point:?}");
            watch_hook::answer(&r, point);
            eventually("nothing hangs", || watch_hook::hung(&r, point).0 == 0);
            eventually("the watcher is gone", || watch_hook::watched(&r).is_none());
        }
    }

    // ---- A disk that really does not answer ----

    #[cfg(target_os = "linux")]
    use crate::hanging_disk::Disk;

    /// Requests are answered as [`assert_answers`] checks, and in time: one may wait for [`LOOK_WAIT`], and then none does
    /// while the disk hangs. If each did, this would take 8 seconds.
    #[cfg(target_os = "linux")]
    fn assert_answers_in_time(host: &mut Host<IndexService>, files: &[&str]) {
        let begin = Instant::now();
        assert_answers(host, files);
        assert!(begin.elapsed() < Duration::from_secs(2), "{:?}", begin.elapsed());
    }

    /// The instance stops without waiting for the disk, and its watcher goes when the disk answers.
    #[cfg(target_os = "linux")]
    fn assert_stops(mut host: Host<IndexService>, root: &Path, disk: &Disk) {
        let begin = Instant::now();
        assert_eq!(host.stop(), InstanceState::Stopped);
        assert!(begin.elapsed() < Duration::from_secs(1), "{:?}", begin.elapsed());
        disk.answer();
        eventually("the watcher is gone", || watch_hook::watched(root).is_none());
    }

    /// The disk with the targets of links hangs: requests are answered, the project is watched and the instance stops. What
    /// happened to the targets meanwhile is noticed when the disk answers.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_with_link_targets() {
        use std::os::unix::fs::symlink;
        for stop in [false, true] {
            let Some(disk) = Disk::mount() else { return };
            write(&disk.path(), "a");
            write(&disk.path(), "b");
            let t = tree(&["keep", "target"]);
            let r = t.path();
            symlink("target", r.join("inside")).unwrap();
            let links = [("a", "a"), ("b", "b"), ("dangling", "later")];
            let mut host = started_with_links(r, &disk.path(), &links);
            assert_eq!(view_paths(&mut host), set(&["a", "b", "inside", "keep", "target"]));
            disk.hold();
            std::fs::remove_file(disk.behind().join("a")).unwrap();
            write(&disk.behind(), "later");
            view_paths(&mut host);
            disk.wait_held();
            assert_answers_in_time(&mut host, &["a", "b", "inside", "keep", "target"]);
            // Changes in the project, a new link to the disk included.
            std::fs::remove_file(r.join("target")).unwrap();
            symlink(disk.path().join("b"), r.join("c")).unwrap();
            write(r, "d/new");
            wait_paths(&mut host, &["a", "b", "d/new", "keep"]);
            std::fs::remove_file(r.join("b")).unwrap();
            write(r, "target");
            wait_paths(&mut host, &["a", "d/new", "inside", "keep", "target"]);
            assert_answers_in_time(&mut host, &["a", "d/new", "inside", "keep", "target"]);
            assert!(status(&mut host).watching);
            if stop {
                assert_stops(host, r, &disk);
                continue;
            }
            disk.answer();
            wait_paths(&mut host, &["c", "d/new", "dangling", "inside", "keep", "target"]);
            write(&disk.behind(), "a");
            wait_paths(&mut host, &["a", "c", "d/new", "dangling", "inside", "keep", "target"]);
            assert_eq!(status(&mut host).walks, 1);
        }
    }

    /// A link to a watched target, alone or behind another one, is replaced at once by a link to a disk that hangs.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_behind_a_replaced_link() {
        use std::os::unix::fs::symlink;
        let Some(disk) = Disk::mount() else { return };
        write(&disk.path(), "a");
        for i in 0..5 {
            let what = |step: &str| format!("round {i}: {step}");
            let t = tree(&["keep", "target"]);
            let r = t.path();
            symlink("target", r.join("link")).unwrap();
            symlink("link", r.join("chain")).unwrap();
            let mut host = started(r);
            wait_paths(&mut host, &["chain", "keep", "link", "target"]);
            disk.hold();
            symlink(disk.path().join("a"), r.join("link.tmp")).unwrap();
            rename(r, "link.tmp", "link");
            disk.wait_held();
            for file in ["new", "later"] {
                write(r, file);
                wait_listed(&mut host, file, true, &what("while the disk hangs"));
                // Later than the look at the links that follows.
                std::thread::sleep(Duration::from_millis(300));
            }
            let begin = Instant::now();
            for _ in 0..20 {
                assert!(status(&mut host).watching);
            }
            assert!(begin.elapsed() < Duration::from_secs(1), "{:?}", begin.elapsed());
            disk.answer();
            wait_paths(&mut host, &["chain", "keep", "later", "link", "new", "target"]);
            std::fs::remove_file(disk.behind().join("a")).unwrap();
            wait_paths(&mut host, &["keep", "later", "new", "target"]);
            write(&disk.behind(), "a");
            wait_paths(&mut host, &["chain", "keep", "later", "link", "new", "target"]);
        }
    }

    /// The disk with the git directory of a linked worktree hangs at each step of finding and watching its `info`: events of
    /// the project are handled. An edit of the `exclude` that somebody began meanwhile applies when the disk answers.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_with_a_git_directory_to_be_watched() {
        let Some(disk) = Disk::mount() else { return };
        let mut steps = Vec::new();
        loop {
            let (_t, r) = project(&["a.ex", "b"]);
            let r = r.canonicalize().unwrap();
            let info = link_worktree(&disk.path().join(format!("main{}", steps.len())), &r);
            // Only to know when the walk has read the rules and nothing is watched yet.
            watch_hook::hang(&r, Point::GitInfo);
            let mut host = started(&r);
            watch_hook::wait_hung(&r, Point::GitInfo);
            disk.hold_after(steps.len());
            watch_hook::answer(&r, Point::GitInfo);
            let Some(step) = disk.held_within(Duration::from_secs(5)) else {
                // It needs no more answers than that.
                disk.answer();
                break;
            };
            let exclude = info.join("exclude");
            let edit = std::thread::spawn(move || std::fs::write(exclude, "*.ex\n").unwrap());
            write(&r, "d/new.ex");
            std::fs::remove_file(r.join("b")).unwrap();
            wait_paths(&mut host, &[".git", "a.ex", "d/new.ex"]);
            assert_answers_in_time(&mut host, &[".git", "a.ex", "d/new.ex"]);
            let st = status(&mut host);
            assert_eq!((st.walks, st.indexing, st.watching), (1, false, true), "{step}");
            assert!(!edit.is_finished(), "{step}");
            disk.answer();
            edit.join().unwrap();
            wait_listed(&mut host, "a.ex", false, &step);
            assert_exclude_followed_from_hidden(&mut host, &info, "a.ex", &step);
            steps.push(step);
        }
        for last in ["/.git/info", "/.git/info/exclude"] {
            assert!(steps.iter().any(|step| step.ends_with(last)), "{last}: {steps:#?}");
        }
    }

    /// The same when the `info` is watched already: nobody waits for the disk but a walk and those who look for the `info`
    /// again.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_with_a_watched_git_directory() {
        for stop in [false, true] {
            let Some(disk) = Disk::mount() else { return };
            let (_t, r) = project(&["a.ex", "d/b.ex"]);
            let r = r.canonicalize().unwrap();
            let info = link_worktree(&disk.path().join("main"), &r);
            let mut host = started(&r);
            assert_exclude_followed(&mut host, &info, "a.ex", "before");
            wait_idle(&mut host);
            disk.hold();
            // Has the `info` looked for again.
            std::fs::remove_dir_all(r.join("d")).unwrap();
            disk.wait_held();
            write(&r, "e/c.ex");
            wait_paths(&mut host, &[".git", "a.ex", "e/c.ex"]);
            let rescan = host.begin_stream(Request::Rescan).unwrap();
            write(&r, "e/f/new");
            std::fs::remove_file(r.join("a.ex")).unwrap();
            wait_paths(&mut host, &[".git", "e/c.ex", "e/f/new"]);
            assert_answers_in_time(&mut host, &[".git", "e/c.ex", "e/f/new"]);
            let st = status(&mut host);
            assert!(st.indexing && st.watching);
            if stop {
                assert_stops(host, &r, &disk);
                continue;
            }
            disk.answer();
            assert_eq!(host.finish_stream::<usize>(rescan).items, vec![3]);
            assert_follows(&mut host, &r, &["", "e", "e/f"], "answers again");
            assert_exclude_followed(&mut host, &info, "e/c.ex", "answers again");
        }
    }

    /// The disk with the project hangs: requests are answered from the index, a walk waits, and so do those who wait for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_with_the_project() {
        for stop in [false, true] {
            let Some(disk) = Disk::mount() else { return };
            let r = disk.path().join("p");
            write(&r, "a");
            write(&r, "d/b");
            let mut host = started(&r);
            disk.hold();
            assert_answers_in_time(&mut host, &["a", "d/b"]);
            disk.wait_held();
            let rescan = host.begin_stream(Request::Rescan).unwrap();
            let files = host.begin_stream(Request::Files).unwrap();
            assert_answers_in_time(&mut host, &["a", "d/b"]);
            let st = status(&mut host);
            assert_eq!((st.walks, st.indexing, st.watching), (1, true, true));
            if stop {
                assert_stops(host, &r, &disk);
                continue;
            }
            write(&disk.behind(), "p/d/new");
            disk.answer();
            assert_eq!(host.finish_stream::<usize>(rescan).items, vec![3]);
            assert_eq!(host.finish_stream::<String>(files).items.len(), 3);
            assert_follows(&mut host, &r, &["", "d"], "answers again");
            assert_eq!(status(&mut host).walks, 2);
        }
    }

    /// The disk with the project hangs before the instance starts, which waits for the check of the root for a second.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_at_the_start() {
        for stop in [false, true] {
            let Some(disk) = Disk::mount() else { return };
            let r = disk.path().join("p");
            write(&r, "a");
            disk.hold();
            let begin = Instant::now();
            let mut host = Host::<IndexService>::start(args(&r));
            disk.wait_held();
            let st = status(&mut host);
            assert!(begin.elapsed() < CHECK_WAIT + Duration::from_secs(1), "{:?}", begin.elapsed());
            assert_eq!((st.walks, st.indexing, st.watching), (0, true, false));
            assert_answers_in_time(&mut host, &[]);
            if stop {
                assert_stops(host, &r, &disk);
                continue;
            }
            write(&disk.behind(), "p/d/b");
            disk.answer();
            wait_paths(&mut host, &["a", "d/b"]);
            assert!(!host.logs().iter().any(|l| l.contains("starting over")), "{:?}", host.logs());
            assert_new_root(&mut host, &r, &["", "d"], "answers again");
        }
    }

    /// The project is replaced by another machine while the disk hangs, which makes no event.
    #[cfg(target_os = "linux")]
    #[test]
    fn hanging_disk_with_a_project_that_is_replaced() {
        let Some(disk) = Disk::mount() else { return };
        let r = disk.path().join("p");
        write(&r, "a");
        let mut host = started(&r);
        disk.hold();
        view_paths(&mut host);
        disk.wait_held();
        std::fs::rename(disk.behind().join("p"), disk.behind().join("old")).unwrap();
        write(&disk.behind(), "p/d/x");
        assert_answers_in_time(&mut host, &["a"]);
        disk.answer();
        wait_paths(&mut host, &["d/x"]);
        assert_new_root(&mut host, &r, &["", "d"], "answers again");
    }

    /// The recursive mode used on macOS and Windows, exercised with inotify.
    #[test]
    fn watch_recursive_mode() {
        let t = tree(&["a", "src/main.rs", "build/out.o"]);
        let r = t.path();
        std::fs::write(r.join(".gitignore"), "build/\n").unwrap();
        watch_hook::recursive(r);
        let outside = tree(&["moved/one", "moved/sub/two"]);
        let mut host = started(r);
        assert!(status(&mut host).watching);
        write(r, "src/new.rs");
        write(r, "build/ignored.o");
        write(r, "build/deep/ignored");
        std::fs::remove_file(r.join("a")).unwrap();
        wait_paths(&mut host, &[".gitignore", "src/main.rs", "src/new.rs"]);
        std::fs::rename(outside.path().join("moved"), r.join("moved")).unwrap();
        wait_paths(&mut host, &[".gitignore", "src/main.rs", "src/new.rs", "moved/one", "moved/sub/two"]);
        write(r, "moved/sub/three");
        rename(r, "src", "lib");
        wait_paths(
            &mut host,
            &[".gitignore", "lib/main.rs", "lib/new.rs", "moved/one", "moved/sub/two", "moved/sub/three"],
        );
        std::fs::remove_dir_all(r.join("moved")).unwrap();
        wait_paths(&mut host, &[".gitignore", "lib/main.rs", "lib/new.rs"]);
        eventually("known directories follow", || watched(r) == set(&["", "lib"]));
        std::fs::write(r.join(".gitignore"), "build/\n*.rs\n").unwrap();
        wait_paths(&mut host, &[".gitignore"]);
        assert!(status(&mut host).walks >= 2);
    }
}
