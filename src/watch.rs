//! The file watcher: keeps the index current between walks (spec "Watching").
//!
//! **What is watched.** Exactly the directories the walk descends into (not ignored, not a VCS directory, not
//! hidden when `include_hidden` is false). On Linux every such directory gets its own non-recursive inotify
//! watch ([`Mode::PerDir`]): the root before its first walk begins, the others from the walk's directory callback
//! ([`walk::walk_dirs`]), which runs before the walker lists the directory, so nothing created in it after
//! that point is missed. In addition, `<dir>/.git/info` is watched when it exists, so a change to
//! `.git/info/exclude` is seen although `.git` itself is not watched: it is checked (one `stat` while not
//! watched) whenever a walk confirms the directory, the root at the start of every full walk, and when a `.git`
//! (or `.git/info`) directory is created or renamed into a known directory (`git init`). Elsewhere (macOS FSEvents, Windows) the
//! root is watched recursively and events below ignored directories are filtered ([`Mode::Recursive`]). The `info` that a
//! `.git` file leads to is watched apart from these, see "Linked worktrees and submodules".
//!
//! In both modes the watcher keeps the set of known directories (root-relative), each stamped with the value of
//! a clock when it was last confirmed by a walk or added by the watcher. A full walk starts by advancing the
//! clock ([`Preparation::begin_walk`]) and confirms every directory it visits; when it finishes and its index
//! becomes current, directories with an older stamp are dropped together with their watches
//! ([`Watcher::walk_done`]).
//!
//! **Watches that are gone.** A known directory may have lost its watch: it was replaced by another one, and the
//! events that say so were lost, or were dropped for a full rescan. Full walks therefore re-add the watch of every
//! directory they visit after lost events, after a rescan whose batch reported a directory, and when the user asks
//! for a rescan ([`Watcher::distrust`]), until a walk that began after the last such incident has finished and its
//! index became current (a walk that fails does not count). Other full walks re-add nothing, because that costs a
//! round trip to the backend's thread per directory. The watcher's own walk of a reported directory always does.
//!
//! **Renamed directories.** inotify has one watch per directory, not per path. When a directory is watched under
//! its new path before the old path is forgotten, which a walk running during the rename does, removing the watch
//! of the old path ends that of the new one. The watcher therefore remembers each directory's identity and
//! watches the new path again.
//!
//! **The root.** When the root is removed or renamed, its watch follows the old directory or ends, and no event
//! tells of a new one at the same path. The watcher thread reports such an event as [`Output::RootLost`]; renaming a
//! directory above the root produces no event, so the service also asks [`Watcher::root_changed`] at every request,
//! which compares the identity of the directory at the root's path with that of the watched one. In both cases it
//! calls [`Watcher::renew`] and starts a walk, which replaces the backend, forgets every directory and watches the root
//! again, if there is one ([`Preparation::watch_root`]); until that walk begins [`Watcher::is_watching`] is false. What
//! is still under way for the old root (events in the old backend, translations in the watcher thread) carries the
//! number of its backend and is dropped. Events that are handled before the walk begins are dropped too: the walk sees
//! what they report, and a path missing then may be there when the root is watched, without another event. Only when
//! they are about ignore files, which the walk may have looked at before, or about the root itself, another walk follows
//! it.
//!
//! That look at the path is made on a thread of its own ([`Looks`]), since it can hang on a network file system. A
//! look that is late or fails for another reason than "not there" changes nothing. Everything else that touches the
//! disk, adding watches included, happens on the thread of a walk or on the watcher thread, which hold locks meanwhile;
//! the service's handle, [`Watcher`], takes none of these. The disk of a link's target can be another one, see "Symbolic
//! links".
//!
//! In [`Mode::Recursive`] an event that tells that the root was removed or renamed need not be news. FSEvents also reports
//! what happened shortly before the watch (seen up to 10 ms), such as the removal of the root before this one, and a root
//! can be renamed and renamed back. The watcher thread therefore looks at the path first ([`Shared::is_root_there`]). When
//! it certainly leads to the watched directory by the same real path, the index stays, and a full rescan follows: there is
//! no event of what changed while the root had another name, and the debouncer drops the events below a path that was
//! removed. That is certain when device, inode number, creation time and canonical path are the same as just before the
//! watch was added. Otherwise the service starts over: also when the file system tells no creation time or no canonical path, and
//! when the same directory has another real path now (the root is a link, or the case of its name changed), since FSEvents
//! goes by that path. While the look hangs, nothing is reported, and the service goes on answering.
//!
//! **Threads.** `notify` runs its backend thread and the debouncer's thread. The backend is created first, so
//! that a failure to create it (inotify instance limit, too many open files) leaves no debouncer thread behind.
//! The debouncer hands each batch of debounced events to a channel; the watcher's own thread (`quarry-watch`)
//! translates them into index changes, walking new directories itself, and sends the results to the service
//! through a [`Sink`]. Nothing here touches the index: the service applies the changes in `handle`.
//!
//! **Swallowed events.** `notify-debouncer-full` drops every event of a path that was created and then removed,
//! or created and then renamed away, within its window. A walk running meanwhile may have listed that file, and
//! nothing would remove it. The backend's handler therefore also sends the paths of raw removal and rename-away
//! events straight to the watcher thread ([`translate_removed`]): each such path that is gone from the disk is
//! removed from the index (a known directory with everything below it); paths that exist again are left to the
//! debounced events, except that a directory's own path is removed, because a file may have had it.
//! Removals are idempotent, so handling a path twice is harmless.
//! The rules of a walk can come from an ignore file or a `.git` that was swallowed too. The removal of one in a known
//! directory therefore starts a full rescan, but only when half a second later no other reason has ([`RulesGone`]): of
//! one that was there for longer the debouncer tells as well.
//!
//! **Translation** ([`translate`]). Only creations, removals and renames are considered; content and metadata
//! changes are ignored. Each affected path is compared with the disk at translation time, which makes the
//! result independent of how the backend reports (or pairs) renames: a path that is a file now and not
//! ignored is added; a path that no longer exists is removed (or, if it was a known directory, every path
//! below it is removed and its watches dropped); a directory that exists now and is not ignored is walked
//! with the same rules, its files added and its directories watched. A rename is thus a remove of the old
//! path and an add of the new one, paired or not. All changes are idempotent.
//!
//! **Symbolic links.** A link to a file is an entry, so it comes and goes with its target, for which there is no event
//! at the link's path. The watcher keeps the set of links that walks and events met. Those that lead to their target
//! through known directories only, if need be over other links ([`Shared::look_inside`]), it looks at itself shortly
//! after any change and after a full walk ([`Shared::check_links_inside`], [`LinkTimer`]). It finds out anew each time
//! which they are, because a link can have been replaced before the event comes; requests go by the last time. All
//! others count as links that lead outside: their targets (outside the root, in an excluded directory, or behind a
//! linked one) make no event, and the disk there can be another one that hangs. A thread of their own (`quarry-links`,
//! [`look_outside`]) looks at these, never the watcher thread: after a change too, and when a request asks
//! ([`Watcher::ask_links`]), but for requests not more often than every [`LINK_PAUSE`], and in any case with the rest
//! of [`LINK_REST`]. A request waits for the result ([`Watcher::links_changed`]) unless it is known to come late. That
//! thread only looks. The watcher thread turns its [`Finding`]s into changes, so that these are in one order with those
//! that come from events, and drops one about a link that was met again since. While a target hangs the thread hangs
//! with it, and no link that leads outside is followed; what it found before that is used at the next request. A link
//! that took long is looked at after the others the next time. Full walks look at all targets themselves, and hang with
//! them.
//!
//! **Linked worktrees and submodules.** There `.git` is a file, and the `info/exclude` that applies can be anywhere, also
//! on a disk that hangs. Whoever reads the rules of a known directory records what its `.git` file led to
//! ([`Shared::meet_git`]), with the text that the rules are made of. A thread of its own (`quarry-git`,
//! [`follow_git_files`]) watches the `info` directories of these records, each once, with a backend of its own, but for
//! those that the watches above cover ([`Infos`]). It does so after a walk and after the known directories have changed;
//! when its watches or the texts are others than before, it compares the texts with the files, since a change before the
//! watch makes no event, and a walk can record late what it read before that. The watcher thread goes by the records
//! instead of following the files ([`Shared::recall`]), so it can use old rules until a walk has read the new ones; when
//! that walk finds others, another one follows, and also when both read a new `.git` file during a walk and find
//! different texts. It follows only a `.git` file that has no record yet.
//!
//! **Full rescans.** A change to `.gitignore`, `.ignore` or an `info/exclude` that applies in a directory that is not
//! ignored, a `.git` file that is edited, a `.git` that appears in or goes from such a directory (ignore files apply from the top level of a
//! repository downwards, see [`IgnoreRules`]), or lost events (notify's rescan flag, which inotify sets on queue overflow and FSEvents on dropped
//! events), produce [`Output::Rescan`] instead of incremental changes; the rest of that batch is dropped,
//! since the walk starts after those events and sees their effect (it re-adds the watches if the batch reported a
//! directory, see above). Ignore rules are cached per directory
//! ([`IgnoreRules`]) and the cache is cleared at every full walk; the rules of a directory that is created or
//! removed are dropped from the cache.
//!
//! **Incomplete repositories.** What the rules depend on in a `.git` can come after the walk that its appearance starts:
//! the `HEAD` that makes it a repository, its `info`, or the git directory that a `.git` file names, which can be
//! anywhere. Whoever reads the rules of a directory with such a `.git` reports it, and `quarry-git` looks at it
//! again until it is complete, at first every 100 ms and then after a quarter of the time that has passed, at least
//! every 30 seconds; a change starts a full rescan.
//!
//! **Failures.** Reaching the inotify watch limit, or an error from the backend, stops watching: every watch
//! is dropped and [`Output::Failed`] is sent once. Errors about a single path that vanished or cannot be
//! watched (for example an unreadable directory) only leave that directory unwatched.
//!
//! Implementation note: `notify-debouncer-full` keeps the list of watched roots in a `Vec` and scans it on
//! every `watch` call, which is quadratic for the hundreds of thousands of directories of a large tree. The
//! debouncer is therefore only used for debouncing: it is built over [`SharedWatcher`], whose backend watcher
//! is shared with this module, and every watch is added and removed on the backend directly.

use crate::walk::{self, GitFile, GitState, IgnoreFiles, IgnoreRules, OnGit, Recall, Visitor, WalkConfig};
use notify::event::{EventKind, ModifyKind, RenameMode};
use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};
use notify_debouncer_full::{DebounceEventResult, DebouncedEvent, Debouncer, NoCache, new_debouncer_opt};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// The debouncing window.
const DEBOUNCE: Duration = Duration::from_millis(100);

/// How long after a change the watcher thread looks at the symbolic links, together for all changes in between.
const LINK_DELAY: Duration = Duration::from_millis(100);

/// The watcher rests this many times as long as the last look at the links took before the next one, so that many
/// links and continuing changes do not keep a core busy.
const LINK_REST: u32 = 20;

/// How long after a look at the targets outside a request can start the next one, so that typing does not look at them
/// at every key.
const LINK_PAUSE: Duration = Duration::from_millis(500);

/// Requests do not wait for looks at the targets outside while the last one took longer.
const LINK_QUICK: Duration = Duration::from_millis(20);

/// How many links in a row lead to a file at most (the limit of Linux).
const LINK_CHAIN: usize = 40;

/// How soon and how seldom the watcher looks at a `.git` that is not complete (see [`Unfinished`]).
const UNFINISHED_MIN: Duration = Duration::from_millis(100);
const UNFINISHED_MAX: Duration = Duration::from_secs(30);

/// How long a request waits for the look at the root's path (see [`Looks`]) and for the one at the targets outside (see
/// [`LinkLooks`]), together.
pub const LOOK_WAIT: Duration = Duration::from_millis(200);

/// How long the watcher thread waits for the debouncer to tell of the removal of an ignore file (see [`RulesGone`]).
const RULES_GONE_WAIT: Duration = Duration::from_millis(500);

/// How often and how far apart [`Preparation::watch_root`] tries to create a new backend.
const RENEW_TRIES: u32 = 20;
const RENEW_PAUSE: Duration = Duration::from_millis(10);

/// One change to the index, with a root-relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Add(String),
    Remove(String),
    /// Remove every path below this directory.
    RemoveDir(String),
}

/// What the watcher reports to the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// Changes to the index of the root that [`Watcher::backend`] had this number for; to be dropped when it has
    /// another one now.
    Changes { backend: u64, changes: Vec<Change> },
    /// Start a full walk.
    Rescan,
    /// The root directory was removed or renamed, and its path does not certainly lead to it as before ([`Watcher::root_changed`] is
    /// true until the service has called [`Watcher::renew`]).
    RootLost,
    /// Watching has stopped for good; the message says why.
    Failed(String),
}

pub type Sink = Arc<dyn Fn(Output) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// One non-recursive watch per directory (Linux).
    PerDir,
    /// One recursive watch on the root; events are filtered (macOS, Windows).
    Recursive,
}

fn mode_for(_root: &Path) -> Mode {
    #[cfg(test)]
    if hook::is_recursive(_root) {
        return Mode::Recursive;
    }
    if cfg!(target_os = "linux") { Mode::PerDir } else { Mode::Recursive }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The backend watcher, shared between the debouncer and this module (see the module docs).
type Backend = Arc<Mutex<Option<RecommendedWatcher>>>;

/// Where the backend's event handler passes events on to.
#[derive(Default)]
struct Gate {
    /// The number of the backend whose events pass (see [`RootWatch`]). An earlier one may still have events of the
    /// old tree to report, and the removal of its root would make the debouncer drop the events of the new tree.
    backend: u64,
    /// The debouncer's handler, once it exists.
    next: Option<Box<dyn notify::EventHandler>>,
}

type Slot = Arc<Mutex<Gate>>;

thread_local! {
    /// Hands the backend created in [`Watcher::start`] to [`SharedWatcher::new`], which `new_debouncer_opt` calls
    /// on the same thread.
    static PREPARED: RefCell<Option<(Backend, Slot)>> = const { RefCell::new(None) };
}

/// The watcher type given to the debouncer: a handle on the shared backend, which already exists.
struct SharedWatcher(Backend);

impl notify::Watcher for SharedWatcher {
    fn new<F: notify::EventHandler>(handler: F, _config: notify::Config) -> notify::Result<Self> {
        let (backend, slot) = PREPARED
            .with(|p| p.borrow_mut().take())
            .ok_or_else(|| notify::Error::generic("no backend was prepared on this thread"))?;
        lock(&slot).next = Some(Box::new(handler));
        Ok(SharedWatcher(backend))
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()> {
        match lock(&self.0).as_mut() {
            Some(w) => w.watch(path, recursive_mode),
            None => Err(notify::Error::generic("the watcher is closed")),
        }
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        match lock(&self.0).as_mut() {
            Some(w) => w.unwatch(path),
            None => Err(notify::Error::generic("the watcher is closed")),
        }
    }

    fn kind() -> notify::WatcherKind {
        RecommendedWatcher::kind()
    }
}

/// The paths a raw backend event reports as gone from where they were: removed, or renamed away.
fn removed_paths(event: &notify::Event) -> &[PathBuf] {
    match event.kind {
        EventKind::Remove(_)
        | EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Any | RenameMode::Other)) => &event.paths,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => &event.paths[..event.paths.len().min(1)],
        _ => &[],
    }
}

/// Handles an event of the backend `number`: passes it on to the debouncer and the paths of removals and renames
/// to the watcher thread at once (see "Swallowed events" in the module docs). Nothing passes for a backend that
/// is not the current one; the lock makes that exact.
fn deliver(slot: &Slot, number: u64, tx: &Sender<Msg>, result: notify::Result<notify::Event>) {
    let mut gate = lock(slot);
    if gate.backend != number {
        return;
    }
    let removed = result.as_ref().map_or(&[][..], removed_paths).to_vec();
    if let Some(next) = gate.next.as_mut() {
        next.handle_event(result);
    }
    if !removed.is_empty() {
        let _ = tx.send(Msg::Removed { backend: number, paths: removed });
    }
}

/// Creates the backend watcher with the given number (see [`RootWatch`]).
fn create_backend(_root: &Path, number: u64, tx: Sender<Msg>, slot: Slot) -> notify::Result<RecommendedWatcher> {
    #[cfg(test)]
    if hook::backend_fails(_root) {
        return Err(notify::Error::generic("simulated backend failure"));
    }
    #[cfg(test)]
    let root = _root.to_path_buf();
    #[cfg(test)]
    hook::backend_created(&root, number, &slot, &tx);
    let handler = move |result| {
        #[cfg(test)]
        hook::reported(&root, &format!("backend {number}"), &result);
        deliver(&slot, number, &tx, result);
    };
    RecommendedWatcher::new(handler, notify::Config::default())
}

/// Does an error from adding a watch say that nothing is at the path?
fn is_not_found(e: &notify::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match &e.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(e) => matches!(e.kind(), NotFound | NotADirectory),
        _ => false,
    }
}

/// Is an error from adding a watch fatal for the whole watcher (rather than for one directory)?
fn watch_error_is_fatal(e: &notify::Error) -> bool {
    matches!(e.kind, notify::ErrorKind::MaxFilesWatch | notify::ErrorKind::Generic(_))
}

fn describe(e: &notify::Error) -> String {
    match e.kind {
        notify::ErrorKind::MaxFilesWatch => {
            "the file watch limit is reached (raise fs.inotify.max_user_watches)".to_string()
        }
        _ => e.to_string(),
    }
}

/// The message for an asynchronous error batch from the debouncer, if it stops watching. Errors about a single
/// path that vanished are not fatal.
fn fatal_errors(errors: &[notify::Error]) -> Option<String> {
    errors
        .iter()
        .find(|e| !matches!(e.kind, notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound))
        .map(|e| format!("file watcher error: {}", describe(e)))
}

/// Identifies a directory on disk whatever its path is: device and inode number.
type DirId = (u64, u64);

/// What a path leads to (a symbolic link is followed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Dir(DirId),
    /// Nothing, or no directory.
    NoDir,
    /// An error that says neither, such as a file server that is gone or a directory above that cannot be searched.
    Unknown,
}

fn look_at(path: &Path) -> Found {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let meta = match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => return Found::NoDir,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Found::NoDir,
        Err(_) => return Found::Unknown,
    };
    let id = id_of(&meta);
    #[cfg(test)]
    let id = if hook::has_same_identity(path) { (0, 1) } else { id };
    Found::Dir(id)
}

#[cfg(unix)]
fn id_of(meta: &std::fs::Metadata) -> DirId {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// The creation time stands in for the file index, which the standard library does not offer.
#[cfg(not(unix))]
fn id_of(meta: &std::fs::Metadata) -> DirId {
    let created = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    created.map_or((0, 0), |d| (d.as_secs(), u64::from(d.subsec_nanos())))
}

/// What a path certainly leads to: a directory, also when its inode number is used again, and by which real path, since
/// the events of a recursive watch go by that.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RootPlace {
    id: DirId,
    created: SystemTime,
    canonical: PathBuf,
}

impl RootPlace {
    /// `None` if there is no directory at `path`, or none that can be looked at, and without a canonical path or a creation
    /// time (some file systems have none, or say 1970).
    fn of(path: &Path) -> Option<RootPlace> {
        let meta = std::fs::metadata(path).ok().filter(|meta| meta.is_dir())?;
        let created = meta.created().ok();
        #[cfg(test)]
        let created = hook::told_creation_time(path).unwrap_or(created);
        let created = created.filter(|created| *created > SystemTime::UNIX_EPOCH)?;
        Some(RootPlace { id: id_of(&meta), created, canonical: path.canonicalize().ok()? })
    }
}

/// The identity of the directory at `path`; `None` if there is none, or none that can be looked at.
fn dir_id(path: &Path) -> Option<DirId> {
    match look_at(path) {
        Found::Dir(id) => Some(id),
        Found::NoDir | Found::Unknown => None,
    }
}

/// The answer to a look at the root's path.
struct Look {
    /// The number of the backend when it was asked for.
    backend: u64,
    found: Found,
    took: Duration,
}

/// Looks at the root's path on a thread of its own, because a look at a file system that does not answer (a network
/// one whose server is gone) hangs, and the service must go on answering from its index. There is one look at a
/// time; one that takes longer than [`LOOK_WAIT`] is used by the first request after its end, and requests do not
/// wait for looks until one was fast again.
struct Looks {
    /// Asks for a look; the thread ends when this is dropped, after the look it is at.
    ask: Sender<u64>,
    answers: Receiver<Look>,
    under_way: bool,
    slow: bool,
}

impl Looks {
    fn start(root: PathBuf) -> std::io::Result<Looks> {
        let (ask, asked) = channel();
        let (answer, answers) = channel();
        std::thread::Builder::new().name("quarry-root".to_string()).spawn(move || {
            for backend in asked {
                let begin = Instant::now();
                #[cfg(test)]
                hook::at(&root, hook::Point::RootLook);
                let found = look_at(&root);
                if answer.send(Look { backend, found, took: begin.elapsed() }).is_err() {
                    break;
                }
            }
        })?;
        Ok(Looks { ask, answers, under_way: false, slow: false })
    }

    /// Whether what is at the root's path `differs` from what the backend with this number watches; false while
    /// that is not known.
    fn any(&mut self, backend: u64, differs: impl Fn(Found) -> bool) -> bool {
        if self.under_way {
            let Ok(look) = self.answers.try_recv() else { return false };
            self.finished(&look);
            if look.backend == backend && differs(look.found) {
                return true;
            }
        }
        if self.ask.send(backend).is_err() {
            return false;
        }
        self.under_way = true;
        let wait = if self.slow { Duration::ZERO } else { LOOK_WAIT };
        match self.answers.recv_timeout(wait) {
            Ok(look) => {
                self.finished(&look);
                differs(look.found)
            }
            Err(_) => {
                self.slow = true;
                false
            }
        }
    }

    fn finished(&mut self, look: &Look) {
        self.under_way = false;
        self.slow = look.took > LOOK_WAIT;
    }
}

/// What the thread that looks at the targets outside is told.
enum Job {
    /// Something changed in the project, or the watcher knows by now which links lead outside.
    Changed,
    /// A request asks for a look; to be answered when it has ended, or at once when it is too early for one.
    Asked,
    /// There are [`Shared::new_links`].
    New,
    /// The service dropped the watcher.
    Closed,
}

/// What the thread that follows the `.git` files is told.
enum GitJob {
    /// The `.git` files or the known directories have changed (see [`Shared::git_changed`]).
    Changed,
    /// There is a new entry in [`Shared::unfinished`].
    Unfinished,
    /// The backend for the `info` directories reported this.
    Event(notify::Result<notify::Event>),
    /// The service dropped the watcher.
    Closed,
}

/// The service's side of the looks at the targets outside (see "Symbolic links" in the module docs).
struct LinkLooks {
    /// When each answer was given.
    answers: Receiver<Instant>,
    /// When the look was asked for that has not been answered.
    asked: Option<Instant>,
    /// The last answer took longer than [`LOOK_WAIT`], or is overdue.
    slow: bool,
    /// [`Shared::link_changes`] at the last request.
    seen: u64,
}

impl LinkLooks {
    fn answered(&mut self, asked: Instant, answer: Instant) {
        self.asked = None;
        self.slow = answer.saturating_duration_since(asked) > LOOK_WAIT;
    }
}

/// A known directory.
struct Known {
    /// The clock value when it was last confirmed.
    stamp: u64,
    /// Its identity when it was watched last; `None` in [`Mode::Recursive`].
    id: Option<DirId>,
}

/// A symbolic link that is not excluded.
struct Link {
    /// The clock value when a walk or the watcher met it last.
    stamp: u64,
    /// Another number each time it is met, so that a look at it does not overwrite a later meeting.
    meeting: u64,
    /// Whether it led to a file when a look at it was settled last, and so whether it is listed; `None` before the first
    /// look after it was met, when the walk may have listed it or not.
    listed: Option<bool>,
    place: Place,
}

/// Where a symbolic link led when the watcher thread followed it last. What can lead it elsewhere without an event at its
/// target, a change of another link or of the known directories, is always followed by another look of that thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A walk met it for the first time, and has looked at its target.
    Unsorted,
    /// To its target through known directories only.
    Inside,
    Outside,
}

/// A look at the target of the link `rel`, as it was at this [`Link::meeting`], showed that the index is wrong or that it
/// is not known to be right.
struct Finding {
    rel: String,
    meeting: u64,
    is_file: bool,
}

/// To be done when a look at all targets outside has ended and its findings have been settled.
struct LookEnd {
    /// [`Shared::met_by_walks`] when it began.
    met: u64,
    /// Where a request waits for it.
    answer: Option<Sender<Instant>>,
}

impl LookEnd {
    fn tell(self, shared: &Shared) {
        shared.looked_after.store(self.met, Ordering::Release);
        if let Some(answer) = self.answer {
            let _ = answer.send(Instant::now());
        }
    }
}

/// A `.git` file in a known directory, and what it led to when a walk or the watcher met it.
struct MetGitFile {
    /// The clock value then.
    stamp: u64,
    /// The watcher thread has used this since it asked for a walk last (see [`Shared::ask_walk`]).
    recalled: bool,
    file: GitFile,
}

/// A directory whose `.git` is not complete (see "Incomplete repositories" in the module docs).
struct Unfinished {
    state: GitState,
    /// When it was first found in this state, and when it was looked at last.
    since: Instant,
    looked: Instant,
}

impl Unfinished {
    fn due(&self) -> Instant {
        self.looked + ((self.looked - self.since) / 4).clamp(UNFINISHED_MIN, UNFINISHED_MAX)
    }
}

#[derive(Default)]
struct DirState {
    /// Known directories (root-relative; "" is the root). In [`Mode::PerDir`] each has a watch; so does a
    /// `<dir>/.git/info` entry.
    dirs: BTreeMap<String, Known>,
    /// The path under which each directory was watched last (see "Renamed directories" in the module docs).
    ids: HashMap<DirId, String>,
    /// The symbolic links (see "Symbolic links" in the module docs).
    links: BTreeMap<String, Link>,
    /// By root-relative directory (see "Linked worktrees and submodules" in the module docs).
    git_files: BTreeMap<String, MetGitFile>,
    /// One of these is new or another one since they were compared with the disk (see [`Infos::follow`]). What it was read
    /// from can have changed before its `info` was watched.
    git_files_unchecked: bool,
    meetings: u64,
    clock: u64,
    /// The number of the backend that was created last.
    backend: u64,
    failed: bool,
}

/// What the current backend watches as the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootState {
    /// This directory.
    Watched(DirId),
    /// A directory that was removed or renamed since.
    Lost,
    /// Nothing: there was no directory at the root's path.
    Missing,
}

/// The current backend and its root.
struct RootWatch {
    /// Counts the roots, each with a backend of its own ([`Watcher::renew`]), so that what is still under way for an
    /// earlier root (events, their translation, changes) does not touch the current one.
    backend: u64,
    state: RootState,
    /// What this backend watches, if that is certain; for [`Shared::is_root_there`], in [`Mode::Recursive`] only.
    place: Option<RootPlace>,
    /// The first walk of this root has not begun. Until then the root need not be watched, whatever `state` says, and
    /// events tell nothing that the walk will not see.
    pending: bool,
}

/// State shared by the service's handle, the walk tasks and the watcher's threads. `state`, `backend` and the [`Gate`] are
/// locked while the project's disk is looked at, so the service's thread must not lock them. No lock is held while a
/// `.git` file is followed, since the disk there can be another one.
struct Shared {
    root: PathBuf,
    /// The root as configured and canonicalized: backends may report either form (FSEvents reports
    /// `/private/var/...` for `/var/...`).
    roots: Mutex<Vec<PathBuf>>,
    mode: Mode,
    backend: Backend,
    /// Has a lock of its own, held only briefly, because every request reads it.
    root_watch: Mutex<RootWatch>,
    state: Mutex<DirState>,
    /// What the last full walk uses (see [`walk::ignore_files_for`]); so does everything between two walks.
    ignore_files: Mutex<IgnoreFiles>,
    /// By root-relative directory.
    unfinished: Mutex<BTreeMap<String, Unfinished>>,
    /// To the thread that follows the `.git` files. It can hang for long, so there is one [`GitJob::Changed`] at a time
    /// (`git_queued`).
    git_jobs: Sender<GitJob>,
    git_queued: AtomicBool,
    /// The `info` directories of `.git` files that the watches of the project cover (root-relative). Has a lock of its
    /// own, held only briefly.
    infos_inside: Mutex<BTreeSet<String>>,
    /// The watcher thread used what a `.git` file led to before, and the running walk found something else; or two that read
    /// it during the walk found different texts.
    recalled_old: AtomicBool,
    /// To the thread that looks at the targets outside. It can hang for long, so there is one [`Job::Changed`] at a time
    /// (`change_queued`), and one [`Job::New`] for all `new_links`.
    jobs: Sender<Job>,
    change_queued: AtomicBool,
    /// Links that the watcher met, with their [`Link::meeting`]; not listed until they have been looked at.
    new_links: Mutex<BTreeMap<String, u64>>,
    /// There are links that lead outside; written under the lock of `state`.
    leads_outside: AtomicBool,
    /// What that thread found and the watcher thread has not handled. Has a lock of its own, held only briefly, so that a
    /// request can have it handled while the look hangs at a later link.
    findings: Mutex<Vec<Finding>>,
    /// How many findings have not been settled, whether still in `findings` or not.
    unsettled: AtomicUsize,
    /// How many microseconds the last look at all targets outside took.
    look_took: AtomicU64,
    /// Counts the links that walks met, and those of them that such a look came after.
    met_by_walks: AtomicU64,
    looked_after: AtomicU64,
    /// Counts the [`Output::Changes`] that came from these looks, after they were sent.
    link_changes: AtomicU64,
    /// Watching and not failed.
    active: AtomicBool,
    /// The service dropped the watcher.
    closed: AtomicBool,
    /// How many times directories may have lost their watch unnoticed: events were lost or dropped, or somebody
    /// asked for a rescan.
    lost: AtomicU64,
    /// The value of `lost` when the last full walk that re-added its watches began; while `lost` is larger, full
    /// walks re-add the watches of the directories they visit (see [`Preparation::begin_walk`]).
    rewatched: AtomicU64,
    /// Counts full walks; the watcher thread clears its rule cache when it changes.
    walks: AtomicU64,
    sink: Sink,
}

/// `root` as configured and, if different, canonicalized; `None` if nothing is there.
fn root_forms(root: &Path) -> Option<Vec<PathBuf>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let mut roots = vec![root.to_path_buf()];
    match root.canonicalize() {
        Ok(canonical) if canonical != root => roots.push(canonical),
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return None,
        Ok(_) | Err(_) => {}
    }
    Some(roots)
}

/// Root-relative, `/`-separated form of `path` under one of `roots`.
fn relative(roots: &[PathBuf], path: &Path) -> Option<String> {
    let rel = roots.iter().find_map(|r| path.strip_prefix(r).ok())?;
    let mut out = String::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(s.to_str()?);
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// Is `path` (root-relative) equal to or below the directory `dir`?
fn at_or_below(path: &str, dir: &str) -> bool {
    dir.is_empty() || path == dir || (path.starts_with(dir) && path.as_bytes().get(dir.len()) == Some(&b'/'))
}

/// The `.git/info` entry of the directory `rel`.
fn git_info(rel: &str) -> String {
    if rel.is_empty() { ".git/info".to_string() } else { format!("{rel}/.git/info") }
}

/// The path to which `target`, the content of the symbolic link `link`, leads (both root-relative but for `target`),
/// if every directory on the way `is_known`. That one can be anything, also another link.
fn follow(roots: &[PathBuf], link: &str, target: &Path, is_known: impl Fn(&str) -> bool) -> Option<String> {
    let text = target.to_str()?;
    if text.ends_with('/') || text.ends_with("/.") {
        // Leads nowhere when there is a file.
        return None;
    }
    let (mut path, rest) = match target.is_absolute() {
        true => (String::new(), roots.iter().find_map(|root| target.strip_prefix(root).ok())?),
        false => (link.rsplit_once('/').map_or("", |(dir, _)| dir).to_string(), target),
    };
    for step in rest.components() {
        // Here, not after the step, since the last one need not lead to a directory.
        if !is_known(&path) {
            return None;
        }
        match step {
            Component::CurDir => {}
            Component::ParentDir if path.is_empty() => return None,
            Component::ParentDir => path.truncate(path.rfind('/').unwrap_or(0)),
            Component::Normal(name) => {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(name.to_str()?);
            }
            _ => return None,
        }
    }
    Some(path)
}

impl Shared {
    fn abs(&self, rel: &str) -> PathBuf {
        if rel.is_empty() { self.root.clone() } else { self.root.join(rel) }
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Watches the root for the backend `number` and records what is watched. The identity is taken before the watch
    /// is added: a root replaced in between then counts as changed at the next look instead of never. It is also
    /// recorded before that, since a removal can be reported as soon as there is a watch, and must find a watched root
    /// then. So are the forms of its path, by which its events are recognized, looked at after the identity: before that
    /// there may have been nothing to canonicalize yet. When nothing is at the path the root is missing, which is no error,
    /// even if there is a directory again by now.
    fn watch_root(&self, st: &mut DirState, number: u64) -> Result<(), String> {
        // Before the identity: a root that is replaced in between is another one for the event that tells of it.
        let place = if self.mode == Mode::Recursive { RootPlace::of(&self.root) } else { None };
        let id = dir_id(&self.root);
        #[cfg(test)]
        hook::at(&self.root, hook::Point::RootForms);
        let Some((id, forms)) = id.zip(root_forms(&self.root)) else {
            self.set_root(number, RootState::Missing, None);
            return Ok(());
        };
        *lock(&self.roots) = forms;
        let recursive = match self.mode {
            Mode::PerDir => RecursiveMode::NonRecursive,
            Mode::Recursive => RecursiveMode::Recursive,
        };
        self.set_root(number, RootState::Watched(id), place);
        #[cfg(test)]
        hook::root_watch_step(&self.root);
        #[cfg(test)]
        hook::at(&self.root, hook::Point::AddWatch);
        let path = &self.root;
        #[cfg(test)]
        let path = &hook::path_to_watch(path);
        let result = lock(&self.backend).as_mut().map_or(Ok(()), |watcher| watcher.watch(path, recursive));
        #[cfg(test)]
        hook::note(&self.root, format!("backend {number}: watch added: {result:?}"));
        #[cfg(test)]
        hook::root_watch_step(&self.root);
        if let Err(e) = result {
            let mut root = lock(&self.root_watch);
            if root.backend == number && root.state == RootState::Watched(id) {
                root.state = RootState::Missing;
            }
            if is_not_found(&e) {
                return Ok(());
            }
            return Err(format!("cannot watch {}: {}", self.root.display(), describe(&e)));
        }
        let stamp = st.clock;
        match self.mode {
            Mode::PerDir => {
                st.dirs.insert(String::new(), Known { stamp, id: Some(id) });
                st.ids.insert(id, String::new());
                self.watch_git_info(st, "", true)?;
            }
            Mode::Recursive => {
                st.dirs.insert(String::new(), Known { stamp, id: None });
            }
        }
        Ok(())
    }

    /// Records what the backend `number` watches, unless the root was replaced since.
    fn set_root(&self, number: u64, state: RootState, place: Option<RootPlace>) {
        let mut root = lock(&self.root_watch);
        if root.backend == number {
            root.state = state;
            root.place = place;
        }
    }

    /// Whether the root of the backend `number` is the current one, and its first walk has not begun.
    fn is_pending(&self, number: u64) -> bool {
        let root = lock(&self.root_watch);
        root.backend == number && root.pending
    }

    /// The number of the current backend; `None` until the first walk of its root begins. Changes found by comparing
    /// paths with the disk before that must not reach the index: what appears on the disk before the root is watched
    /// makes no event that would correct them.
    fn settled_backend(&self) -> Option<u64> {
        let root = lock(&self.root_watch);
        (!root.pending).then_some(root.backend)
    }

    /// The number of the current backend.
    fn backend_number(&self) -> u64 {
        lock(&self.root_watch).backend
    }

    /// Whether the root's path certainly leads to the directory that the backend with this number watches, by the same real
    /// path, although the backend reported the root removed or renamed. The look can hang, so no lock is held.
    fn is_root_there(&self, backend: u64) -> bool {
        let watched = {
            let root = lock(&self.root_watch);
            let current = root.backend == backend && matches!(root.state, RootState::Watched(_));
            root.place.clone().filter(|_| current)
        };
        if watched.is_none() {
            return false;
        }
        #[cfg(test)]
        hook::at(&self.root, hook::Point::RootEvent);
        watched == RootPlace::of(&self.root)
    }

    /// The backend with this number reported the root removed or renamed; returns false if that is no news.
    fn root_lost(&self, backend: u64) -> bool {
        let mut root = lock(&self.root_watch);
        let news = root.backend == backend && matches!(root.state, RootState::Watched(_));
        if news {
            root.state = RootState::Lost;
        }
        news
    }

    /// Adds a watch on `abs`; `Ok(false)` if that directory cannot be watched (vanished, unreadable).
    fn watch(&self, abs: &Path) -> Result<bool, String> {
        let mut backend = lock(&self.backend);
        #[cfg(test)]
        hook::at(&self.root, hook::Point::AddWatch);
        let Some(watcher) = backend.as_mut() else { return Ok(false) };
        match watcher.watch(abs, RecursiveMode::NonRecursive) {
            Ok(()) => Ok(true),
            Err(e) if watch_error_is_fatal(&e) => Err(format!("cannot watch {}: {}", abs.display(), describe(&e))),
            Err(_) => Ok(false),
        }
    }

    /// Watches the directory `rel` and records it as known with `stamp`, also when it is known already (adding a
    /// watch that exists changes nothing). `Ok(false)` if it cannot be watched; it is not known then.
    /// [`Mode::PerDir`] only.
    fn watch_dir(&self, st: &mut DirState, rel: &str, stamp: u64) -> Result<bool, String> {
        let abs = self.abs(rel);
        let watched = self.watch(&abs)?;
        let id = if watched { dir_id(&abs) } else { None };
        let before = match watched {
            true => st.dirs.insert(rel.to_string(), Known { stamp, id }),
            false => st.dirs.remove(rel),
        };
        self.dirs_changed(st);
        if let Some(old) = before.and_then(|k| k.id).filter(|old| id != Some(*old)) {
            self.release(st, rel, old)?;
        }
        if let Some(id) = id {
            st.ids.insert(id, rel.to_string());
        }
        Ok(watched)
    }

    /// The watch that `rel` had on the directory `id` is gone. When that directory was watched under another path
    /// since (it was renamed), the two shared one inotify watch, so it is watched again there.
    fn release(&self, st: &mut DirState, rel: &str, id: DirId) -> Result<(), String> {
        let Some(path) = st.ids.remove(&id).filter(|path| path != rel) else { return Ok(()) };
        if let Some(stamp) = st.dirs.get(&path).map(|k| k.stamp) {
            self.watch_dir(st, &path, stamp)?;
        }
        Ok(())
    }

    /// Forgets the known directories `rels`, dropping their watches.
    fn drop_dirs(&self, st: &mut DirState, rels: &[String]) -> Result<(), String> {
        let ids: Vec<Option<DirId>> = rels.iter().map(|rel| st.dirs.remove(rel).and_then(|k| k.id)).collect();
        self.dirs_changed(st);
        if self.mode != Mode::PerDir {
            return Ok(());
        }
        if let Some(watcher) = lock(&self.backend).as_mut() {
            for rel in rels {
                // Fails harmlessly when the backend already dropped the watch of a removed directory.
                let _ = watcher.unwatch(&self.abs(rel));
            }
        }
        for (rel, id) in rels.iter().zip(ids) {
            if let Some(id) = id {
                self.release(st, rel, id)?;
            }
        }
        Ok(())
    }

    /// Runs `f` on the directory state unless watching has ended; its error stops watching for good.
    fn with_state(&self, f: impl FnOnce(&mut DirState) -> Result<(), String>) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let result = {
            let mut st = lock(&self.state);
            if st.failed {
                return;
            }
            f(&mut st)
        };
        if let Err(message) = result {
            self.fail(message);
        }
    }

    /// Records the directory `rel` as known; in [`Mode::PerDir`] it is watched, and its `.git/info` too when that
    /// is a directory. Without `force` what is known already is only confirmed, not watched again.
    fn mark(&self, rel: &str, force: bool) {
        self.with_state(|st| {
            let stamp = st.clock;
            match self.mode {
                Mode::Recursive => {
                    st.dirs.insert(rel.to_string(), Known { stamp, id: None });
                }
                Mode::PerDir => {
                    let confirmed = match st.dirs.get_mut(rel) {
                        Some(known) if !force => {
                            known.stamp = stamp;
                            true
                        }
                        _ => false,
                    };
                    if confirmed || self.watch_dir(st, rel, stamp)? {
                        self.watch_git_info(st, rel, !confirmed)?;
                    }
                }
            }
            Ok(())
        });
    }

    /// Watches `<rel>/.git/info` if it is a directory, unless it is watched already (`again` watches it anyway);
    /// [`Mode::PerDir`] only.
    fn watch_git_info(&self, st: &mut DirState, rel: &str, again: bool) -> Result<(), String> {
        let info = git_info(rel);
        if (again || !st.dirs.contains_key(&info)) && self.abs(&info).is_dir() {
            let stamp = st.clock;
            self.watch_dir(st, &info, stamp)?;
        }
        Ok(())
    }

    /// A `.git` (or `.git/info`) appeared in the known directory `owner`, or went: watches the `.git/info` that is
    /// there now, instead of the one of an earlier `.git`.
    fn git_dir_changed(&self, owner: &str) {
        if self.mode != Mode::PerDir {
            return;
        }
        self.with_state(|st| {
            if !st.dirs.contains_key(owner) {
                return Ok(());
            }
            let info = git_info(owner);
            if st.dirs.contains_key(&info) {
                self.drop_dirs(st, &[info])?;
            }
            self.watch_git_info(st, owner, true)
        });
    }

    /// Has what the `.git` files lead to watched anew (see [`Infos::follow`]).
    fn git_changed(&self) {
        if !self.git_queued.swap(true, Ordering::AcqRel) {
            let _ = self.git_jobs.send(GitJob::Changed);
        }
    }

    /// Known directories came or went, one of which can be an `info` that a `.git` file leads to.
    fn dirs_changed(&self, st: &DirState) {
        if !st.git_files.is_empty() {
            self.git_changed();
        }
    }

    /// The `.git` of the known directory `rel` was followed, by a full walk or by the watcher; `file` is there if it is a
    /// file. What was met first during a walk stays: when the `info/exclude` changed since, that shows. When others have
    /// read another text meanwhile, the index is made of both, and another walk follows.
    fn meet_git(&self, st: &mut DirState, rel: &str, file: Option<GitFile>, by_walk: bool) {
        let stamp = st.clock;
        if let Some(met) = st.git_files.get_mut(rel).filter(|_| !by_walk) {
            // A walk was faster. The watcher thread goes on with what it has read itself.
            met.recalled = true;
            if Some(&met.file) != file.as_ref() {
                self.recalled_old.store(true, Ordering::Release);
            }
            return;
        }
        let before = st.git_files.get(rel);
        let same_walk = before.is_some_and(|met| met.stamp == stamp);
        let differs = before.map(|met| &met.file) != file.as_ref();
        if differs && before.is_some_and(|met| met.recalled || same_walk) {
            self.recalled_old.store(true, Ordering::Release);
        }
        if same_walk {
            return;
        }
        st.git_files_unchecked |= differs && file.is_some();
        let had = before.is_some();
        match file {
            Some(file) => drop(st.git_files.insert(rel.to_string(), MetGitFile { stamp, recalled: !by_walk, file })),
            None if had => drop(st.git_files.remove(rel)),
            None => return,
        }
        self.git_changed();
    }

    /// For the rules of the watcher thread, which must not hang with the disk that a `.git` file leads to. They can be
    /// outdated until a walk has confirmed them; [`Shared::meet_git`] notices.
    fn recall(self: &Arc<Self>) -> Recall {
        let shared = self.clone();
        Arc::new(move |rel: &str| {
            let mut st = lock(&shared.state);
            let met = st.git_files.get_mut(rel)?;
            met.recalled = true;
            Some(met.file.clone())
        })
    }

    /// The watcher thread asks for a full walk, because `rules` may be outdated. What it did before is not in the index
    /// of that walk; what it does with the old rules until the walk has read the new ones is. The walk serves what is
    /// `gone` too.
    fn ask_walk(&self, rules: &mut IgnoreRules, gone: &mut RulesGone) {
        gone.owners.clear();
        for met in lock(&self.state).git_files.values_mut() {
            met.recalled = false;
        }
        rules.clear();
        (self.sink)(Output::Rescan);
    }

    /// Whether the event at `rel` is about an `info/exclude` that a `.git` file leads to and that the watches of the
    /// project cover; `moved` when a path came or went, which can be a directory above it.
    fn is_exclude_of_git_file(&self, rel: &str, moved: bool) -> bool {
        lock(&self.infos_inside)
            .iter()
            .any(|info| rel.strip_prefix(info.as_str()) == Some("/exclude") || (moved && at_or_below(info, rel)))
    }

    /// Records what a full walk meets; see [`Shared::mark`] for `force`.
    fn visitor(self: &Arc<Self>, force: bool) -> Visitor {
        let (dirs, links) = (self.clone(), self.clone());
        Visitor {
            on_dir: Arc::new(move |rel: &str| dirs.mark(rel, force)),
            on_link: Arc::new(move |rel: &str| {
                links.meet_link(rel, None);
                links.met_by_walks.fetch_add(1, Ordering::Release);
            }),
            on_git: self.on_git(true),
            recall: None,
        }
    }

    /// Watches the `.git/info` of a directory whose rules are about to be read, in case it came after the directory was
    /// marked: a later change to its `exclude` makes an event then. Remembers what a `.git` file led to, and the directory
    /// when its `.git` is not complete; the thread that follows the `.git` files looks at those. `by_walk` is for a full
    /// walk.
    fn on_git(self: &Arc<Self>, by_walk: bool) -> OnGit {
        let shared = self.clone();
        Arc::new(move |rel: &str, state: GitState, file: Option<GitFile>| {
            shared.with_state(|st| {
                // Another directory is marked later, and its rules are read again by a walk after that.
                if !st.dirs.contains_key(rel) {
                    return Ok(());
                }
                let is_dir = file.is_none();
                shared.meet_git(st, rel, file, by_walk);
                if is_dir && shared.mode == Mode::PerDir { shared.watch_git_info(st, rel, false) } else { Ok(()) }
            });
            if state.is_complete() {
                return;
            }
            let mut unfinished = lock(&shared.unfinished);
            if unfinished.get(rel).is_none_or(|u| u.state != state) {
                let now = Instant::now();
                unfinished.insert(rel.to_string(), Unfinished { state, since: now, looked: now });
                let _ = shared.git_jobs.send(GitJob::Unfinished);
            }
        })
    }

    /// Looks at the incomplete `.git`s whose time has come, and returns whether one has changed.
    fn check_unfinished(&self, now: Instant) -> bool {
        let due: Vec<(String, GitState)> = {
            let unfinished = lock(&self.unfinished);
            unfinished.iter().filter(|(_, u)| u.due() <= now).map(|(rel, u)| (rel.clone(), u.state)).collect()
        };
        let mut changed = false;
        for (rel, before) in due {
            let state = walk::git_state(&self.abs(&rel));
            let mut unfinished = lock(&self.unfinished);
            let Some(u) = unfinished.get_mut(&rel).filter(|u| u.state == before) else { continue };
            if state == Some(before) {
                u.looked = Instant::now();
            } else {
                unfinished.remove(&rel);
                // One that is gone tells by itself.
                changed |= state.is_some();
            }
        }
        changed
    }

    fn is_known(&self, rel: &str) -> bool {
        lock(&self.state).dirs.contains_key(rel)
    }

    /// Forgets the directory `rel` and every directory below it, dropping their watches, unless the root was
    /// replaced since `backend` was the current one: `rel` is another directory then.
    fn forget(&self, rel: &str, backend: u64) {
        self.with_state(|st| {
            if self.backend_number() != backend {
                return Ok(());
            }
            let prefix = format!("{rel}/");
            let below = st.dirs.range(prefix.clone()..).map(|(k, _)| k).take_while(|k| k.starts_with(&prefix));
            let keys: Vec<String> =
                st.dirs.get_key_value(rel).map(|(k, _)| k).into_iter().chain(below).cloned().collect();
            let below = st.links.range(prefix.clone()..).map(|(k, _)| k).take_while(|k| k.starts_with(&prefix));
            for link in below.cloned().collect::<Vec<_>>() {
                st.links.remove(&link);
            }
            self.drop_dirs(st, &keys)?;
            st.git_files.retain(|dir, _| !at_or_below(dir, rel));
            Ok(())
        });
    }

    /// A walk or the watcher met the symbolic link `rel`, which is not excluded; returns its [`Link::meeting`]. A walk does
    /// not know its `place`, which stays what it was.
    fn meet_link(&self, rel: &str, place: Option<Place>) -> u64 {
        let mut meeting = 0;
        self.with_state(|st| {
            st.meetings += 1;
            meeting = st.meetings;
            let place = place.or(st.links.get(rel).map(|link| link.place)).unwrap_or(Place::Unsorted);
            st.links.insert(rel.to_string(), Link { stamp: st.clock, meeting, listed: None, place });
            if place == Place::Outside {
                self.leads_outside.store(true, Ordering::Relaxed);
            }
            Ok(())
        });
        meeting
    }

    /// Whether the symbolic link `rel` leads to a file, if it leads there through known directories only. Then there is
    /// an event when that changes. Reads the links on the way one by one instead of following them, so nothing outside,
    /// where the disk can be another one, is looked at.
    fn look_inside(&self, roots: &[PathBuf], rel: &str) -> Option<bool> {
        let is_file = |meta: std::io::Result<std::fs::Metadata>| Some(meta.is_ok_and(|m| m.is_file()));
        let mut path = rel.to_string();
        for _ in 0..LINK_CHAIN {
            let abs = self.abs(&path);
            let Ok(target) = std::fs::read_link(&abs) else { return is_file(std::fs::symlink_metadata(&abs)) };
            path = follow(roots, &path, &target, |dir| self.is_known(dir))?;
            if self.is_known(&path) {
                return Some(false);
            }
            match std::fs::symlink_metadata(self.abs(&path)) {
                Ok(meta) if meta.is_symlink() => {}
                meta => return is_file(meta),
            }
        }
        None
    }

    /// Finds out where every symbolic link leads, and looks at the targets of those that stay inside. What a link was
    /// before does not count: it can be another one by now, whose event has not come yet.
    fn check_links_inside(&self) -> Vec<Finding> {
        let roots = lock(&self.roots).clone();
        let links: Vec<_> =
            lock(&self.state).links.iter().map(|(rel, l)| (rel.clone(), l.meeting, l.listed, l.place)).collect();
        let (mut findings, mut sorted) = (Vec::new(), Vec::new());
        for (rel, meeting, listed, before) in links {
            let found = self.look_inside(&roots, &rel);
            let place = if found.is_some() { Place::Inside } else { Place::Outside };
            if place != before {
                sorted.push((rel.clone(), meeting, place));
            }
            if let Some(is_file) = found.filter(|_| listed != found) {
                findings.push(Finding { rel, meeting, is_file });
            }
        }
        self.with_state(|st| {
            for (rel, meeting, place) in sorted {
                if let Some(link) = st.links.get_mut(&rel).filter(|link| link.meeting == meeting) {
                    link.place = place;
                }
            }
            let outside = st.links.values().any(|link| link.place == Place::Outside);
            self.leads_outside.store(outside, Ordering::Relaxed);
            Ok(())
        });
        findings
    }

    /// Whether the watcher thread has to look at links after a walk.
    fn has_links(&self) -> bool {
        // Those of an earlier walk may be gone.
        self.leads_outside.load(Ordering::Relaxed) || !lock(&self.state).links.is_empty()
    }

    /// The symbolic links that lead outside, with their meeting and whether they are listed, which is not known while
    /// an earlier finding can still change it.
    fn links_outside(&self) -> Vec<(String, u64, Option<bool>)> {
        let settled = self.unsettled.load(Ordering::Acquire) == 0;
        let st = lock(&self.state);
        let outside = st.links.iter().filter(|(_, link)| link.place == Place::Outside);
        outside.map(|(rel, link)| (rel.clone(), link.meeting, link.listed.filter(|_| settled))).collect()
    }

    fn report(&self, finding: Finding) {
        self.unsettled.fetch_add(1, Ordering::Relaxed);
        lock(&self.findings).push(finding);
    }

    /// Returns the changes that follow from `findings`. Outdated ones are dropped: the link was met again since, or is
    /// gone, or, for findings from `outside`, the watcher thread looks at it itself by now. A link that `rules` exclude is
    /// forgotten: a new ignore rule can hide one that the walk applying the rule, still running, has not dropped yet.
    fn settle_links(&self, findings: Vec<Finding>, outside: bool, rules: &mut IgnoreRules) -> Vec<Change> {
        let mut changes = Vec::new();
        for Finding { rel, meeting, is_file } in findings {
            let is_link = std::fs::symlink_metadata(self.abs(&rel)).is_ok_and(|m| m.is_symlink());
            let forget = !is_link || (is_file && rules.is_ignored(&rel, false));
            self.with_state(|st| {
                let current = |link: &Link| link.meeting == meeting && (link.place == Place::Outside) == outside;
                let Some(link) = st.links.get_mut(&rel).filter(|link| current(link)) else { return Ok(()) };
                link.listed = Some(is_file);
                // What became of a path that is no link any more, its own events tell.
                if forget {
                    st.links.remove(&rel);
                } else {
                    changes.push(if is_file { Change::Add(rel) } else { Change::Remove(rel) });
                }
                Ok(())
            });
        }
        changes
    }

    /// Drops the directories not confirmed since the clock value `stamp` (the root and the `.git/info` entries
    /// of kept directories stay), and the symbolic links not met since.
    fn prune(&self, stamp: u64) {
        self.with_state(|st| {
            st.links.retain(|_, link| link.stamp >= stamp);
            // A `.git/info` entry lives and dies with the directory holding `.git`.
            let stale = |k: &str| {
                let owner = if k == ".git/info" { Some("") } else { k.strip_suffix("/.git/info") };
                !k.is_empty() && st.dirs.get(owner.unwrap_or(k)).is_none_or(|k| k.stamp < stamp)
            };
            let keys: Vec<String> = st.dirs.keys().filter(|k| stale(k)).cloned().collect();
            self.dirs_changed(st);
            self.drop_dirs(st, &keys)?;
            let DirState { git_files, dirs, .. } = st;
            git_files.retain(|dir, met| met.stamp >= stamp && dirs.contains_key(dir));
            Ok(())
        });
    }

    /// Stops watching for good and reports `message` once.
    fn fail(&self, message: String) {
        {
            let mut st = lock(&self.state);
            if st.failed {
                return;
            }
            st.failed = true;
            st.dirs.clear();
            st.ids.clear();
            st.links.clear();
            st.git_files.clear();
        }
        self.active.store(false, Ordering::Relaxed);
        self.git_changed();
        drop(lock(&self.backend).take());
        if !self.closed.load(Ordering::Relaxed) {
            (self.sink)(Output::Failed(message));
        }
    }
}

/// Messages to the watcher thread.
enum Msg {
    Events(DebounceEventResult),
    /// Paths a raw backend event reported removed or renamed away (see "Swallowed events" in the module docs).
    Removed {
        /// The number of the backend that reported them.
        backend: u64,
        paths: Vec<PathBuf>,
    },
    /// A full walk that began at this clock value finished and its index became current.
    Prune(u64),
    /// What a `.git` or a `.git` file leads to has changed, so other rules apply.
    Rules,
    /// There are [`Shared::findings`], perhaps the last ones of a look.
    Findings(Option<LookEnd>),
    /// The service dropped the watcher.
    Closed,
}

/// The service's handle on the watcher of one project; dropping it stops watching. Nothing here waits for the disk, or
/// for a lock that is held meanwhile (but for [`LOOK_WAIT`]): that is left to a walk's thread ([`Preparation`]) and to
/// the watcher's.
pub struct Watcher {
    debouncer: Option<Debouncer<SharedWatcher, NoCache>>,
    tx: Sender<Msg>,
    /// Where each backend passes its events on to.
    slot: Slot,
    shared: Arc<Shared>,
    looks: Mutex<Looks>,
    link_looks: Mutex<LinkLooks>,
}

/// Returned by [`Preparation::begin_walk`], passed back to [`Watcher::walk_done`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkStamp {
    /// The clock value when the walk began.
    clock: u64,
    /// The lost-events count when the walk began.
    lost: u64,
}

/// What a full walk does for the watcher before it lists anything, on its own thread, since each step can hang.
pub struct Preparation {
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    slot: Slot,
    /// The number of the backend of the root that is walked. When another one is current, the root was replaced and
    /// this walk abandoned; the next one prepares anew.
    backend: u64,
}

/// Handed to a full walk: records the directories and symbolic links it meets.
pub struct DirTracker {
    shared: Arc<Shared>,
    force: bool,
}

impl DirTracker {
    /// The visitor for [`walk::walk_dirs`].
    pub fn visitor(self) -> Visitor {
        let DirTracker { shared, force } = self;
        shared.visitor(force)
    }
}

impl Watcher {
    /// Creates the backend for watching `config.root` and starts the watcher thread; the first walk watches the root
    /// ([`Preparation::watch_root`]). Outputs go to `sink`, from the watcher thread and from walk threads.
    pub fn start(config: Arc<WalkConfig>, sink: Sink) -> Result<Watcher, String> {
        #[cfg(test)]
        if hook::setup_fails(&config.root) {
            return Err("simulated watcher set-up failure".to_string());
        }
        let mode = mode_for(&config.root);
        let (tx, rx) = channel();
        // The backend is created before the debouncer, whose thread runs from its construction: when the backend
        // cannot be created (inotify instance limit, too many open files), no thread has been started yet.
        let slot: Slot = Arc::default();
        let backend: Backend = Arc::new(Mutex::new(Some(
            create_backend(&config.root, 0, tx.clone(), slot.clone())
                .map_err(|e| format!("cannot start the file watcher: {}", describe(&e)))?,
        )));
        #[cfg(test)]
        hook::debouncer_started(&config.root);
        let handler_tx = tx.clone();
        let handler = move |result: DebounceEventResult| {
            let _ = handler_tx.send(Msg::Events(result));
        };
        PREPARED.with(|p| *p.borrow_mut() = Some((backend.clone(), slot.clone())));
        let debouncer = new_debouncer_opt::<_, SharedWatcher, NoCache>(
            DEBOUNCE,
            None,
            handler,
            NoCache::new(),
            notify::Config::default(),
        );
        // Not consumed if the debouncer failed before creating its watcher.
        PREPARED.with(|p| p.borrow_mut().take());
        let debouncer = debouncer.map_err(|e| format!("cannot start the file watcher: {}", describe(&e)))?;

        let (jobs, asked) = channel();
        let (git_jobs, git_asked) = channel();
        let shared = Arc::new(Shared {
            root: config.root.clone(),
            roots: Mutex::new(vec![config.root.clone()]),
            mode,
            backend,
            root_watch: Mutex::new(RootWatch { backend: 0, state: RootState::Missing, place: None, pending: true }),
            state: Mutex::new(DirState::default()),
            ignore_files: Mutex::new(config.ignore_files),
            unfinished: Mutex::default(),
            git_jobs,
            git_queued: AtomicBool::new(false),
            infos_inside: Mutex::default(),
            recalled_old: AtomicBool::new(false),
            jobs,
            change_queued: AtomicBool::new(false),
            new_links: Mutex::default(),
            leads_outside: AtomicBool::new(false),
            findings: Mutex::default(),
            unsettled: AtomicUsize::new(0),
            look_took: AtomicU64::new(0),
            met_by_walks: AtomicU64::new(0),
            looked_after: AtomicU64::new(0),
            link_changes: AtomicU64::new(0),
            active: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            lost: AtomicU64::new(0),
            rewatched: AtomicU64::new(0),
            walks: AtomicU64::new(0),
            sink,
        });
        let looks = Looks::start(config.root.clone()).map_err(|e| format!("cannot start the root's thread: {e}"))?;
        #[cfg(test)]
        hook::register(&config.root, &shared);

        let (thread_shared, thread_tx) = (shared.clone(), tx.clone());
        let (answer, answers) = channel();
        std::thread::Builder::new()
            .name("quarry-links".to_string())
            .spawn(move || look_outside(&thread_shared, &asked, &thread_tx, &answer))
            .map_err(|e| format!("cannot start the thread for links: {e}"))?;
        let (thread_shared, thread_tx) = (shared.clone(), tx.clone());
        std::thread::Builder::new()
            .name("quarry-git".to_string())
            .spawn(move || follow_git_files(&thread_shared, &git_asked, &thread_tx))
            .map_err(|e| {
                let _ = shared.jobs.send(Job::Closed);
                format!("cannot start the thread for git directories: {e}")
            })?;
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("quarry-watch".to_string())
            .spawn(move || run(thread_shared, config, rx))
            .map_err(|e| {
                let _ = shared.jobs.send(Job::Closed);
                let _ = shared.git_jobs.send(GitJob::Closed);
                format!("cannot start the watcher thread: {e}")
            })?;
        let link_looks = Mutex::new(LinkLooks { answers, asked: None, slow: false, seen: 0 });
        Ok(Watcher { debouncer: Some(debouncer), tx, slot, shared, looks: Mutex::new(looks), link_looks })
    }

    /// Watching the root: not failed, the root was neither missing nor lost when last looked at, and its first walk has
    /// begun.
    pub fn is_watching(&self) -> bool {
        let root = lock(&self.shared.root_watch);
        self.shared.is_active() && !root.pending && matches!(root.state, RootState::Watched(_))
    }

    /// Whether the first walk of the root has not begun, so that nothing is watched and no event handled.
    pub fn is_pending(&self) -> bool {
        lock(&self.shared.root_watch).pending
    }

    /// The number that current changes carry (see [`Output::Changes`]).
    pub fn backend(&self) -> u64 {
        self.shared.backend_number()
    }

    /// Whether the root's path leads to another directory than the watched one: the root was removed or renamed,
    /// alone or with a directory above it (of which there is no event), or it appeared. Costs one `stat`; false
    /// while its answer is overdue or an error (see [`Looks`]), and until the first walk of the root begins, unless
    /// the root is lost by then.
    pub fn root_changed(&self) -> bool {
        if !self.shared.is_active() {
            return false;
        }
        let (backend, state, pending) = {
            let root = lock(&self.shared.root_watch);
            (root.backend, root.state, root.pending)
        };
        let differs = |found| match (state, found) {
            (_, Found::Unknown) => false,
            (RootState::Watched(id), found) => found != Found::Dir(id),
            (_, found) => found != Found::NoDir,
        };
        state == RootState::Lost || (!pending && lock(&self.looks).any(backend, differs))
    }

    /// Has the links that lead outside looked at, for a request; [`Watcher::links_changed`] waits for the result. Nothing
    /// happens without such links, until the first walk of the root begins, or while an earlier look has not ended.
    pub fn ask_links(&self) {
        let shared = &self.shared;
        if !shared.leads_outside.load(Ordering::Relaxed) || !shared.is_active() || self.is_pending() {
            return;
        }
        let mut looks = lock(&self.link_looks);
        if let Some(asked) = looks.asked {
            let Ok(answer) = looks.answers.try_recv() else {
                // It may hang at a link, but what it found before that counts.
                if !lock(&shared.findings).is_empty() {
                    let _ = self.tx.send(Msg::Findings(None));
                }
                return;
            };
            looks.answered(asked, answer);
        }
        looks.asked = shared.jobs.send(Job::Asked).is_ok().then(Instant::now);
    }

    /// Waits until the look that was asked for has ended, but not longer than `deadline`, and not at all when it is
    /// known to take long or is the first one after a walk, which has just looked at all targets itself. Returns whether
    /// looks changed something since the last call; the changes were sent before.
    pub fn links_changed(&self, deadline: Instant) -> bool {
        let mut looks = lock(&self.link_looks);
        let shared = &self.shared;
        if let Some(asked) = looks.asked {
            let quick = shared.look_took.load(Ordering::Relaxed) <= LINK_QUICK.as_micros() as u64
                && shared.looked_after.load(Ordering::Acquire) == shared.met_by_walks.load(Ordering::Acquire);
            let wait = if quick && !looks.slow { deadline } else { asked };
            match looks.answers.recv_timeout(wait.saturating_duration_since(Instant::now())) {
                Ok(answer) => looks.answered(asked, answer),
                Err(_) => looks.slow |= quick,
            }
        }
        let changes = shared.link_changes.load(Ordering::Acquire);
        std::mem::replace(&mut looks.seen, changes) != changes
    }

    /// Starts over with the directory that is at the root's path when the next walk begins, which watches it
    /// ([`Preparation::watch_root`]). From now on nothing is watched, and what comes from the old root is dropped.
    pub fn renew(&self) {
        let mut root = lock(&self.shared.root_watch);
        *root = RootWatch { backend: root.backend + 1, state: RootState::Missing, place: None, pending: true };
    }

    /// For the full walk that starts now.
    pub fn preparation(&self) -> Preparation {
        Preparation {
            shared: self.shared.clone(),
            tx: self.tx.clone(),
            slot: self.slot.clone(),
            backend: self.backend(),
        }
    }

    /// Has full walks re-add the watch of every directory they visit, until one that began after this call has
    /// finished and its index became current.
    pub fn distrust(&self) {
        self.shared.lost.fetch_add(1, Ordering::Relaxed);
    }

    /// Called when the full walk begun with `stamp` finished and its index became current: drops the
    /// directories (and watches) it did not see, unless the watcher added them since. What made watches doubtful
    /// before the walk began no longer forces later walks to re-add them.
    pub fn walk_done(&self, stamp: WalkStamp) {
        self.shared.rewatched.fetch_max(stamp.lost, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Prune(stamp.clock));
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
        self.shared.active.store(false, Ordering::Relaxed);
        // The watcher thread drops the backend, whose lock can be held for as long as the disk hangs.
        let _ = self.tx.send(Msg::Closed);
        let _ = self.shared.jobs.send(Job::Closed);
        let _ = self.shared.git_jobs.send(GitJob::Closed);
        // Tells the debouncer thread to stop.
        drop(self.debouncer.take());
    }
}

impl Preparation {
    /// Watches the root if this is the first walk of it. When the root was replaced, every watch is dropped before
    /// that. Without a directory at the path nothing is watched until [`Watcher::root_changed`] finds one. A failure
    /// ends the watching.
    pub fn watch_root(&self) {
        let shared = &self.shared;
        let result = {
            let mut st = lock(&shared.state);
            if st.failed || shared.closed.load(Ordering::Relaxed) || !shared.is_pending(self.backend) {
                return;
            }
            self.set_up(&mut st)
        };
        if let Err(message) = result
            && shared.is_pending(self.backend)
        {
            shared.fail(message);
        }
    }

    fn set_up(&self, st: &mut DirState) -> Result<(), String> {
        let shared = &self.shared;
        #[cfg(test)]
        hook::at(&shared.root, hook::Point::SetUp);
        if st.backend != self.backend {
            st.dirs.clear();
            st.ids.clear();
            st.links.clear();
            st.git_files.clear();
            shared.recalled_old.store(false, Ordering::Relaxed);
            shared.git_changed();
            lock(&shared.unfinished).clear();
            lock(&self.slot).backend = self.backend;
            // A new backend instead of removing each watch: nothing of the old tree can be left over in it.
            drop(lock(&shared.backend).take());
            #[cfg(test)]
            hook::at(&shared.root, hook::Point::NewRoot);
            if dir_id(&shared.root).is_none() {
                return Ok(());
            }
            *lock(&shared.backend) = Some(self.new_backend()?);
            st.backend = self.backend;
        }
        shared.watch_root(st, self.backend)
    }

    /// The old backend's thread closes its inotify instance some time after the drop, and until then the new one can be
    /// one too many for the limit.
    fn new_backend(&self) -> Result<RecommendedWatcher, String> {
        let mut tries = 0;
        loop {
            tries += 1;
            match create_backend(&self.shared.root, self.backend, self.tx.clone(), self.slot.clone()) {
                Ok(backend) => return Ok(backend),
                Err(_) if tries < RENEW_TRIES => std::thread::sleep(RENEW_PAUSE),
                Err(e) => return Err(format!("cannot start the file watcher: {}", describe(&e))),
            }
        }
    }

    /// Begins the walk, which is to use `ignore_files`; returns its directory tracker and the stamp to pass to
    /// [`Watcher::walk_done`]. If watches became doubtful ([`Watcher::distrust`]) since the last full walk that
    /// re-added its watches began and that walk's index became current, this walk re-adds the watch of every
    /// directory it visits.
    pub fn begin_walk(&self, ignore_files: IgnoreFiles) -> (DirTracker, WalkStamp) {
        let shared = &self.shared;
        #[cfg(test)]
        hook::at(&shared.root, hook::Point::Begin);
        let lost = shared.lost.load(Ordering::Relaxed);
        let force = lost > shared.rewatched.load(Ordering::Relaxed);
        let clock = {
            let mut st = lock(&shared.state);
            st.clock += 1;
            st.clock
        };
        // The walk does not report the root.
        if shared.is_known("") {
            shared.mark("", force);
        }
        *lock(&shared.ignore_files) = ignore_files;
        shared.walks.fetch_add(1, Ordering::Release);
        // At last: whoever sees that the root is settled must not use rules cached before.
        let mut root = lock(&shared.root_watch);
        if root.backend == self.backend {
            root.pending = false;
        }
        (DirTracker { shared: shared.clone(), force }, WalkStamp { clock, lost })
    }
}

/// When to look at symbolic links, or to follow the `.git` files.
#[derive(Default)]
struct LinkTimer {
    due: Option<Instant>,
    /// Not before this.
    rested: Option<Instant>,
    /// When the last look ended.
    ended: Option<Instant>,
}

impl LinkTimer {
    /// Something changed that may have touched a target.
    fn changed(&mut self, now: Instant) {
        let due = now + LINK_DELAY;
        self.due.get_or_insert(self.rested.map_or(due, |rested| due.max(rested)));
    }

    /// To look as soon as possible, but not less than `pause` after the last look.
    fn asked(&mut self, now: Instant, pause: Duration) {
        let due = [self.rested, self.ended.map(|ended| ended + pause)].into_iter().flatten().fold(now, Instant::max);
        self.due = Some(self.due.map_or(due, |earlier| earlier.min(due)));
    }

    /// Whether to look now, which serves everything that has happened so far.
    fn is_due(&mut self, now: Instant) -> bool {
        self.due.take_if(|due| *due <= now).is_some()
    }

    fn looked(&mut self, begin: Instant, end: Instant) {
        self.rested = Some(end + (end - begin) * LINK_REST);
        self.ended = Some(end);
    }
}

/// The thread that looks at the targets of the links that lead outside, where the disk can hang: one link after another,
/// when the watcher thread or a request asks for it. The watcher thread makes the changes of what it finds.
fn look_outside(shared: &Shared, jobs: &Receiver<Job>, tx: &Sender<Msg>, answer: &Sender<Instant>) {
    let mut timer = LinkTimer::default();
    // Links that took long the last time are looked at last, so that the others need not wait for them again.
    let mut slow = HashSet::new();
    // Returns whether there are findings, and the time that the disk answered in.
    let mut look = |links: Vec<(String, u64, Option<bool>)>| {
        #[cfg(test)]
        hook::links_rest(&shared.root, None, None);
        let (mut any, mut busy) = (false, Duration::ZERO);
        let (last, first): (Vec<_>, Vec<_>) = links.into_iter().partition(|(rel, ..)| slow.contains(rel));
        for (rel, meeting, listed) in first.into_iter().chain(last) {
            if shared.closed.load(Ordering::Relaxed) {
                break;
            }
            let begin = Instant::now();
            let abs = shared.abs(&rel);
            #[cfg(test)]
            hook::look_at_link(&abs);
            let is_file = std::fs::metadata(&abs).is_ok_and(|m| m.is_file());
            let took = begin.elapsed();
            if took > LOOK_WAIT {
                slow.insert(rel.clone());
            } else {
                busy += took;
                slow.remove(&rel);
            }
            if listed != Some(is_file) {
                shared.report(Finding { rel, meeting, is_file });
                any = true;
            }
        }
        (any, busy)
    };
    let mut asked = false;
    loop {
        let begin = Instant::now();
        // Not while a root is not walked yet; a job follows the walk.
        if timer.is_due(begin) && shared.settled_backend().is_some() {
            #[cfg(test)]
            hook::look_at_links(&shared.root);
            let met = shared.met_by_walks.load(Ordering::Acquire);
            let (any, busy) = look(shared.links_outside());
            let end = Instant::now();
            timer.looked(end - busy, end);
            shared.look_took.store((end - begin).as_micros() as u64, Ordering::Relaxed);
            let end = LookEnd { met, answer: std::mem::take(&mut asked).then(|| answer.clone()) };
            if any {
                let _ = tx.send(Msg::Findings(Some(end)));
            } else {
                end.tell(shared);
            }
        } else if std::mem::take(&mut asked) {
            // Too early.
            let _ = answer.send(Instant::now());
        }
        #[cfg(test)]
        hook::links_rest(
            &shared.root,
            timer.due.is_none().then(|| timer.ended.map(|ended| ended + LINK_PAUSE)),
            timer.rested,
        );
        let job = match timer.due {
            None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(due) => jobs.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        match job {
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) | Ok(Job::Closed) => break,
            Ok(Job::Changed) => {
                #[cfg(test)]
                hook::links_changed(&shared.root);
                // Before the look, so that a later change asks for another one.
                shared.change_queued.store(false, Ordering::Release);
                timer.asked(Instant::now(), Duration::ZERO);
            }
            Ok(Job::Asked) => {
                timer.asked(Instant::now(), LINK_PAUSE);
                asked = true;
            }
            Ok(Job::New) => {
                let links = std::mem::take(&mut *lock(&shared.new_links));
                if look(links.into_iter().map(|(rel, meeting)| (rel, meeting, None)).collect()).0 {
                    let _ = tx.send(Msg::Findings(None));
                }
            }
        }
    }
}

/// An `info` directory that a `.git` file leads to, or several do.
struct Info {
    /// Canonical, so that it is the path in the events everywhere.
    path: PathBuf,
    id: DirId,
}

impl Info {
    fn is_same_dir(&self, other: &Info) -> bool {
        // Elsewhere the identity is only a time.
        self.id == other.id && (cfg!(unix) || self.path == other.path)
    }

    /// Whether the watch of one serves the other. The path counts too: events carry that of the watch, and FSEvents
    /// watches a path.
    fn is_same_watch(&self, other: &Info) -> bool {
        self.id == other.id && self.path == other.path
    }
}

/// The watches of the `info` directories that `.git` files lead to and that the watches of the project do not cover. They
/// have a backend of their own, there only while it is needed: the thread of a backend hangs with the disk when it adds a
/// watch, and handles no event then; and in one backend, two paths of a directory would share a watch.
struct Infos<'a> {
    shared: &'a Shared,
    backend: Option<RecommendedWatcher>,
    watched: Vec<Info>,
    /// A watch was removed since the others were compared with the rules. FSEvents starts again for that, and an event in
    /// between is lost.
    interrupted: bool,
    /// When an `exclude` that was edited is likely to be complete. A walk follows then.
    edited: Option<Instant>,
}

impl Infos<'_> {
    fn new_backend(&self) -> Result<RecommendedWatcher, String> {
        #[cfg(test)]
        if hook::backend_fails(&self.shared.root) {
            return Err("cannot start the file watcher: simulated backend failure".to_string());
        }
        let jobs = self.shared.git_jobs.clone();
        #[cfg(test)]
        let root = self.shared.root.clone();
        let handler = move |result: notify::Result<notify::Event>| {
            #[cfg(test)]
            hook::reported(&root, "infos", &result);
            #[cfg(test)]
            if hook::git_events_muted(&root) {
                return;
            }
            // Not when somebody reads there, which every walk does.
            if result.as_ref().map_or(true, |e| e.need_rescan() || is_structural(e) || is_content(e)) {
                let _ = jobs.send(GitJob::Event(result));
            }
        };
        RecommendedWatcher::new(handler, notify::Config::default())
            .map_err(|e| format!("cannot start the file watcher: {}", describe(&e)))
    }

    fn unwatch(&mut self, gone: impl Fn(&Info) -> bool) {
        let before = self.watched.len();
        let backend = &mut self.backend;
        self.watched.retain(|info| {
            let keep = !gone(info);
            if !keep && let Some(watcher) = backend {
                // Fails harmlessly when the directory was removed.
                let _ = watcher.unwatch(&info.path);
            }
            keep
        });
        self.interrupted |= self.watched.len() < before;
    }

    /// Watches `info`; `Ok(false)` if there is none any more. One that cannot be watched is left alone.
    fn watch(&mut self, info: Info) -> Result<bool, String> {
        if self.backend.is_none() {
            self.backend = Some(self.new_backend()?);
        }
        let Some(watcher) = &mut self.backend else { return Ok(true) };
        #[cfg(test)]
        let result = hook::watch_limit(&self.shared.root)
            .map_or_else(|| watcher.watch(&info.path, RecursiveMode::NonRecursive), Err);
        #[cfg(not(test))]
        let result = watcher.watch(&info.path, RecursiveMode::NonRecursive);
        match result {
            Ok(()) => {
                #[cfg(test)]
                hook::note(&self.shared.root, format!("infos: watch added: {:?}", info.path));
                // It may have been replaced since it was looked at; if it is after this, there is an event.
                let id = dir_id(&info.path).unwrap_or(info.id);
                self.watched.push(Info { id, ..info });
                Ok(true)
            }
            Err(e) if watch_error_is_fatal(&e) => {
                Err(format!("cannot watch {}: {}", info.path.display(), describe(&e)))
            }
            Err(e) => Ok(!is_not_found(&e)),
        }
    }

    /// Follows the `.git` files that were met to their `info` directories, and watches these, each once, and no others.
    /// Returns whether the rules may be outdated: an `info` is gone, or an `exclude` changed before it was watched. That is
    /// compared when the watches are others than before, and when the records are: a walk can record late what it read before
    /// the watch was added. An error ends all watching.
    fn follow(&mut self) -> Result<bool, String> {
        let shared = self.shared;
        let infos: BTreeSet<PathBuf> =
            lock(&shared.state).git_files.values().filter_map(|met| met.file.info()).map(Path::to_path_buf).collect();
        #[cfg(test)]
        if !infos.is_empty() {
            hook::at(&shared.root, hook::Point::GitInfo);
        }
        let mut found: Vec<(PathBuf, Info)> = Vec::new();
        let (mut gone, mut unknown) = (Vec::new(), false);
        for path in infos {
            use std::io::ErrorKind::{NotADirectory, NotFound};
            match path.canonicalize().map(|canonical| (look_at(&canonical), canonical)) {
                Ok((Found::Dir(id), canonical)) => {
                    let info = Info { path: canonical, id };
                    if !found.iter().any(|(_, other)| other.is_same_dir(&info)) {
                        found.push((path, info));
                    }
                }
                Ok((Found::NoDir, _)) => gone.push(path),
                Err(e) if matches!(e.kind(), NotFound | NotADirectory) => gone.push(path),
                Ok((Found::Unknown, _)) | Err(_) => unknown = true,
            }
        }
        let mut changed = self.leave_covered(&mut found);
        // All of them at first: another directory can be at the path of a watch now, and the directory of a watch at another
        // path, for which inotify has one watch only. When a look failed, the others may be those that are not known.
        self.unwatch(|old| {
            let found = || found.iter().map(|(_, info)| info);
            let replaced = || found().any(|info| info.path == old.path || info.is_same_dir(old));
            !found().any(|info| info.is_same_watch(old)) && (!unknown || replaced())
        });
        for (path, info) in found {
            if self.watched.iter().any(|old| old.is_same_watch(&info)) {
                continue;
            }
            match self.watch(info)? {
                true => changed = true,
                false => gone.push(path),
            }
        }
        if self.watched.is_empty() {
            self.backend = None;
        }
        changed |= std::mem::take(&mut self.interrupted) && !self.watched.is_empty();
        #[cfg(test)]
        hook::infos_watched(&shared.root, self.watched.iter().map(|info| info.path.clone()).collect());
        // An edit that is known has a walk follow anyway; what that records is compared if it is another text.
        changed |= self.edited.is_none() && lock(&shared.state).git_files_unchecked;
        Ok(self.lose(&gone) | (changed && self.any_outdated()))
    }

    /// Takes those away from `found` that the watches of the project cover, and returns whether these are others than
    /// before.
    fn leave_covered(&self, found: &mut Vec<(PathBuf, Info)>) -> bool {
        let shared = self.shared;
        let roots = lock(&shared.roots).clone();
        let mut inside = BTreeSet::new();
        let st = lock(&shared.state);
        found.retain(|(_, info)| {
            let rel = match shared.mode {
                Mode::PerDir => {
                    st.ids.get(&info.id).filter(|rel| st.dirs.get(*rel).is_some_and(|k| k.id == Some(info.id))).cloned()
                }
                Mode::Recursive => relative(&roots, &info.path),
            };
            rel.map(|rel| inside.insert(rel)).is_none()
        });
        drop(st);
        let mut before = lock(&shared.infos_inside);
        let differs = *before != inside;
        *before = inside;
        differs
    }

    /// Records that the `info` directories `gone` are not there; returns whether that is news. The next walk meets the
    /// `.git` files without one, and then they are looked at until it is there again.
    fn lose(&self, gone: &[PathBuf]) -> bool {
        let mut st = lock(&self.shared.state);
        let files = st.git_files.values_mut().map(|met| &mut met.file);
        files
            .filter(|file| file.info().is_some_and(|info| gone.iter().any(|path| path == info)))
            .map(GitFile::lose_info)
            .count()
            > 0
    }

    /// Whether an `exclude` is another one than the rules are made of. An event would tell that, but not of a change before
    /// the watch was added.
    fn any_outdated(&self) -> bool {
        let files: Vec<GitFile> = {
            let mut st = lock(&self.shared.state);
            st.git_files_unchecked = false;
            st.git_files.values().map(|met| met.file.clone()).collect()
        };
        files.iter().any(GitFile::is_outdated)
    }

    /// Handles an event of the backend: returns whether an `exclude` has changed, and whether to follow the `.git` files
    /// again, because a watched directory is not what it was.
    fn handle(&mut self, event: &notify::Event) -> (bool, bool) {
        if event.need_rescan() {
            // Watched again, they are compared with the rules.
            self.unwatch(|_| true);
            return (false, true);
        }
        let is_exclude = |path: &PathBuf| {
            path.file_name().is_some_and(|name| name == "exclude")
                && self.watched.iter().any(|info| path.parent() == Some(&info.path))
        };
        let edited = event.paths.iter().any(is_exclude);
        let moved = is_structural(event) && !matches!(event.kind, EventKind::Create(_));
        let before = self.watched.len();
        self.unwatch(|info| moved && event.paths.contains(&info.path));
        (edited, self.watched.len() < before)
    }
}

/// The thread that follows the `.git` files of linked worktrees and submodules to the `info/exclude` that applies, where the
/// disk can hang, and that looks at the incomplete `.git`s. It tells the watcher thread when other rules apply.
fn follow_git_files(shared: &Shared, jobs: &Receiver<GitJob>, tx: &Sender<Msg>) {
    let mut infos = Infos { shared, backend: None, watched: Vec::new(), interrupted: false, edited: None };
    let mut timer = LinkTimer::default();
    loop {
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
        let begin = Instant::now();
        let mut outdated = infos.edited.take_if(|due| *due <= begin).is_some();
        if timer.is_due(begin) {
            // Before the look, so that a later change asks for another one.
            shared.git_queued.swap(false, Ordering::AcqRel);
            match infos.follow() {
                Ok(changed) => outdated |= changed,
                Err(message) => shared.fail(message),
            }
            let end = Instant::now();
            // A disk that did not answer for long is no reason to rest for longer.
            timer.looked(end - (end - begin).min(LOOK_WAIT), end);
        }
        let mut due = timer.due.into_iter().chain(infos.edited).min();
        // Not while a root is not walked yet: those known are of the one before it. A message follows from the walk.
        if shared.settled_backend().is_some() && shared.is_active() {
            outdated |= shared.check_unfinished(begin);
            due = lock(&shared.unfinished).values().map(Unfinished::due).chain(due).min();
        }
        if outdated {
            let _ = tx.send(Msg::Rules);
        }
        let job = match due {
            None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(due) => jobs.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        match job {
            Err(RecvTimeoutError::Timeout) | Ok(GitJob::Unfinished) => {}
            Err(RecvTimeoutError::Disconnected) | Ok(GitJob::Closed) => break,
            Ok(GitJob::Changed) => timer.changed(Instant::now()),
            Ok(GitJob::Event(Ok(event))) => {
                let (exclude, moved) = infos.handle(&event);
                if exclude {
                    infos.edited.get_or_insert(Instant::now() + DEBOUNCE);
                }
                if moved {
                    timer.changed(Instant::now());
                }
            }
            Ok(GitJob::Event(Err(error))) => {
                if let Some(message) = fatal_errors(&[error]) {
                    shared.fail(message);
                }
            }
        }
    }
}

/// Ignore files and `.git`s that raw events reported as gone. The debouncer tells that too, but not of one that was there
/// for less than its window, and a walk may have read that one.
#[derive(Default)]
struct RulesGone {
    /// The number of the backend that reported them.
    backend: u64,
    /// The directories whose rules they were (root-relative), and until when to wait for the debouncer.
    owners: BTreeMap<String, Instant>,
}

impl RulesGone {
    fn add(&mut self, backend: u64, owner: &str, now: Instant) {
        if self.backend != backend {
            *self = RulesGone { backend, ..RulesGone::default() };
        }
        // Not later when it goes again.
        self.owners.entry(owner.to_string()).or_insert(now + RULES_GONE_WAIT);
    }

    fn due(&self) -> Option<Instant> {
        self.owners.values().min().copied()
    }

    /// Takes the directories out whose time has come.
    fn take(&mut self, now: Instant) -> Vec<String> {
        let due: Vec<String> = self.owners.iter().filter(|(_, due)| **due <= now).map(|(dir, _)| dir.clone()).collect();
        self.owners.retain(|_, due| *due > now);
        due
    }
}

/// The watcher thread.
fn run(shared: Arc<Shared>, config: Arc<WalkConfig>, rx: Receiver<Msg>) {
    let mut rules = IgnoreRules::new(&config).telling(Some(shared.on_git(false))).recalling(Some(shared.recall()));
    // The rule cache is cleared at every full walk, and the walk says which ignore files apply. The first one may have
    // begun already.
    let mut walks = 0;
    let mut refresh_rules = |rules: &mut IgnoreRules| {
        let now = shared.walks.load(Ordering::Acquire);
        if now != walks {
            rules.use_ignore_files(*lock(&shared.ignore_files));
            walks = now;
        }
    };
    // A message taken from the channel while collecting removals, handled next.
    let mut next: Option<Msg> = None;
    let mut links = LinkTimer::default();
    let mut gone = RulesGone::default();
    loop {
        let begin = Instant::now();
        #[cfg(test)]
        hook::turn(&shared.root);
        // When to look again without a message. Not while a root is not walked yet: the links known are those of the one
        // before it. A message follows the walk.
        let mut due = None;
        if let Some(backend) = shared.settled_backend().filter(|_| shared.is_active()) {
            if links.is_due(begin) {
                refresh_rules(&mut rules);
                let findings = shared.check_links_inside();
                // Without the changes: the first ones after a walk read the ignore files again, which is no reason to
                // look at the links less often.
                links.looked(begin, Instant::now());
                let changes = shared.settle_links(findings, false, &mut rules);
                if shared.leads_outside.load(Ordering::Relaxed) {
                    #[cfg(test)]
                    hook::links_rest(&shared.root, None, None);
                    if !shared.change_queued.swap(true, Ordering::AcqRel) {
                        let _ = shared.jobs.send(Job::Changed);
                    }
                }
                if !changes.is_empty() && shared.is_active() {
                    (shared.sink)(Output::Changes { backend, changes });
                }
            }
            if gone.due().is_some_and(|due| due <= begin) {
                // What the debouncer told is handled first, however late.
                next = next.or_else(|| rx.try_recv().ok());
                if next.is_none() && gone.take(begin).iter().any(|owner| shared.is_known(owner)) {
                    shared.ask_walk(&mut rules, &mut gone);
                }
            }
            due = links.due.into_iter().chain(gone.due()).min();
        }
        #[cfg(test)]
        hook::links_due(&shared.root, links.due.is_some());
        let received = match (next.take(), due) {
            (Some(msg), _) => Ok(msg),
            (None, None) => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            (None, Some(due)) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        let msg = match received {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
        // Read before anything is compared with the disk.
        let settled = shared.settled_backend();
        let disk_fs =
            |rules, backend| DiskFs { shared: &shared, config: &config, rules, backend, links: RefCell::default() };
        match msg {
            Msg::Closed => break,
            Msg::Prune(stamp) => {
                shared.prune(stamp);
                // The walk met links, and directories that are not known any more can be on the way of others.
                if shared.has_links() {
                    links.changed(Instant::now());
                }
                // What was handled with the old rules during the walk is in the index now.
                if shared.recalled_old.swap(false, Ordering::AcqRel) && settled.is_some() && shared.is_active() {
                    shared.ask_walk(&mut rules, &mut gone);
                }
            }
            Msg::Rules => {
                if settled.is_some() && shared.is_active() {
                    shared.ask_walk(&mut rules, &mut gone);
                }
            }
            Msg::Findings(end) => {
                let findings = std::mem::take(&mut *lock(&shared.findings));
                let count = findings.len();
                if let Some(backend) = settled.filter(|_| shared.is_active()) {
                    refresh_rules(&mut rules);
                    let changes = shared.settle_links(findings, true, &mut rules);
                    if !changes.is_empty() {
                        (shared.sink)(Output::Changes { backend, changes });
                        shared.link_changes.fetch_add(1, Ordering::Release);
                    }
                }
                shared.unsettled.fetch_sub(count, Ordering::Release);
                if let Some(end) = end {
                    end.tell(&shared);
                }
            }
            Msg::Events(Err(errors)) => {
                if let Some(message) = fatal_errors(&errors) {
                    shared.fail(message);
                }
            }
            Msg::Removed { backend, mut paths } => {
                let roots = lock(&shared.roots).clone();
                let (mut root_lost, mut root_there) = (false, false);
                let mut note_root = |backend: u64, paths: &[PathBuf]| {
                    if !paths.iter().any(|p| roots.contains(p)) {
                        return;
                    }
                    if shared.is_root_there(backend) {
                        root_there = true;
                    } else {
                        root_lost |= shared.root_lost(backend);
                    }
                };
                note_root(backend, &paths);
                let mut note_rules = |backend: u64, paths: &[PathBuf]| {
                    if backend != shared.backend_number() {
                        return;
                    }
                    for rel in paths.iter().filter_map(|path| relative(&roots, path)) {
                        let covered = || shared.is_exclude_of_git_file(&rel, true).then_some("");
                        if let Some(owner) = rules_owner(&rel).or_else(covered) {
                            gone.add(backend, owner, Instant::now());
                        }
                    }
                };
                note_rules(backend, &paths);
                // Removals that are already queued are handled together (a large tree removed at once).
                loop {
                    match rx.try_recv() {
                        Ok(Msg::Removed { backend, paths: more }) => {
                            note_root(backend, &more);
                            note_rules(backend, &more);
                            paths.extend(more);
                        }
                        Ok(other) => {
                            next = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if !shared.is_active() {
                    continue;
                }
                if root_lost {
                    // The service starts over, so what happened below the root does not matter any more.
                    (shared.sink)(Output::RootLost);
                    continue;
                }
                if root_there {
                    if settled.is_some() {
                        shared.ask_walk(&mut rules, &mut gone);
                    } else {
                        // The walk may have chosen its ignore files while the root was away.
                        (shared.sink)(Output::Rescan);
                    }
                }
                let Some(number) = settled else { continue };
                refresh_rules(&mut rules);
                let mut fs = disk_fs(&mut rules, number);
                let changes = translate_removed(&paths, &roots, &mut fs);
                fs.meet_links();
                links.changed(Instant::now());
                if !changes.is_empty() && !shared.closed.load(Ordering::Relaxed) {
                    (shared.sink)(Output::Changes { backend: number, changes });
                }
            }
            Msg::Events(Ok(events)) => {
                if !shared.is_active() {
                    continue;
                }
                let roots = lock(&shared.roots).clone();
                let Some(number) = settled else {
                    // The walk may have chosen its ignore files before, and the root's `.git/info` is watched already.
                    if events.iter().any(|e| touches_rules(e, &roots)) {
                        shared.lost.fetch_add(1, Ordering::Relaxed);
                        (shared.sink)(Output::Rescan);
                    }
                    continue;
                };
                refresh_rules(&mut rules);
                let mut fs = disk_fs(&mut rules, number);
                let outcome = translate(&events, &roots, &mut fs);
                fs.meet_links();
                if events.iter().any(|e| is_structural(e)) {
                    links.changed(Instant::now());
                }
                match outcome {
                    Outcome::Rescan { lost } => {
                        if lost {
                            shared.lost.fetch_add(1, Ordering::Relaxed);
                        }
                        shared.ask_walk(&mut rules, &mut gone);
                    }
                    Outcome::Changes(changes) => {
                        if !changes.is_empty() && !shared.closed.load(Ordering::Relaxed) {
                            (shared.sink)(Output::Changes { backend: number, changes });
                        }
                    }
                }
            }
        }
    }
    // Not by the service, see `Watcher::drop`.
    drop(lock(&shared.backend).take());
}

/// What a path is on disk now. Symbolic links are not followed, except to tell a link to a file (an index
/// entry, like in the walk) from other links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Missing,
    File,
    Dir,
    /// A symbolic link to a directory or to nothing, a socket, ...: not an entry.
    Other,
    /// A symbolic link that leads outside. The disk there can hang, so another thread looks whether it is an entry.
    Outside,
}

/// The disk and watch state translation consults; faked in unit tests.
pub(crate) trait Fs {
    fn kind(&self, rel: &str) -> Kind;
    fn is_ignored(&mut self, rel: &str, is_dir: bool) -> bool;
    fn is_known_dir(&self, rel: &str) -> bool;
    /// Forgets the known directory `rel` and the directories below it, dropping their watches.
    fn forget_dir(&mut self, rel: &str);
    /// Watches the directory `rel` and the directories below it, and returns the files below it.
    fn add_dir(&mut self, rel: &str) -> Vec<String>;
    /// A `.git` (or `.git/info`) appeared in `owner` or went: watches the present `<owner>/.git/info` if `owner` is a
    /// known directory. Returns whether `<owner>/.git/info/exclude` is a file (whose rules now apply).
    fn git_dir_changed(&mut self, owner: &str) -> bool;
    /// See [`Shared::is_exclude_of_git_file`].
    fn is_exclude_of_git_file(&self, rel: &str, moved: bool) -> bool;
}

struct DiskFs<'a> {
    shared: &'a Arc<Shared>,
    config: &'a WalkConfig,
    rules: &'a mut IgnoreRules,
    /// The number of the backend when the translation began.
    backend: u64,
    /// The symbolic links looked at, and where they lead.
    links: RefCell<Vec<(String, Place)>>,
}

impl DiskFs<'_> {
    /// Ends a translation: records the symbolic links it came across.
    fn meet_links(self) {
        for (rel, place) in self.links.into_inner() {
            if self.rules.is_ignored(&rel, false) {
                continue;
            }
            let meeting = self.shared.meet_link(&rel, Some(place));
            if place == Place::Outside {
                let mut new = lock(&self.shared.new_links);
                if new.is_empty() {
                    let _ = self.shared.jobs.send(Job::New);
                }
                new.insert(rel, meeting);
            }
        }
    }

    /// What the symbolic link `rel` leads to.
    fn link_kind(&self, rel: &str) -> Kind {
        let roots = lock(&self.shared.roots).clone();
        let (kind, place) = match self.shared.look_inside(&roots, rel) {
            Some(true) => (Kind::File, Place::Inside),
            Some(false) => (Kind::Other, Place::Inside),
            None => (Kind::Outside, Place::Outside),
        };
        self.links.borrow_mut().push((rel.to_string(), place));
        kind
    }
}

impl Fs for DiskFs<'_> {
    fn kind(&self, rel: &str) -> Kind {
        match std::fs::symlink_metadata(self.shared.abs(rel)) {
            Err(_) => Kind::Missing,
            Ok(m) if m.is_dir() => Kind::Dir,
            Ok(m) if m.is_file() => Kind::File,
            Ok(m) if m.file_type().is_symlink() => self.link_kind(rel),
            Ok(_) => Kind::Other,
        }
    }

    fn is_ignored(&mut self, rel: &str, is_dir: bool) -> bool {
        self.rules.is_ignored(rel, is_dir)
    }

    fn is_known_dir(&self, rel: &str) -> bool {
        self.shared.is_known(rel)
    }

    fn forget_dir(&mut self, rel: &str) {
        self.rules.forget_below(&self.shared.abs(rel));
        self.shared.forget(rel, self.backend);
    }

    fn add_dir(&mut self, rel: &str) -> Vec<String> {
        self.rules.forget_below(&self.shared.abs(rel));
        self.shared.mark(rel, true);
        let files = Mutex::new(Vec::new());
        let closed = || self.shared.closed.load(Ordering::Relaxed);
        let on_batch = |paths: Vec<String>| lock(&files).extend(paths);
        // An error here is an invalid extra ignore pattern, which `start` already rejected.
        let config = WalkConfig { ignore_files: self.rules.ignore_files(), ..self.config.clone() };
        let links = Arc::new(Mutex::new(Vec::new()));
        let met = links.clone();
        let on_link = Arc::new(move |rel: &str| lock(&met).push(rel.to_string()));
        let (on_git, recall) = (self.shared.on_git(false), Some(self.shared.recall()));
        let visitor = Visitor { on_link, on_git, recall, ..self.shared.visitor(true) };
        let _ = walk::walk_without_links(&config, Path::new(rel), &closed, &on_batch, visitor);
        let mut files = files.into_inner().unwrap_or_else(|e| e.into_inner());
        // Now that the new directories are known.
        let links = std::mem::take(&mut *lock(&links));
        files.extend(links.into_iter().filter(|rel| self.link_kind(rel) == Kind::File));
        files
    }

    fn git_dir_changed(&mut self, owner: &str) -> bool {
        self.shared.git_dir_changed(owner);
        let exclude =
            if owner.is_empty() { ".git/info/exclude".to_string() } else { format!("{owner}/.git/info/exclude") };
        matches!(self.kind(&exclude), Kind::File | Kind::Outside)
    }

    fn is_exclude_of_git_file(&self, rel: &str, moved: bool) -> bool {
        self.shared.is_exclude_of_git_file(rel, moved)
    }
}

/// The result of translating one batch of debounced events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Start a full walk; `lost` when events were lost, or when events of this batch that report a directory are
    /// dropped: the directory may be known but not watched, because it replaced another one.
    Rescan {
        lost: bool,
    },
    Changes(Vec<Change>),
}

/// The directory whose ignore rules a change to `rel` affects, if `rel` is an ignore file: the parent of a
/// `.gitignore` or `.ignore`, the directory holding `.git` for `.git/info/exclude`. For the `exclude` that a `.git` file
/// leads to see [`Shared::is_exclude_of_git_file`].
fn ignore_file_owner(rel: &str) -> Option<&str> {
    let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    if name == ".gitignore" || name == ".ignore" {
        return Some(parent);
    }
    let owner = rel.strip_suffix(".git/info/exclude")?;
    match owner.strip_suffix('/') {
        Some(owner) => Some(owner),
        None if owner.is_empty() => Some(""),
        None => None,
    }
}

/// The directory holding `rel`, if `rel` is a `.git` or `.git/info` entry.
fn git_dir_owner(rel: &str) -> Option<&str> {
    [".git", ".git/info"].into_iter().find_map(|suffix| match rel.strip_suffix(suffix)? {
        "" => Some(""),
        owner => owner.strip_suffix('/'),
    })
}

/// The directory whose rules can be others when `rel` came or went.
fn rules_owner(rel: &str) -> Option<&str> {
    ignore_file_owner(rel).or_else(|| git_dir_owner(rel))
}

/// Does the event report that a path appeared, disappeared or changed its name?
fn is_structural(event: &notify::Event) -> bool {
    matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any | EventKind::Modify(ModifyKind::Name(_))
    )
}

/// Does the event report that the content of a file changed?
fn is_content(event: &notify::Event) -> bool {
    matches!(event.kind, EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Any | ModifyKind::Other))
}

/// Whether an event can change which ignore files apply or what is in them, going by its paths alone; also when events
/// were lost.
fn touches_rules(event: &DebouncedEvent, roots: &[PathBuf]) -> bool {
    let about_rules = |rel: String| rules_owner(&rel).is_some();
    let changes = is_structural(event) || matches!(event.kind, EventKind::Modify(_));
    event.need_rescan() || (changes && event.paths.iter().filter_map(|p| relative(roots, p)).any(about_rules))
}

/// The outcome for a batch that needs a full walk; its other events are dropped, except that every `.git/info` is
/// watched again that a `.git` in the batch may have replaced. The walk does not do that for one it finds watched.
fn rescan(events: &[DebouncedEvent], roots: &[PathBuf], fs: &mut impl Fs) -> Outcome {
    let mut lost = false;
    for path in events.iter().filter(|e| is_structural(e)).flat_map(|e| &e.paths) {
        let Some(rel) = relative(roots, path).filter(|rel| !rel.is_empty()) else { continue };
        match git_dir_owner(&rel) {
            Some(owner) => {
                fs.git_dir_changed(owner);
            }
            None => lost |= fs.kind(&rel) == Kind::Dir,
        }
    }
    Outcome::Rescan { lost }
}

/// Translates one batch of debounced events (see the module docs).
pub(crate) fn translate(events: &[DebouncedEvent], roots: &[PathBuf], fs: &mut impl Fs) -> Outcome {
    if events.iter().any(|e| e.need_rescan()) {
        return Outcome::Rescan { lost: true };
    }
    // Paths to compare with the disk, in order of first appearance, with whether a removal was reported.
    let mut paths: Vec<(String, bool)> = Vec::new();
    for event in events {
        let structural = is_structural(event);
        if !structural && !is_content(event) {
            continue;
        }
        for (i, path) in event.paths.iter().enumerate() {
            let Some(rel) = relative(roots, path) else { continue };
            if rel.is_empty() {
                continue;
            }
            if let Some(owner) = ignore_file_owner(&rel)
                && (owner.is_empty() || !fs.is_ignored(owner, true))
            {
                return rescan(events, roots, fs);
            }
            if fs.is_exclude_of_git_file(&rel, structural) {
                return rescan(events, roots, fs);
            }
            if !structural {
                // A `.git` file that names another git directory now.
                if let Some(owner) = git_dir_owner(&rel).filter(|_| !rel.ends_with("/info"))
                    && fs.is_known_dir(owner)
                    && !matches!(fs.kind(&rel), Kind::Dir | Kind::Missing)
                {
                    return rescan(events, roots, fs);
                }
                continue;
            }
            let removed = match event.kind {
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => false,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => i == 0,
                _ => true,
            };
            if let Some(owner) = git_dir_owner(&rel)
                && (owner.is_empty() || !fs.is_ignored(owner, true))
            {
                let boundary = !rel.ends_with("/info") && fs.is_known_dir(owner);
                if boundary || (!removed && fs.git_dir_changed(owner)) {
                    return rescan(events, roots, fs);
                }
            }
            match paths.iter_mut().find(|(p, _)| *p == rel) {
                Some((_, r)) => *r |= removed,
                None => paths.push((rel, removed)),
            }
        }
    }

    let mut changes = Vec::new();
    // Directories already brought in line with the disk in this batch; paths below them need nothing more.
    let mut covered: Vec<String> = Vec::new();
    for (rel, removed) in paths {
        if covered.iter().any(|d| at_or_below(&rel, d)) {
            continue;
        }
        let kind = fs.kind(&rel);
        let known = fs.is_known_dir(&rel);
        if known && (kind != Kind::Dir || removed) {
            changes.push(Change::RemoveDir(rel.clone()));
            fs.forget_dir(&rel);
        }
        match kind {
            Kind::Missing | Kind::Other => {
                if known {
                    covered.push(rel);
                } else if !fs.is_ignored(&rel, false) {
                    changes.push(Change::Remove(rel));
                }
            }
            Kind::Outside => {
                if known {
                    covered.push(rel);
                }
            }
            Kind::File => {
                if !fs.is_ignored(&rel, false) {
                    changes.push(Change::Add(rel));
                }
            }
            Kind::Dir => {
                if removed && !known {
                    // A file may have been replaced by this directory.
                    changes.push(Change::Remove(rel.clone()));
                }
                if !fs.is_ignored(&rel, true) {
                    changes.extend(fs.add_dir(&rel).into_iter().map(Change::Add));
                    covered.push(rel);
                }
            }
        }
    }
    Outcome::Changes(changes)
}

/// Translates the paths raw backend events reported removed or renamed away: each path that is gone from the
/// disk now (or is no entry) is removed, like in [`translate`]; paths that exist are left to the debounced
/// events. Of a path that is a directory now, only the entry is removed: it was a file, or there is none.
pub(crate) fn translate_removed(paths: &[PathBuf], roots: &[PathBuf], fs: &mut impl Fs) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Known directories removed in this batch; paths below them need nothing more.
    let mut covered: Vec<String> = Vec::new();
    for path in paths {
        let Some(rel) = relative(roots, path) else { continue };
        if rel.is_empty() || !seen.insert(rel.clone()) || covered.iter().any(|d| at_or_below(&rel, d)) {
            continue;
        }
        let kind = fs.kind(&rel);
        match kind {
            Kind::File => continue,
            Kind::Dir => {
                changes.push(Change::Remove(rel));
                continue;
            }
            Kind::Missing | Kind::Other | Kind::Outside => {}
        }
        if fs.is_known_dir(&rel) {
            changes.push(Change::RemoveDir(rel.clone()));
            fs.forget_dir(&rel);
            covered.push(rel);
        } else if kind != Kind::Outside && !fs.is_ignored(&rel, false) {
            changes.push(Change::Remove(rel));
        }
    }
    changes
}

/// Test hooks keyed by the project root: make set-up or the backend fail, force [`Mode::Recursive`], inspect the
/// known (watched) directories, simulate lost events and lost watches, let the disk hang, and act while the root is
/// being watched.
#[cfg(test)]
pub(crate) mod hook {
    use super::Shared;
    use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};
    use std::time::{Duration, Instant, SystemTime};

    /// Where the disk can stop answering.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum Point {
        /// The check of the root when an instance starts.
        RootCheck,
        /// The look at the root's path that a request asks for.
        RootLook,
        /// The beginning of the watching of a root, the first or a new one.
        SetUp,
        /// Just before the first look whether there is a new root.
        NewRoot,
        /// Between the look at a root that is to be watched and the one at the forms of its path.
        RootForms,
        /// Adding a watch.
        AddWatch,
        /// The look for the ignore files that a walk is to use.
        IgnoreFiles,
        /// After that, before the walk begins.
        Begin,
        /// A look that follows a link to its target; by the path of the link instead of the root.
        LinkLook,
        /// Following a `.git` file; by the path of the directory that has it instead of the root.
        GitFile,
        /// Looking for the `info` directories that `.git` files lead to, to watch them.
        GitInfo,
        /// The look at the root's path after an event told that the root was removed or renamed.
        RootEvent,
    }

    #[derive(Default)]
    struct Hang {
        hanging: bool,
        /// The threads that hang now, and how many have since the start of the test.
        now: usize,
        ever: usize,
        /// Those that hang now panic when the disk answers.
        crash: bool,
    }

    type Step = Box<dyn FnOnce() + Send>;
    /// Handles an event as if a backend had reported it.
    type Report = Box<dyn Fn(notify::Event) + Send>;
    /// The time of the first one, and the last ones.
    type Notes = (Instant, VecDeque<String>);

    static FAIL_SETUP: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    /// How many more times.
    static FAIL_BACKEND: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);
    static DEBOUNCERS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static RECURSIVE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static SAME_IDENTITY: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static ROOT_WATCH_STEPS: LazyLock<Mutex<HashMap<PathBuf, VecDeque<Step>>>> = LazyLock::new(Default::default);
    static HANGS: LazyLock<Mutex<HashMap<(PathBuf, Point), Hang>>> = LazyLock::new(Default::default);
    static HANGS_CHANGED: Condvar = Condvar::new();
    static TURNS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);
    static LINK_LOOKS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);
    static LINK_CHANGES: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);
    static LINKS_DUE: LazyLock<Mutex<HashMap<PathBuf, bool>>> = LazyLock::new(Default::default);
    static LINK_RESTS: LazyLock<Mutex<HashMap<PathBuf, Option<Option<Instant>>>>> = LazyLock::new(Default::default);
    static INFOS: LazyLock<Mutex<HashMap<PathBuf, BTreeSet<PathBuf>>>> = LazyLock::new(Default::default);
    static MUTED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static WATCH_LIMITS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static NOTES: LazyLock<Mutex<HashMap<PathBuf, Notes>>> = LazyLock::new(Default::default);
    static BACKENDS: LazyLock<Mutex<HashMap<PathBuf, Report>>> = LazyLock::new(Default::default);
    static CREATION_TIMES: LazyLock<Mutex<HashMap<PathBuf, Option<SystemTime>>>> = LazyLock::new(Default::default);
    static WATCHERS: LazyLock<Mutex<HashMap<PathBuf, Weak<Shared>>>> = LazyLock::new(Default::default);

    /// Watcher set-up for `root` fails from now on.
    pub fn fail_setup(root: &Path) {
        FAIL_SETUP.lock().unwrap().insert(root.to_path_buf());
    }

    /// Creating the backend watcher for `root` fails from now on.
    pub fn fail_backend(root: &Path) {
        fail_backends(root, usize::MAX);
    }

    /// Creating the backend watcher for `root` fails the next `times` times.
    pub fn fail_backends(root: &Path, times: usize) {
        FAIL_BACKEND.lock().unwrap().insert(root.to_path_buf(), times);
    }

    pub(super) fn backend_fails(root: &Path) -> bool {
        let mut left = FAIL_BACKEND.lock().unwrap();
        left.get_mut(root).is_some_and(|left| {
            let fails = *left > 0;
            *left = left.saturating_sub(1);
            fails
        })
    }

    /// Watching what the `.git` files in `root` lead to reaches the limit of watches from now on.
    pub fn limit_watches(root: &Path) {
        WATCH_LIMITS.lock().unwrap().insert(root.to_path_buf());
    }

    pub(super) fn watch_limit(root: &Path) -> Option<notify::Error> {
        let limited = WATCH_LIMITS.lock().unwrap().contains(root);
        limited.then(|| notify::Error::new(notify::ErrorKind::MaxFilesWatch))
    }

    pub(super) fn infos_watched(root: &Path, infos: BTreeSet<PathBuf>) {
        INFOS.lock().unwrap().insert(root.to_path_buf(), infos);
    }

    /// The directories that are watched because `.git` files in `root` lead to them, but for those that the watches of the
    /// project cover.
    pub fn watched_infos(root: &Path) -> BTreeSet<PathBuf> {
        INFOS.lock().unwrap().get(root).cloned().unwrap_or_default()
    }

    /// Every directory at the path `root` has the same identity from now on, as when a file system gives a new
    /// directory the inode number of the removed one.
    pub fn same_identity(root: &Path) {
        SAME_IDENTITY.lock().unwrap().insert(root.to_path_buf());
    }

    pub(super) fn has_same_identity(path: &Path) -> bool {
        SAME_IDENTITY.lock().unwrap().contains(path)
    }

    /// The file system tells this creation time of `root`, or none, from now on.
    pub fn creation_time(root: &Path, created: Option<SystemTime>) {
        CREATION_TIMES.lock().unwrap().insert(root.to_path_buf(), created);
    }

    /// What the file system is to tell instead of the real creation time.
    pub(super) fn told_creation_time(path: &Path) -> Option<Option<SystemTime>> {
        CREATION_TIMES.lock().unwrap().get(path).copied()
    }

    pub(super) fn backend_created(root: &Path, number: u64, slot: &super::Slot, tx: &super::Sender<super::Msg>) {
        let (slot, tx) = (Arc::downgrade(slot), tx.clone());
        let report = move |event| {
            let slot = slot.upgrade().expect("a live watcher");
            super::deliver(&slot, number, &tx, Ok(event));
        };
        BACKENDS.lock().unwrap().insert(root.to_path_buf(), Box::new(report));
    }

    /// The current backend of `root` reports an event of `kind` at the root's path, as FSEvents does for what happened
    /// there shortly before the watch.
    pub fn report_root(root: &Path, kind: notify::EventKind) {
        let event = notify::Event::new(kind).add_path(root.to_path_buf());
        BACKENDS.lock().unwrap().get(root).expect("a backend")(event);
    }

    /// Whoever comes to `point` with the disk of `root` hangs from now on, as on a file system whose server does not
    /// answer, until [`answer`].
    pub fn hang(root: &Path, point: Point) {
        HANGS.lock().unwrap().entry((root.to_path_buf(), point)).or_default().hanging = true;
    }

    pub fn answer(root: &Path, point: Point) {
        HANGS.lock().unwrap().entry((root.to_path_buf(), point)).or_default().hanging = false;
        HANGS_CHANGED.notify_all();
    }

    /// As [`answer`], but whoever hangs at `point` now panics.
    pub fn crash(root: &Path, point: Point) {
        HANGS.lock().unwrap().entry((root.to_path_buf(), point)).or_default().crash = true;
        answer(root, point);
        let none = |hangs: &mut HashMap<_, Hang>| hangs[&(root.to_path_buf(), point)].now > 0;
        drop(HANGS_CHANGED.wait_while(HANGS.lock().unwrap(), none).unwrap());
        HANGS.lock().unwrap().entry((root.to_path_buf(), point)).or_default().crash = false;
    }

    /// Waits until a thread hangs at `point`.
    pub fn wait_hung(root: &Path, point: Point) {
        let key = (root.to_path_buf(), point);
        let none = |hangs: &mut HashMap<_, Hang>| hangs.get(&key).is_none_or(|hang| hang.now == 0);
        let limit = Duration::from_secs(10);
        let (hangs, result) = HANGS_CHANGED.wait_timeout_while(HANGS.lock().unwrap(), limit, none).unwrap();
        // Else a failure here poisons the lock for all other tests.
        drop(hangs);
        assert!(!result.timed_out(), "nothing hangs at {point:?}");
    }

    /// How many threads hang at `point` now, and how many have so far.
    pub fn hung(root: &Path, point: Point) -> (usize, usize) {
        HANGS.lock().unwrap().get(&(root.to_path_buf(), point)).map_or((0, 0), |hang| (hang.now, hang.ever))
    }

    pub(crate) fn at(root: &Path, point: Point) {
        let key = (root.to_path_buf(), point);
        let mut hangs = HANGS.lock().unwrap();
        let Some(hang) = hangs.get_mut(&key).filter(|hang| hang.hanging) else { return };
        hang.now += 1;
        hang.ever += 1;
        HANGS_CHANGED.notify_all();
        // Only so that a failed test ends.
        let end = Instant::now() + Duration::from_secs(60);
        while hangs[&key].hanging && Instant::now() < end {
            hangs = HANGS_CHANGED.wait_timeout(hangs, end - Instant::now()).unwrap().0;
        }
        let hang = hangs.get_mut(&key).expect("never removed");
        hang.now -= 1;
        let crash = hang.crash;
        HANGS_CHANGED.notify_all();
        drop(hangs);
        assert!(!crash, "simulated");
    }

    /// Counts a look at the target of the link at `path`, which hangs if [`Point::LinkLook`] does there.
    pub(super) fn look_at_link(path: &Path) {
        *LINK_LOOKS.lock().unwrap().entry(path.to_path_buf()).or_default() += 1;
        at(path, Point::LinkLook);
    }

    /// Counts a look at all targets outside of `root`.
    pub(super) fn look_at_links(root: &Path) {
        *LINK_LOOKS.lock().unwrap().entry(root.to_path_buf()).or_default() += 1;
    }

    /// How often the target of the link at `path` was looked at as one outside, or, for a root, all of them.
    pub fn link_looks(path: &Path) -> usize {
        LINK_LOOKS.lock().unwrap().get(path).copied().unwrap_or(0)
    }

    /// The links thread of `root` has nothing to do: a request has it look at once from the later of the two times on.
    pub(super) fn links_rest(root: &Path, paused: Option<Option<Instant>>, rested: Option<Instant>) {
        LINK_RESTS.lock().unwrap().insert(root.to_path_buf(), paused.map(|paused| paused.max(rested)));
    }

    /// Whether the next request has the links looked at and waits for that: no look is under way or due, neither by the
    /// links thread nor by the watcher thread, after which that one looks.
    pub fn links_ready(root: &Path) -> bool {
        let due = LINKS_DUE.lock().unwrap().get(root).copied().unwrap_or(false);
        let rests = LINK_RESTS.lock().unwrap().get(root).copied().flatten();
        !due && rests.is_some_and(|until| until.is_none_or(|until| until <= Instant::now()))
    }

    /// Counts a [`Job::Changed`](super::Job::Changed) that the links thread of `root` got.
    pub(super) fn links_changed(root: &Path) {
        *LINK_CHANGES.lock().unwrap().entry(root.to_path_buf()).or_default() += 1;
    }

    /// How often the links thread of `root` was told of changes.
    pub fn link_changes(root: &Path) -> usize {
        LINK_CHANGES.lock().unwrap().get(root).copied().unwrap_or(0)
    }

    /// Whether requests do not wait for the next look at the links, because the last one took long or was before a walk.
    pub fn links_slow(root: &Path) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let shared = live(root);
        shared.look_took.load(Relaxed) > super::LINK_QUICK.as_micros() as u64
            || shared.looked_after.load(Relaxed) != shared.met_by_walks.load(Relaxed)
    }

    /// Whether the watcher thread of `root` is about to look at the links.
    pub(super) fn links_due(root: &Path, due: bool) {
        LINKS_DUE.lock().unwrap().insert(root.to_path_buf(), due);
    }

    pub(super) fn turn(root: &Path) {
        *TURNS.lock().unwrap().entry(root.to_path_buf()).or_default() += 1;
    }

    /// How often the watcher thread of `root` has woken up.
    #[cfg(target_os = "linux")]
    pub fn turns(root: &Path) -> usize {
        TURNS.lock().unwrap().get(root).copied().unwrap_or(0)
    }

    /// Looks at what is at the path `root` hang from now on, or no longer.
    pub fn hold_looks(root: &Path, hold: bool) {
        if hold { hang(root, Point::RootLook) } else { answer(root, Point::RootLook) }
    }

    /// The next time the watch of `root` is added, `before` runs just before and `after` just after that.
    pub fn around_root_watch(
        root: &Path,
        before: impl FnOnce() + Send + 'static,
        after: impl FnOnce() + Send + 'static,
    ) {
        let steps: [Step; 2] = [Box::new(before), Box::new(after)];
        ROOT_WATCH_STEPS.lock().unwrap().entry(root.to_path_buf()).or_default().extend(steps);
    }

    pub(super) fn root_watch_step(root: &Path) {
        let step = ROOT_WATCH_STEPS.lock().unwrap().get_mut(root).and_then(VecDeque::pop_front);
        if let Some(step) = step {
            step();
        }
    }

    pub(super) fn debouncer_started(root: &Path) {
        DEBOUNCERS.lock().unwrap().insert(root.to_path_buf());
    }

    /// Whether a debouncer (and so its thread) was started for `root`.
    pub fn has_debouncer(root: &Path) -> bool {
        DEBOUNCERS.lock().unwrap().contains(root)
    }

    /// The watcher for `root` uses one recursive watch, as on macOS and Windows, whose events have the canonical path, as
    /// on macOS.
    pub fn recursive(root: &Path) {
        RECURSIVE.lock().unwrap().insert(root.to_path_buf());
    }

    pub(super) fn setup_fails(root: &Path) -> bool {
        FAIL_SETUP.lock().unwrap().contains(root)
    }

    pub(super) fn is_recursive(root: &Path) -> bool {
        RECURSIVE.lock().unwrap().contains(root)
    }

    pub(super) fn path_to_watch(root: &Path) -> PathBuf {
        let canonical = if is_recursive(root) { root.canonicalize().ok() } else { None };
        canonical.unwrap_or_else(|| root.to_path_buf())
    }

    /// Remembers what a backend reported for `root`, for [`facts`].
    pub(super) fn reported(root: &Path, from: &str, result: &notify::Result<notify::Event>) {
        // Reading makes many events on Linux, and nothing handles them.
        if result.as_ref().is_ok_and(|event| event.kind.is_access()) {
            return;
        }
        let what = match result {
            Ok(event) => format!("{:?} {:?} {:?}", event.kind, event.paths, event.flag()),
            Err(error) => format!("{error:?}"),
        };
        note(root, format!("{from}: {what}"));
    }

    pub(super) fn note(root: &Path, what: String) {
        let mut notes = NOTES.lock().unwrap();
        let (begin, notes) = notes.entry(root.to_path_buf()).or_insert_with(|| (Instant::now(), VecDeque::new()));
        if notes.len() == 60 {
            notes.pop_front();
        }
        notes.push_back(format!("{:?} {what}", begin.elapsed()));
    }

    /// What the watcher of `root` watches, and the last watches and events of its backends, each with the time since the
    /// first one, for the message of a test that fails where nobody can look.
    pub fn facts(root: &Path) -> String {
        let watch = WATCHERS.lock().unwrap().get(root).and_then(Weak::upgrade).map(|shared| {
            let watch = super::lock(&shared.root_watch);
            let (backend, state, pending) = (watch.backend, watch.state, watch.pending);
            drop(watch);
            format!("backend {backend}, root {state:?}, pending {pending}, paths {:?}", super::lock(&shared.roots))
        });
        let notes = NOTES.lock().unwrap().get(root).map(|(_, notes)| notes.iter().cloned().collect::<Vec<_>>());
        let infos = watched_infos(root);
        format!("{watch:?}, watched infos {infos:?}, reported:\n  {}", notes.unwrap_or_default().join("\n  "))
    }

    pub(super) fn register(root: &Path, shared: &Arc<Shared>) {
        WATCHERS.lock().unwrap().insert(root.to_path_buf(), Arc::downgrade(shared));
    }

    /// Makes the live watcher for `root` fail as after a backend error.
    pub fn fail_now(root: &Path, message: &str) {
        live(root).fail(message.to_string());
    }

    fn live(root: &Path) -> Arc<Shared> {
        WATCHERS.lock().unwrap().get(root).and_then(Weak::upgrade).expect("a live watcher")
    }

    /// Reports lost events for `root`, as the watcher thread does on notify's rescan flag.
    pub fn lose_events(root: &Path) {
        let shared = live(root);
        shared.lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (shared.sink)(super::Output::Rescan);
    }

    /// Drops the events of the backend that watches what the `.git` files in `root` lead to, or no longer.
    pub fn mute_git_events(root: &Path, mute: bool) {
        let mut muted = MUTED.lock().unwrap();
        if mute {
            muted.insert(root.to_path_buf())
        } else {
            muted.remove(root)
        };
    }

    pub(super) fn git_events_muted(root: &Path) -> bool {
        MUTED.lock().unwrap().contains(root)
    }

    /// Reports lost events of the backend that watches what the `.git` files in `root` lead to.
    pub fn lose_git_events(root: &Path) {
        let lost = notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
        live(root).git_jobs.send(super::GitJob::Event(Ok(lost))).expect("a live thread");
    }

    /// Drops the backend's watch of the known directory `rel` without forgetting it, as when a directory was
    /// replaced while events were lost.
    #[cfg(target_os = "linux")]
    pub fn drop_watch(root: &Path, rel: &str) {
        let shared = live(root);
        let abs = shared.abs(rel);
        notify::Watcher::unwatch(super::lock(&shared.backend).as_mut().expect("open"), &abs).expect("watched");
    }

    /// Forgets and unwatches `<owner>/.git/info`, as if its creation had been missed.
    #[cfg(target_os = "linux")]
    pub fn forget_git_info(root: &Path, owner: &str) {
        let shared = live(root);
        let info = super::git_info(owner);
        assert!(super::lock(&shared.state).dirs.remove(&info).is_some(), "{info} is not watched");
        let abs = shared.abs(&info);
        notify::Watcher::unwatch(super::lock(&shared.backend).as_mut().expect("open"), &abs).expect("watched");
    }

    /// The known directories of the live watcher for `root` (each watched in per-directory mode).
    pub fn watched(root: &Path) -> Option<BTreeSet<String>> {
        let shared = WATCHERS.lock().unwrap().get(root)?.upgrade()?;
        let dirs = super::lock(&shared.state).dirs.keys().cloned().collect();
        Some(dirs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::Event;
    use notify::event::{CreateKind, DataChange, Flag, MetadataKind, RemoveKind};
    use std::collections::{BTreeMap, BTreeSet};

    const ROOT: &str = "/proj";

    /// A fake file system: paths with their kind, ignored paths, known directories.
    #[derive(Default)]
    struct FakeFs {
        kinds: BTreeMap<String, Kind>,
        ignored: BTreeSet<String>,
        known: BTreeSet<String>,
        /// The `info` directories that `.git` files lead to.
        infos: BTreeSet<String>,
        /// Calls of `add_dir` and `forget_dir`, in order.
        log: Vec<String>,
    }

    impl FakeFs {
        fn with(mut self, rel: &str, kind: Kind) -> Self {
            self.kinds.insert(rel.to_string(), kind);
            self
        }
        fn known(mut self, rel: &str) -> Self {
            self.known.insert(rel.to_string());
            self
        }
        fn ignore(mut self, rel: &str) -> Self {
            self.ignored.insert(rel.to_string());
            self
        }
    }

    impl Fs for FakeFs {
        fn kind(&self, rel: &str) -> Kind {
            self.kinds.get(rel).copied().unwrap_or(Kind::Missing)
        }
        fn is_ignored(&mut self, rel: &str, _is_dir: bool) -> bool {
            self.ignored.iter().any(|i| at_or_below(rel, i))
        }
        fn is_known_dir(&self, rel: &str) -> bool {
            self.known.contains(rel)
        }
        fn forget_dir(&mut self, rel: &str) {
            self.log.push(format!("forget {rel}"));
            self.known.retain(|k| !at_or_below(k, rel));
        }
        fn add_dir(&mut self, rel: &str) -> Vec<String> {
            self.log.push(format!("add {rel}"));
            self.known.insert(rel.to_string());
            let prefix = format!("{rel}/");
            let below: Vec<(String, Kind)> = self
                .kinds
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let mut files = Vec::new();
            for (k, kind) in below {
                if self.ignored.iter().any(|i| at_or_below(&k, i)) {
                    continue;
                }
                match kind {
                    Kind::File => files.push(k),
                    Kind::Dir => {
                        self.known.insert(k);
                    }
                    _ => {}
                }
            }
            files
        }
        fn git_dir_changed(&mut self, owner: &str) -> bool {
            if self.known.contains(owner) {
                self.log.push(format!("git {owner}"));
            }
            let exclude =
                if owner.is_empty() { ".git/info/exclude".into() } else { format!("{owner}/.git/info/exclude") };
            self.kind(&exclude) == Kind::File
        }
        fn is_exclude_of_git_file(&self, rel: &str, moved: bool) -> bool {
            self.infos.iter().any(|info| rel == format!("{info}/exclude") || (moved && at_or_below(info, rel)))
        }
    }

    fn ev(kind: EventKind, paths: &[&str]) -> DebouncedEvent {
        let mut event = Event::new(kind);
        for p in paths {
            event = event.add_path(PathBuf::from(format!("{ROOT}/{p}")));
        }
        DebouncedEvent::new(event, Instant::now())
    }

    fn run(events: &[DebouncedEvent], fs: &mut FakeFs) -> Outcome {
        translate(events, &[PathBuf::from(ROOT)], fs)
    }

    fn changes(events: &[DebouncedEvent], fs: &mut FakeFs) -> Vec<Change> {
        match run(events, fs) {
            Outcome::Changes(c) => c,
            other => panic!("expected changes, got {other:?}"),
        }
    }

    fn add(p: &str) -> Change {
        Change::Add(p.to_string())
    }
    fn rm(p: &str) -> Change {
        Change::Remove(p.to_string())
    }
    fn rmdir(p: &str) -> Change {
        Change::RemoveDir(p.to_string())
    }

    const CREATE_FILE: EventKind = EventKind::Create(CreateKind::File);
    const CREATE_DIR: EventKind = EventKind::Create(CreateKind::Folder);
    const REMOVE: EventKind = EventKind::Remove(RemoveKind::Any);
    const RENAME_BOTH: EventKind = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
    const RENAME_FROM: EventKind = EventKind::Modify(ModifyKind::Name(RenameMode::From));
    const RENAME_TO: EventKind = EventKind::Modify(ModifyKind::Name(RenameMode::To));
    const RENAME_ANY: EventKind = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
    const DATA: EventKind = EventKind::Modify(ModifyKind::Data(DataChange::Any));

    #[test]
    fn files_created_removed_renamed() {
        let mut fs = FakeFs::default().with("a.rs", Kind::File).with("new.rs", Kind::File);
        let got = changes(
            &[ev(CREATE_FILE, &["a.rs"]), ev(REMOVE, &["gone.rs"]), ev(RENAME_BOTH, &["old.rs", "new.rs"])],
            &mut fs,
        );
        assert_eq!(got, vec![add("a.rs"), rm("gone.rs"), rm("old.rs"), add("new.rs")]);
    }

    #[test]
    fn unpaired_rename_halves_and_any() {
        let mut fs = FakeFs::default().with("in.rs", Kind::File).with("here.rs", Kind::File);
        let got = changes(
            &[
                ev(RENAME_FROM, &["out.rs"]),
                ev(RENAME_TO, &["in.rs"]),
                ev(RENAME_ANY, &["here.rs"]),
                ev(RENAME_ANY, &["away.rs"]),
            ],
            &mut fs,
        );
        assert_eq!(got, vec![rm("out.rs"), add("in.rs"), add("here.rs"), rm("away.rs")]);
    }

    #[test]
    fn disk_state_decides() {
        // A "created" path that is gone again is removed; a "removed" file that exists again is added.
        let mut fs = FakeFs::default().with("back.rs", Kind::File).with("link_to_dir", Kind::Other);
        let got = changes(
            &[ev(CREATE_FILE, &["vanished.rs"]), ev(REMOVE, &["back.rs"]), ev(CREATE_FILE, &["link_to_dir"])],
            &mut fs,
        );
        assert_eq!(got, vec![rm("vanished.rs"), add("back.rs"), rm("link_to_dir")]);
    }

    #[test]
    fn content_and_metadata_changes_ignored() {
        let mut fs = FakeFs::default().with("a.rs", Kind::File);
        let meta = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        let access = EventKind::Access(notify::event::AccessKind::Any);
        assert_eq!(changes(&[ev(DATA, &["a.rs"]), ev(meta, &["a.rs"]), ev(access, &["a.rs"])], &mut fs), vec![]);
    }

    #[test]
    fn ignored_paths_produce_nothing() {
        let mut fs = FakeFs::default()
            .with("target/x.o", Kind::File)
            .with("target/new", Kind::Dir)
            .with("a.log", Kind::File)
            .ignore("target")
            .ignore("a.log");
        let got = changes(
            &[
                ev(CREATE_FILE, &["target/x.o"]),
                ev(CREATE_DIR, &["target/new"]),
                ev(CREATE_FILE, &["a.log"]),
                ev(REMOVE, &["target/y.o"]),
            ],
            &mut fs,
        );
        assert_eq!(got, vec![]);
        assert!(fs.log.is_empty(), "{:?}", fs.log);
    }

    #[test]
    fn directory_created_is_walked_once() {
        let mut fs = FakeFs::default()
            .with("d", Kind::Dir)
            .with("d/f1", Kind::File)
            .with("d/sub", Kind::Dir)
            .with("d/sub/f2", Kind::File)
            .with("d/build", Kind::Dir)
            .with("d/build/out", Kind::File)
            .ignore("d/build");
        let got = changes(&[ev(CREATE_DIR, &["d"]), ev(CREATE_FILE, &["d/f1"]), ev(CREATE_DIR, &["d/sub"])], &mut fs);
        assert_eq!(got, vec![add("d/f1"), add("d/sub/f2")]);
        assert_eq!(fs.log, vec!["add d"]);
        assert!(fs.known.contains("d/sub") && !fs.known.contains("d/build"));
    }

    #[test]
    fn directory_removed_or_moved_out() {
        let mut fs = FakeFs::default().known("d").known("d/sub").known("e");
        let got = changes(&[ev(REMOVE, &["d/sub/f"]), ev(REMOVE, &["d"]), ev(RENAME_FROM, &["e"])], &mut fs);
        // "d/sub/f" comes first and is not a known directory: a plain remove, then the directory goes.
        assert_eq!(got, vec![rm("d/sub/f"), rmdir("d"), rmdir("e")]);
        assert_eq!(fs.log, vec!["forget d", "forget e"]);
        assert!(fs.known.is_empty());
    }

    #[test]
    fn paths_below_a_handled_directory_are_skipped() {
        let mut fs = FakeFs::default().known("d").known("d/sub");
        let got = changes(&[ev(REMOVE, &["d"]), ev(REMOVE, &["d/sub"]), ev(REMOVE, &["d/sub/f"])], &mut fs);
        assert_eq!(got, vec![rmdir("d")]);
    }

    #[test]
    fn directory_renamed_within_tree() {
        let mut fs = FakeFs::default().known("old").with("new", Kind::Dir).with("new/f", Kind::File);
        let got = changes(&[ev(RENAME_BOTH, &["old", "new"])], &mut fs);
        assert_eq!(got, vec![rmdir("old"), add("new/f")]);
        assert_eq!(fs.log, vec!["forget old", "add new"]);
    }

    #[test]
    fn directory_replaced() {
        // Removed and created again within one batch: old contents go, new ones come.
        let mut fs = FakeFs::default().known("d").with("d", Kind::Dir).with("d/new", Kind::File);
        let got = changes(&[ev(REMOVE, &["d"]), ev(CREATE_DIR, &["d"])], &mut fs);
        assert_eq!(got, vec![rmdir("d"), add("d/new")]);
        assert_eq!(fs.log, vec!["forget d", "add d"]);
        // A creation reported for a known directory that was not removed walks it again without removing.
        let mut fs = FakeFs::default().known("d").with("d", Kind::Dir).with("d/f", Kind::File);
        assert_eq!(changes(&[ev(CREATE_DIR, &["d"])], &mut fs), vec![add("d/f")]);
        // A known directory replaced by a file.
        let mut fs = FakeFs::default().known("d").with("d", Kind::File);
        assert_eq!(changes(&[ev(CREATE_FILE, &["d"])], &mut fs), vec![rmdir("d"), add("d")]);
    }

    #[test]
    fn ignore_file_changes_rescan() {
        for path in [".gitignore", "a/b/.gitignore", "a/.ignore", ".git/info/exclude", "sub/.git/info/exclude"] {
            for kind in [CREATE_FILE, REMOVE, DATA, RENAME_TO] {
                let mut fs = FakeFs::default().with("x", Kind::File);
                let events = [ev(CREATE_FILE, &["x"]), ev(kind, &[path])];
                assert_eq!(run(&events, &mut fs), Outcome::Rescan { lost: false }, "{path} {kind:?}");
            }
        }
        // As the target of a rename (atomic save).
        let mut fs = FakeFs::default();
        assert_eq!(
            run(&[ev(RENAME_BOTH, &["a/.gitignore.tmp", "a/.gitignore"])], &mut fs),
            Outcome::Rescan { lost: false }
        );
        // Reading an ignore file, or one inside an ignored directory, changes nothing.
        let access = EventKind::Access(notify::event::AccessKind::Any);
        let mut fs = FakeFs::default().ignore("node_modules");
        assert_eq!(run(&[ev(access, &[".gitignore"])], &mut fs), Outcome::Changes(vec![]));
        assert_eq!(run(&[ev(DATA, &["node_modules/p/.gitignore"])], &mut fs), Outcome::Changes(vec![]));
        // Not ignore files.
        let mut fs = FakeFs::default().ignore(".git");
        let got = run(
            &[ev(DATA, &["x.gitignore"]), ev(DATA, &[".git/info/excludes"]), ev(DATA, &["git/info/exclude"])],
            &mut fs,
        );
        assert_eq!(got, Outcome::Changes(vec![]));
    }

    /// The `info` that a `.git` file leads to can be anywhere in the project, also where the events of a recursive watch are
    /// not followed otherwise.
    #[test]
    fn exclude_of_a_git_file_rescans() {
        for info in ["store/info", ".git/modules/m/info", "main/.git/info"] {
            let fs = || {
                let mut fs = FakeFs::default().known("").known("m").ignore(".git").ignore("main");
                fs.infos.insert(info.to_string());
                fs
            };
            let sure = Outcome::Rescan { lost: false };
            let exclude = format!("{info}/exclude");
            for kind in [CREATE_FILE, REMOVE, DATA, RENAME_TO] {
                assert_eq!(run(&[ev(kind, &[&exclude])], &mut fs()), sure, "{info} {kind:?}");
            }
            // The directory itself, or one above it.
            let above = info.rsplit_once('/').unwrap().0;
            assert_eq!(run(&[ev(REMOVE, &[info])], &mut fs()), sure, "{info}");
            assert_eq!(run(&[ev(RENAME_FROM, &[above])], &mut fs()), sure, "{info}");
            // Other files there, and reading.
            let access = EventKind::Access(notify::event::AccessKind::Any);
            let other = format!("{info}/attributes");
            assert_eq!(changes(&[ev(access, &[&exclude]), ev(DATA, &[&other])], &mut fs()), vec![], "{info}");
        }
    }

    /// A `.git` file can name another git directory without a change of its own name.
    #[test]
    fn edited_git_file_rescans() {
        let fs = || FakeFs::default().known("a").with("a/.git", Kind::File).with("b/.git", Kind::File);
        assert_eq!(run(&[ev(DATA, &["a/.git"])], &mut fs()), Outcome::Rescan { lost: false });
        // Not in a directory that is not known, and not one that is a directory or is gone.
        assert_eq!(changes(&[ev(DATA, &["b/.git"])], &mut fs()), vec![]);
        assert_eq!(changes(&[ev(DATA, &["a/.git"])], &mut fs().with("a/.git", Kind::Dir)), vec![]);
        assert_eq!(changes(&[ev(DATA, &["a/.git"])], &mut fs().with("a/.git", Kind::Missing)), vec![]);
    }

    #[test]
    fn lost_events_rescan() {
        let mut fs = FakeFs::default();
        let lost = DebouncedEvent::new(Event::new(EventKind::Other).set_flag(Flag::Rescan), Instant::now());
        assert_eq!(run(&[ev(CREATE_FILE, &["x"]), lost], &mut fs), Outcome::Rescan { lost: true });
    }

    #[test]
    fn paths_outside_the_root_and_the_root_itself_are_skipped() {
        let mut fs = FakeFs::default();
        let outside = DebouncedEvent::new(Event::new(CREATE_FILE).add_path("/elsewhere/x".into()), Instant::now());
        let root = DebouncedEvent::new(Event::new(REMOVE).add_path(ROOT.into()), Instant::now());
        assert_eq!(run(&[outside, root], &mut fs), Outcome::Changes(vec![]));
        // A second root form (canonical path) is accepted.
        let mut fs = FakeFs::default().with("a", Kind::File);
        let event = DebouncedEvent::new(Event::new(CREATE_FILE).add_path("/private/proj/a".into()), Instant::now());
        let got = translate(&[event], &[PathBuf::from(ROOT), PathBuf::from("/private/proj")], &mut fs);
        assert_eq!(got, Outcome::Changes(vec![add("a")]));
    }

    #[test]
    fn fatal_error_classification() {
        assert_eq!(fatal_errors(&[notify::Error::path_not_found(), notify::Error::watch_not_found()]), None);
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        assert!(fatal_errors(&[notify::Error::path_not_found(), limit]).unwrap().contains("max_user_watches"));
        assert!(fatal_errors(&[notify::Error::io(std::io::Error::other("boom"))]).unwrap().contains("boom"));
        assert!(watch_error_is_fatal(&notify::Error::new(notify::ErrorKind::MaxFilesWatch)));
        assert!(!watch_error_is_fatal(&notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))));
        assert!(!watch_error_is_fatal(&notify::Error::path_not_found()));
    }

    #[test]
    fn ignore_file_owners() {
        assert_eq!(ignore_file_owner(".gitignore"), Some(""));
        assert_eq!(ignore_file_owner("a/b/.ignore"), Some("a/b"));
        assert_eq!(ignore_file_owner(".git/info/exclude"), Some(""));
        assert_eq!(ignore_file_owner("a/.git/info/exclude"), Some("a"));
        assert_eq!(ignore_file_owner("a.git/info/exclude"), None);
        assert_eq!(ignore_file_owner("a/x.gitignore"), None);
        assert_eq!(ignore_file_owner("a/.gitignore/x"), None);
    }

    #[test]
    fn relative_paths() {
        let roots = [PathBuf::from("/r")];
        assert_eq!(relative(&roots, Path::new("/r/a/b")), Some("a/b".to_string()));
        assert_eq!(relative(&roots, Path::new("/r")), Some(String::new()));
        assert_eq!(relative(&roots, Path::new("/rx/a")), None);
        assert!(at_or_below("a/b", "a") && at_or_below("a", "a") && at_or_below("x", ""));
        assert!(!at_or_below("ab", "a") && !at_or_below("a", "a/b"));
    }

    fn abs(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(|p| PathBuf::from(format!("{ROOT}/{p}"))).collect()
    }

    #[test]
    fn removed_paths_of_raw_events() {
        let event = |kind, paths: &[&str]| abs(paths).into_iter().fold(Event::new(kind), Event::add_path);
        let got = |kind, paths: &[&str]| removed_paths(&event(kind, paths)).to_vec();
        assert_eq!(got(REMOVE, &["a"]), abs(&["a"]));
        assert_eq!(got(RENAME_FROM, &["a"]), abs(&["a"]));
        assert_eq!(got(RENAME_ANY, &["a"]), abs(&["a"]));
        assert_eq!(got(RENAME_BOTH, &["a", "b"]), abs(&["a"]));
        assert_eq!(got(RENAME_TO, &["b"]), abs(&[]));
        assert_eq!(got(CREATE_FILE, &["a"]), abs(&[]));
        assert_eq!(got(DATA, &["a"]), abs(&[]));
    }

    #[test]
    fn raw_removals_translate_only_paths_gone_from_disk() {
        let mut fs = FakeFs::default()
            .with("back", Kind::File)
            .with("link", Kind::Other)
            .known("d")
            .known("d/sub")
            .ignore("build");
        let got = translate_removed(
            &abs(&["tmp", "back", "link", "d/sub/f", "d", "d/sub", "build/x", "tmp", "back"]),
            &[PathBuf::from(ROOT)],
            &mut fs,
        );
        assert_eq!(got, vec![rm("tmp"), rm("link"), rm("d/sub/f"), rmdir("d")]);
        assert_eq!(fs.log, vec!["forget d"]);
        // The root and paths outside it are skipped.
        assert_eq!(translate_removed(&[PathBuf::from(ROOT), "/x/y".into()], &[PathBuf::from(ROOT)], &mut fs), vec![]);
    }

    #[test]
    fn file_replaced_by_directory() {
        let fs = || FakeFs::default().with("x", Kind::Dir).with("x/f", Kind::File);
        let got = changes(&[ev(REMOVE, &["x"]), ev(CREATE_DIR, &["x"])], &mut fs());
        assert_eq!(got, vec![rm("x"), add("x/f")]);
        // Also when the directory is ignored where the file was not.
        let got = changes(&[ev(REMOVE, &["x"]), ev(CREATE_DIR, &["x"])], &mut fs().ignore("x"));
        assert_eq!(got, vec![rm("x")]);
        // The raw removal comes first, and is all there is when the debouncer swallows the file's events; a walk
        // may know the directory by then.
        let roots = [PathBuf::from(ROOT)];
        assert_eq!(translate_removed(&abs(&["x"]), &roots, &mut fs()), vec![rm("x")]);
        let mut known = fs().known("x");
        assert_eq!(translate_removed(&abs(&["x"]), &roots, &mut known), vec![rm("x")]);
        assert!(known.known.contains("x"));
    }

    #[test]
    fn git_dir_created_watches_info_and_rescans() {
        // A `.git` is the top level of a repository, so other ignore files apply now; the same when it goes.
        let fs =
            || FakeFs::default().known("").known("sub").with("sub/.git", Kind::Dir).ignore(".git").ignore("sub/.git");
        let mut created = fs();
        assert_eq!(run(&[ev(CREATE_DIR, &["sub/.git"])], &mut created), Outcome::Rescan { lost: false });
        assert_eq!(created.log, vec!["git sub"]);
        assert_eq!(run(&[ev(CREATE_FILE, &["sub/.git"])], &mut fs()), Outcome::Rescan { lost: false });
        assert_eq!(run(&[ev(REMOVE, &["sub/.git"])], &mut fs()), Outcome::Rescan { lost: false });
        // Not when the directory that held it is gone too.
        assert_eq!(changes(&[ev(REMOVE, &["gone/.git"])], &mut fs().ignore("gone/.git")), vec![]);
        // An exclude file that is there with a new `.git/info`.
        let mut fs =
            FakeFs::default().known("").with(".git/info/exclude", Kind::File).ignore(".git").ignore(".git/info");
        assert_eq!(run(&[ev(CREATE_DIR, &[".git/info"])], &mut fs), Outcome::Rescan { lost: false });
        fs.log.dedup(); // watching it twice does no harm
        assert_eq!(fs.log, vec!["git "]);
        // Whatever starts the walk, every `.git` in the batch counts.
        let mut fs = FakeFs::default().known("").known("a").known("b").ignore("a/.git").ignore("b/.git");
        let batch = [ev(DATA, &[".gitignore"]), ev(REMOVE, &["a/.git"]), ev(RENAME_TO, &["b/.git"])];
        assert_eq!(run(&batch, &mut fs), Outcome::Rescan { lost: false });
        assert_eq!(fs.log, vec!["git a", "git b"]);
        // `.git/info` itself (seen in recursive mode), and not for removals or `.git` in an ignored directory.
        let mut fs = FakeFs::default().known("a").known("build").ignore("build").ignore("a/.git/info");
        changes(
            &[ev(CREATE_DIR, &["a/.git/info"]), ev(REMOVE, &["a/.git/info"]), ev(CREATE_DIR, &["build/.git"])],
            &mut fs,
        );
        assert_eq!(fs.log, vec!["git a"]);
        assert_eq!(git_dir_owner("a.git"), None);
        assert_eq!(git_dir_owner("a/x.git/info"), None);
        assert_eq!(git_dir_owner(".git/info"), Some(""));
    }

    /// After a slow look at the links the next one waits, unless nothing happened for a while.
    #[test]
    fn looks_at_links_rest_after_slow_ones() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut timer = LinkTimer::default();
        assert!(!timer.is_due(at(1000)));
        timer.changed(at(0));
        timer.changed(at(50));
        assert!(!timer.is_due(at(99)) && timer.is_due(at(100)));
        timer.looked(at(100), at(200));
        assert!(!timer.is_due(at(9000)));
        // A change right after it waits 20 times the 100 ms it took, a later one only as usual.
        timer.changed(at(210));
        assert!(!timer.is_due(at(2199)) && timer.is_due(at(2200)));
        timer.looked(at(2200), at(2201));
        timer.changed(at(5000));
        assert!(!timer.is_due(at(5099)) && timer.is_due(at(5100)));
    }

    impl Watcher {
        /// What a walk's thread does at first.
        fn begin_walk(&self, ignore_files: IgnoreFiles) -> (DirTracker, WalkStamp) {
            let preparation = self.preparation();
            preparation.watch_root();
            preparation.begin_walk(ignore_files)
        }
    }

    #[test]
    fn links_are_followed_through_known_directories() {
        let known = ["", "a", "a/b", "c"];
        let roots = [PathBuf::from("/r"), PathBuf::from("/real/r")];
        let to = |link: &str, target: &str| follow(&roots, link, Path::new(target), |dir| known.contains(&dir));
        let path = |path: &str| Some(path.to_string());
        assert_eq!(to("link", "x"), path("x"));
        assert_eq!(to("a/b/link", "x"), path("a/b/x"));
        assert_eq!(to("a/b/link", ".././x"), path("a/x"));
        assert_eq!(to("a/b/link", "../../c/x"), path("c/x"));
        assert_eq!(to("a/link", "/r/c/x"), path("c/x"));
        assert_eq!(to("a/link", "/real/r/a/b"), path("a/b"));
        assert_eq!(to("a/link", "/r"), path(""));
        // Outside the root, or with a way back in.
        assert_eq!(to("link", "/elsewhere/x"), None);
        assert_eq!(to("a/link", "../../x"), None);
        assert_eq!(to("a/link", "../../r/c/x"), None);
        // Through a directory that is not known: ignored, or a link itself.
        assert_eq!(to("link", "build/x"), None);
        assert_eq!(to("link", "build/../x"), None);
        assert_eq!(to("build/link", "../x"), None);
        // Nothing when `x` is a file.
        assert_eq!(to("link", "x/"), None);
        assert_eq!(to("link", "x/."), None);
    }

    /// What a look found about a link that was met again since, by an event or a walk, or that the watcher looks at
    /// itself by now, is dropped.
    #[cfg(unix)]
    #[test]
    fn outdated_findings_about_links_are_dropped() {
        let t = tempfile::TempDir::new().unwrap();
        std::fs::write(t.path().join("target"), "").unwrap();
        std::os::unix::fs::symlink("target", t.path().join("link")).unwrap();
        let config = WalkConfig {
            root: t.path().to_path_buf(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        let mut rules = IgnoreRules::new(&config);
        let watcher = quiet_watcher(t.path());
        watcher.begin_walk(IgnoreFiles::All);
        let shared = &watcher.shared;
        let first = shared.meet_link("link", Some(Place::Outside));
        let mut settle = |meeting, is_file| {
            shared.settle_links(vec![Finding { rel: "link".to_string(), meeting, is_file }], true, &mut rules)
        };
        assert_eq!(settle(first, true), vec![add("link")]);
        assert_eq!(shared.links_outside(), vec![("link".to_string(), first, Some(true))]);
        // The next look must not take this for the truth while the result of the last one is under way.
        shared.report(Finding { rel: "link".to_string(), meeting: first, is_file: false });
        assert_eq!(shared.links_outside(), vec![("link".to_string(), first, None)]);
        let second = shared.meet_link("link", Some(Place::Outside));
        assert_eq!(settle(first, false), vec![]);
        assert_eq!(shared.links_outside(), vec![("link".to_string(), second, None)]);
        assert_eq!(settle(second, false), vec![rm("link")]);
        let inside: Vec<bool> = shared.check_links_inside().iter().map(|finding| finding.is_file).collect();
        assert_eq!(inside, vec![true]);
        assert_eq!(settle(second, false), vec![]);
        assert_eq!(shared.links_outside(), vec![]);
    }

    /// Looks for requests keep a distance, looks after changes only the rest.
    #[test]
    fn looks_for_requests_pause() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut timer = LinkTimer::default();
        timer.asked(at(1000), LINK_PAUSE);
        assert!(timer.is_due(at(1000)));
        timer.looked(at(1000), at(1010));
        timer.asked(at(1020), LINK_PAUSE);
        assert!(!timer.is_due(at(1509)) && timer.is_due(at(1510)));
        timer.looked(at(1510), at(1520));
        // The earlier of two.
        timer.asked(at(1530), LINK_PAUSE);
        timer.asked(at(1530), Duration::ZERO);
        assert!(!timer.is_due(at(1719)) && timer.is_due(at(1720)));
        timer.looked(at(1720), at(1820));
        timer.asked(at(1830), LINK_PAUSE);
        assert!(!timer.is_due(at(3819)) && timer.is_due(at(3820)));
    }

    fn quiet_watcher(root: &Path) -> Watcher {
        let config = WalkConfig {
            root: root.to_path_buf(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        Watcher::start(Arc::new(config), Arc::new(|_| {})).unwrap()
    }

    /// As [`quiet_watcher`], with what it reports.
    fn reporting_watcher(root: &Path) -> (Watcher, Receiver<Output>) {
        let config = WalkConfig {
            root: root.to_path_buf(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |output| drop(lock(&tx).send(output)));
        (Watcher::start(Arc::new(config), sink).unwrap(), rx)
    }

    #[test]
    fn lost_events_force_rewatch_until_a_forced_walk_completes() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = quiet_watcher(t.path());
        let begin = || {
            let (tracker, stamp) = watcher.begin_walk(IgnoreFiles::All);
            (tracker.force, stamp)
        };
        assert!(!begin().0);
        watcher.shared.lost.fetch_add(1, Ordering::Relaxed);
        // A forced walk that does not complete (superseded, failed) leaves the next walk forced.
        let (force, _abandoned) = begin();
        assert!(force);
        let (force, stamp) = begin();
        assert!(force);
        // Events lost again during the forced walk force the walk after it too.
        watcher.shared.lost.fetch_add(1, Ordering::Relaxed);
        watcher.walk_done(stamp);
        let (force, stamp) = begin();
        assert!(force);
        watcher.walk_done(stamp);
        assert!(!begin().0);
        // A walk that began before a forced one but completes after it does not undo it.
        watcher.shared.lost.fetch_add(1, Ordering::Relaxed);
        let (_, old) = begin();
        let (_, new) = begin();
        watcher.walk_done(new);
        watcher.walk_done(old);
        assert!(!begin().0);
    }

    /// A directory watched under its old and its new path has one inotify watch; forgetting the old path must
    /// not end the watching of the new one.
    #[cfg(target_os = "linux")]
    #[test]
    fn forgetting_a_renamed_directory_keeps_the_watch_of_its_new_path() {
        let t = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(t.path().join("p/old/sub")).unwrap();
        let config = WalkConfig {
            root: t.path().to_path_buf(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |output| drop(lock(&tx).send(output)));
        let watcher = Watcher::start(Arc::new(config), sink).unwrap();
        // "p" and "p/old" are not watched, so nothing reports the renaming of what is above "sub".
        watcher.shared.mark("p/old/sub", false);
        let (tracker, stamp) = watcher.begin_walk(IgnoreFiles::All);
        std::fs::rename(t.path().join("p/old"), t.path().join("p/new")).unwrap();
        (tracker.visitor().on_dir)("p/new/sub");
        // The walk did not see the old path.
        watcher.walk_done(stamp);
        let deadline = Instant::now() + Duration::from_secs(10);
        while watcher.shared.is_known("p/old/sub") {
            assert!(Instant::now() < deadline, "the old path is still known");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(t.path().join("p/new/sub/file"), "").unwrap();
        let output = rx.recv_timeout(Duration::from_secs(10)).expect("the new path is watched");
        assert_eq!(output, Output::Changes { backend: 0, changes: vec![add("p/new/sub/file")] });
    }

    /// A `.git/info` that is created between the walk's look for it and the reading of the directory's rules, which
    /// find it.
    #[cfg(target_os = "linux")]
    #[test]
    fn git_info_created_while_the_walk_passes_is_watched() {
        for owner in ["", "p"] {
            let t = tempfile::TempDir::new().unwrap();
            let git = t.path().join(owner).join(".git");
            std::fs::create_dir_all(&git).unwrap();
            std::fs::write(git.join("HEAD"), "").unwrap();
            std::fs::create_dir(t.path().join("p")).ok();
            std::fs::write(t.path().join("p/file"), "").unwrap();
            let config = WalkConfig {
                root: t.path().to_path_buf(),
                include_hidden: true,
                ignores: Vec::new(),
                ignore_files: IgnoreFiles::All,
            };
            let (tx, rx) = channel();
            let tx = Mutex::new(tx);
            let sink: Sink = Arc::new(move |output| drop(lock(&tx).send(output)));
            let watcher = Watcher::start(Arc::new(config.clone()), sink).unwrap();
            let (tracker, stamp) = watcher.begin_walk(IgnoreFiles::All);
            let mut visitor = tracker.visitor();
            let info = git.join("info");
            if owner.is_empty() {
                std::fs::create_dir(&info).unwrap();
            } else {
                let (mark, info) = (visitor.on_dir.clone(), info.clone());
                visitor.on_dir = Arc::new(move |rel: &str| {
                    mark(rel);
                    std::fs::create_dir(&info).unwrap();
                });
            }
            walk::walk_dirs(&config, None, &|| false, &|_| {}, Some(visitor)).unwrap();
            watcher.walk_done(stamp);
            std::fs::write(info.join("exclude"), "file\n").unwrap();
            let output = rx.recv_timeout(Duration::from_secs(5));
            assert_eq!(output, Ok(Output::Rescan), "{owner:?}");
        }
    }

    /// A watcher of the project `p` in `top` whose own thread for the `.git` files has ended, so that the test follows them.
    fn watcher_without_git_thread(top: &Path) -> Watcher {
        std::fs::create_dir_all(top.join("p")).unwrap();
        let watcher = quiet_watcher(&top.join("p"));
        watcher.begin_walk(IgnoreFiles::All);
        watcher.shared.git_jobs.send(GitJob::Closed).unwrap();
        let begin = Instant::now();
        while watcher.shared.git_jobs.send(GitJob::Unfinished).is_ok() {
            assert!(begin.elapsed() < Duration::from_secs(10), "the thread goes on");
            std::thread::sleep(Duration::from_millis(5));
        }
        watcher
    }

    /// Makes the directory `rel` of the project a worktree of the repository `main`; returns its `exclude`.
    fn add_worktree(watcher: &Watcher, main: &Path, rel: &str) -> PathBuf {
        let (dir, git) = (watcher.shared.abs(rel), main.join(".git"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(git.join("info")).unwrap();
        std::fs::write(git.join("HEAD"), "").unwrap();
        std::fs::write(dir.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        watcher.shared.mark(rel, false);
        git.join("info/exclude")
    }

    /// Reads the rules of the directory `rel`, as a walk does.
    fn read_as_walk(watcher: &Watcher, rel: &str) {
        read_rules_of(watcher, rel, true);
    }

    fn read_rules_of(watcher: &Watcher, rel: &str, by_walk: bool) {
        read_rules_telling(watcher, rel, watcher.shared.on_git(by_walk));
    }

    /// Reads the rules of the directory `rel`, as a walk does; the returned function records what was read.
    fn read_as_slow_walk(watcher: &Watcher, rel: &str) -> impl FnOnce() + use<> {
        let read = Arc::new(Mutex::new(None));
        let slot = read.clone();
        read_rules_telling(
            watcher,
            rel,
            Arc::new(move |rel: &str, state, file| *lock(&slot) = Some((rel.to_string(), state, file))),
        );
        let on_git = watcher.shared.on_git(true);
        move || {
            let (rel, state, file) = lock(&read).take().expect("a `.git`");
            on_git(&rel, state, file);
        }
    }

    fn read_rules_telling(watcher: &Watcher, rel: &str, on_git: OnGit) {
        let shared = &watcher.shared;
        let config = WalkConfig {
            root: shared.root.clone(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        let path = if rel.is_empty() { "x".to_string() } else { format!("{rel}/x") };
        IgnoreRules::new(&config).telling(Some(on_git)).is_ignored(&path, false);
    }

    fn infos_of(watcher: &Watcher) -> Infos<'_> {
        Infos { shared: &watcher.shared, backend: None, watched: Vec::new(), interrupted: false, edited: None }
    }

    /// An `info` that comes under the watches of the project is compared with the rules: the change before that was told
    /// by the watch that ends now, if at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn exclude_is_compared_when_the_project_covers_it() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = watcher_without_git_thread(t.path());
        let main = watcher.shared.abs("main");
        let exclude = add_worktree(&watcher, &main, "wt");
        read_as_walk(&watcher, "wt");
        let mut infos = infos_of(&watcher);
        assert_eq!((infos.follow(), infos.watched.len()), (Ok(false), 1));
        assert_eq!(infos.follow(), Ok(false));
        std::fs::write(&exclude, "*.ex\n").unwrap();
        watcher.shared.mark("main", false);
        assert_eq!((infos.follow(), infos.watched.len()), (Ok(true), 0));
        // Not again and again.
        assert_eq!(infos.follow(), Ok(false));
    }

    /// An `info` that cannot be looked at, which says nothing about it, keeps its watch; another one that has moved
    /// meanwhile does not keep its old one.
    #[cfg(unix)]
    #[test]
    fn info_that_cannot_be_looked_at_stays_watched() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::TempDir::new().unwrap();
        let top = t.path().canonicalize().unwrap();
        let watcher = watcher_without_git_thread(&top);
        let (closed, main, moved) = (top.join("closed"), top.join("main"), top.join("moved"));
        add_worktree(&watcher, &closed, "one");
        add_worktree(&watcher, &main, "two");
        watcher.begin_walk(IgnoreFiles::All);
        read_as_walk(&watcher, "one");
        read_as_walk(&watcher, "two");
        let mut infos = infos_of(&watcher);
        assert_eq!((infos.follow(), infos.watched.len()), (Ok(false), 2));
        std::fs::rename(&main, &moved).unwrap();
        add_worktree(&watcher, &moved, "two");
        watcher.begin_walk(IgnoreFiles::All);
        read_as_walk(&watcher, "one");
        read_as_walk(&watcher, "two");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = infos.follow();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_ok(), "{result:?}");
        let watched: BTreeSet<PathBuf> = infos.watched.iter().map(|info| info.path.clone()).collect();
        assert_eq!(watched, BTreeSet::from([closed.join(".git/info"), moved.join(".git/info")]));
    }

    /// Two threads of a walk can read the same rules, with a change in between. The first one counts, so that the change
    /// shows when the `info` is watched.
    #[test]
    fn what_a_walk_read_first_is_compared() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = watcher_without_git_thread(t.path());
        let exclude = add_worktree(&watcher, &t.path().join("main"), "wt");
        read_as_walk(&watcher, "wt");
        std::fs::write(&exclude, "*.ex\n").unwrap();
        read_as_walk(&watcher, "wt");
        let mut infos = infos_of(&watcher);
        assert_eq!(infos.follow(), Ok(true));
        // The next walk takes what is there.
        watcher.begin_walk(IgnoreFiles::All);
        read_as_walk(&watcher, "wt");
        assert!(!infos.any_outdated());
    }

    /// A walk reads the `exclude` of two worktrees with a change in between, and records the older text after the `info` is
    /// watched and compared.
    #[test]
    fn what_a_walk_records_late_is_compared() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = watcher_without_git_thread(t.path());
        let main = t.path().join("main");
        let exclude = add_worktree(&watcher, &main, "one");
        add_worktree(&watcher, &main, "two");
        let mut infos = infos_of(&watcher);
        let record_two = read_as_slow_walk(&watcher, "two");
        std::fs::write(&exclude, "*.ex\n").unwrap();
        read_as_walk(&watcher, "one");
        assert_eq!((infos.follow(), infos.watched.len()), (Ok(false), 1));
        record_two();
        // A walk that follows from an event serves it too.
        infos.edited = Some(Instant::now());
        assert_eq!(infos.follow(), Ok(false));
        infos.edited = None;
        assert_eq!(infos.follow(), Ok(true));
        // Not again and again.
        assert_eq!(infos.follow(), Ok(false));
        watcher.begin_walk(IgnoreFiles::All);
        read_as_walk(&watcher, "one");
        read_as_walk(&watcher, "two");
        assert_eq!(infos.follow(), Ok(false));
        // Nothing is compared when a walk has found the same.
        watcher.begin_walk(IgnoreFiles::All);
        read_as_walk(&watcher, "one");
        assert!(!lock(&watcher.shared.state).git_files_unchecked);
    }

    /// A walk reads the `exclude` of a new worktree, which then changes, and somebody else records the new text first: the
    /// watcher thread, or another thread of the walk. What is on record is right, but the index is made of the old text.
    #[test]
    fn what_a_walk_records_after_another_text_has_a_walk_follow() {
        for by_walk in [false, true] {
            let t = tempfile::TempDir::new().unwrap();
            let (root, git) = (t.path().join("p"), t.path().join("main/.git"));
            std::fs::create_dir_all(root.join("wt")).unwrap();
            std::fs::create_dir_all(git.join("info")).unwrap();
            std::fs::write(git.join("HEAD"), "").unwrap();
            std::fs::write(root.join("wt/.git"), format!("gitdir: {}\n", git.display())).unwrap();
            // Nothing else asks for a walk: no event of the `exclude`, and none of what was created above.
            hook::mute_git_events(&root, true);
            let (watcher, outputs) = reporting_watcher(&root);
            let (_, first) = watcher.begin_walk(IgnoreFiles::All);
            while outputs.recv_timeout(Duration::from_millis(500)).is_ok() {}
            watcher.shared.mark("wt", false);
            let record = read_as_slow_walk(&watcher, "wt");
            std::fs::write(git.join("info/exclude"), "*.ex\n").unwrap();
            read_rules_of(&watcher, "wt", by_walk);
            record();
            watcher.walk_done(first);
            assert_eq!(outputs.recv_timeout(Duration::from_secs(10)), Ok(Output::Rescan), "by a walk: {by_walk}");
            // The next one finds what is on record.
            let (_, second) = watcher.begin_walk(IgnoreFiles::All);
            watcher.shared.mark("wt", false);
            read_as_walk(&watcher, "wt");
            watcher.walk_done(second);
            assert!(outputs.recv_timeout(Duration::from_millis(500)).is_err(), "by a walk: {by_walk}");
        }
    }

    /// The watcher thread reads the rules of a new worktree while a walk does, and the walk is the one that is first told.
    #[test]
    fn what_the_watcher_read_beside_a_walk_is_compared() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = watcher_without_git_thread(t.path());
        let exclude = add_worktree(&watcher, &t.path().join("main"), "wt");
        let shared = &watcher.shared;
        for (text, other) in [("*.a\n", false), ("*.b\n", true)] {
            // What the walk has read is on record, unless this is the first round.
            read_as_walk(&watcher, "wt");
            std::fs::write(&exclude, text).unwrap();
            if !other {
                watcher.begin_walk(IgnoreFiles::All);
                read_as_walk(&watcher, "wt");
            }
            read_rules_of(&watcher, "wt", false);
            assert_eq!(shared.recalled_old.swap(false, Ordering::Relaxed), other, "{text:?}");
        }
    }

    /// What the `.git` file of an old root led to says nothing about the new root.
    #[test]
    fn git_files_of_an_earlier_root_are_forgotten() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = watcher_without_git_thread(t.path());
        add_worktree(&watcher, &t.path().join("main"), "");
        read_as_walk(&watcher, "");
        let recall = watcher.shared.recall();
        assert!(recall("").is_some());
        watcher.renew();
        watcher.begin_walk(IgnoreFiles::All);
        assert!(recall("").is_none());
    }

    #[test]
    fn removed_rules_wait_for_the_debouncer() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut gone = RulesGone::default();
        assert_eq!(gone.due(), None);
        gone.add(1, "a", at(0));
        gone.add(1, "a", at(400));
        gone.add(1, "b", at(100));
        assert_eq!(gone.due(), Some(at(500)));
        assert_eq!(gone.take(at(499)), Vec::<String>::new());
        assert_eq!(gone.take(at(500)), ["a"]);
        assert_eq!(gone.due(), Some(at(600)));
        // Of another root.
        gone.add(2, "c", at(200));
        assert_eq!(gone.take(at(1000)), ["c"]);
    }

    #[test]
    fn events_of_an_earlier_backend_do_not_pass() {
        let slot = Slot::default();
        let (seen_tx, seen_rx) = channel();
        lock(&slot).next = Some(Box::new(move |event: notify::Result<Event>| drop(seen_tx.send(event.unwrap()))));
        lock(&slot).backend = 1;
        let (tx, rx) = channel();
        let removal = || Ok(Event::new(REMOVE).add_path(ROOT.into()));
        deliver(&slot, 0, &tx, removal());
        assert!(seen_rx.try_recv().is_err() && rx.try_recv().is_err());
        deliver(&slot, 1, &tx, removal());
        assert_eq!(seen_rx.try_recv().unwrap().paths, vec![PathBuf::from(ROOT)]);
        assert!(matches!(rx.try_recv(), Ok(Msg::Removed { backend: 1, paths }) if paths == [PathBuf::from(ROOT)]));
    }

    /// The watcher thread may still handle the old tree's removals when the new root is watched already.
    #[test]
    fn late_removals_do_not_touch_the_new_root() {
        let t = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(t.path().join("d")).unwrap();
        let watcher = quiet_watcher(t.path());
        let before = watcher.backend();
        watcher.renew();
        watcher.begin_walk(IgnoreFiles::All);
        watcher.shared.mark("d", false);
        watcher.shared.forget("d", before);
        assert!(watcher.shared.is_known("d"));
        assert!(!watcher.shared.root_lost(before) && watcher.is_watching() && !watcher.root_changed());
        watcher.shared.forget("d", watcher.backend());
        assert!(!watcher.shared.is_known("d"));
    }

    /// At the limit of inotify instances the old backend, which its own thread closes, is in the way of the new one
    /// for a moment.
    #[test]
    fn new_backend_waits_for_the_old_one_to_close() {
        let t = tempfile::TempDir::new().unwrap();
        let watcher = quiet_watcher(t.path());
        hook::fail_backends(t.path(), 3);
        watcher.renew();
        watcher.begin_walk(IgnoreFiles::All);
        assert!(watcher.is_watching());
    }

    #[test]
    fn dropped_directory_events_make_watches_doubtful() {
        let mut fs = FakeFs::default().known("d").with("d", Kind::Dir).with("f", Kind::File);
        let ignore = || ev(DATA, &[".gitignore"]);
        // Wherever they are in the batch.
        let doubtful = Outcome::Rescan { lost: true };
        assert_eq!(run(&[ignore(), ev(REMOVE, &["d"]), ev(CREATE_DIR, &["d"])], &mut fs), doubtful);
        assert_eq!(run(&[ev(RENAME_BOTH, &["x", "d"]), ignore()], &mut fs), doubtful);
        // Events on files and directories that are gone need no new watch.
        let sure = Outcome::Rescan { lost: false };
        assert_eq!(run(&[ignore(), ev(CREATE_FILE, &["f"]), ev(REMOVE, &["gone"])], &mut fs), sure);
        // Neither do other events on a directory.
        let meta = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        assert_eq!(run(&[ignore(), ev(meta, &["d"])], &mut fs), sure);
    }

    #[test]
    fn backend_failure_starts_no_debouncer_thread() {
        let t = tempfile::TempDir::new().unwrap();
        hook::fail_backend(t.path());
        let config = WalkConfig {
            root: t.path().to_path_buf(),
            include_hidden: true,
            ignores: Vec::new(),
            ignore_files: IgnoreFiles::All,
        };
        let error = Watcher::start(Arc::new(config), Arc::new(|_| {})).err().expect("a set-up error");
        assert!(error.contains("simulated backend failure"), "{error}");
        assert!(!hook::has_debouncer(t.path()));
        // Without the failure, the debouncer is started.
        let other = tempfile::TempDir::new().unwrap();
        let _watcher = quiet_watcher(other.path());
        assert!(hook::has_debouncer(other.path()));
    }
}
